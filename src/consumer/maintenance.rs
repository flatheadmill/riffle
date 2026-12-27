use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use tantivy::index::{SegmentId, SegmentMeta};
use tantivy::indexer::{NoMergePolicy, PreparedCommit};
use tantivy::{FutureResult, Index, IndexWriter};

use super::{inspect, Declaration, Error, ErrorKind, Inspection, Result};

/// Facts from one metadata load under the exclusive writer lock.
/// No reader or segment metadata handle survives to pin collection.
pub struct Generation {
    pub opstamp: u64,
    pub payload: Option<String>,
    /// In persisted order. Sort a separate copy for canonical evidence.
    pub segments: Vec<Segment>,
}

/// An engine-issued identity and its committed population.
#[derive(PartialEq, Eq)]
pub struct Segment {
    pub(super) key: SegmentId,
    pub id: String,
    pub max_doc: u32,
    pub live_docs: u32,
    pub deleted_docs: u32,
}

impl Segment {
    fn from_meta(meta: &SegmentMeta) -> Self {
        Self {
            key: meta.id(),
            id: meta.id().uuid_string(),
            max_doc: meta.max_doc(),
            live_docs: meta.num_docs(),
            deleted_docs: meta.num_deleted_docs(),
        }
    }
}

// Preserve the short identity used in merge progress, not the full inventory.
impl fmt::Debug for Segment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.key, f)
    }
}

/// Exclusive, schema-independent maintenance of a plugin-checked index.
/// Merging and collection do not issue a new payload commit.
pub struct Maintenance {
    pub(super) index: Index,
    pub(super) writer: IndexWriter,
    blocked: Option<&'static str>,
}

impl Maintenance {
    /// Open afresh, never from an unlocked inspection: the managed-file list
    /// is cached at open. Only classify a generation after acquiring the lock.
    /// A racing commit between open and lock can still leave obsolete files
    /// outside this handle's collection set.
    pub fn open(path: impl AsRef<Path>, threads: usize) -> Result<Self> {
        let memory = threads
            .checked_mul(15_000_000)
            .filter(|&n| n > 0)
            .ok_or_else(|| Error::new(ErrorKind::InvalidArgument, "invalid thread count"))?;
        Self::lock(inspect(path)?.index, threads, memory, None)
    }

    pub(super) fn lock(
        index: Index,
        threads: usize,
        memory: usize,
        expected: Option<&Declaration>,
    ) -> Result<Self> {
        let writer = index
            .writer_with_num_threads(threads, memory)
            .map_err(Error::engine)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        // Opening an index does not lock its generation. Recheck the
        // committed schema, settings and ownership under the writer lock.
        let locked = Inspection::from_index(index)?;
        if let Some(declaration) = expected {
            locked.check(declaration)?;
        }
        Ok(Self {
            index: locked.index,
            writer,
            blocked: None,
        })
    }

    pub(super) fn check_ready(&self) -> Result<()> {
        if let Some(reason) = self.blocked {
            return Err(Error::new(ErrorKind::Storage, reason));
        }
        Ok(())
    }

    pub fn generation(&self) -> Result<Generation> {
        self.check_ready()?;
        let meta = self.index.load_metas().map_err(Error::engine)?;
        Ok(Generation {
            opstamp: meta.opstamp,
            payload: meta.payload,
            segments: meta.segments.iter().map(Segment::from_meta).collect(),
        })
    }

    pub fn damaged_files(&self) -> Result<HashSet<PathBuf>> {
        self.check_ready()?;
        self.index.validate_checksum().map_err(Error::engine)
    }

    /// Validate the entire selection against one fresh generation before
    /// scheduling any work. Groups need not be contiguous, but must be disjoint.
    /// Submit one group and drain it for serial publication, or submit a round
    /// together to enqueue every group before waiting for the first.
    pub fn submit(&mut self, groups: &[&[Segment]]) -> Result<Merges<'_>> {
        let mut available: HashMap<_, _> = self
            .generation()?
            .segments
            .into_iter()
            .map(|s| (s.key, s))
            .collect();
        let mut selected = Vec::with_capacity(groups.len());
        for group in groups {
            if group.len() < 2 {
                return Err(Error::new(
                    ErrorKind::InvalidArgument,
                    "merge needs at least two segments",
                ));
            }
            let mut ids = Vec::with_capacity(group.len());
            for segment in *group {
                if available.remove(&segment.key).as_ref() != Some(segment) {
                    return Err(Error::new(
                        ErrorKind::InvalidArgument,
                        "unknown, stale or repeated segment",
                    ));
                }
                ids.push(segment.key);
            }
            selected.push(ids);
        }
        self.blocked = (!selected.is_empty()).then_some("unfinished merge; reopen the writer");
        let pending = selected
            .iter()
            .map(|ids| self.writer.merge(ids))
            .collect::<Vec<_>>();
        Ok(Merges {
            pending: pending.into_iter(),
            blocked: &mut self.blocked,
        })
    }

    /// Flush pending records without publishing. If preparation fails or
    /// is abandoned, a later commit cannot accidentally adopt its batch.
    pub fn prepare(&mut self, payload: &str) -> Result<Prepared<'_>> {
        self.check_ready()?;
        if payload.is_empty() {
            return Err(Error::new(
                ErrorKind::InvalidArgument,
                "empty commit payload",
            ));
        }
        self.blocked = Some("unpublished preparation; reopen the writer");
        let mut commit = self.writer.prepare_commit().map_err(Error::engine)?;
        commit.set_payload(payload);
        Ok(Prepared {
            commit,
            blocked: &mut self.blocked,
        })
    }

    pub fn collect_garbage(&self) -> Result<()> {
        self.check_ready()?;
        self.writer
            .garbage_collect_files()
            .wait()
            .map_err(Error::engine)?;
        Ok(())
    }

    /// Join workers and release the lock. Never issue a trailing commit.
    pub fn finish(self) -> Result<()> {
        self.writer.wait_merging_threads().map_err(Error::engine)
    }
}

#[must_use = "publish the prepared generation or discard its writer"]
pub struct Prepared<'a> {
    commit: PreparedCommit<'a>,
    blocked: &'a mut Option<&'static str>,
}

impl Prepared<'_> {
    pub fn publish(self) -> Result<()> {
        self.commit.commit().map_err(Error::engine)?;
        *self.blocked = None;
        Ok(())
    }
}

/// Drain in submission order. Each wait releases its metadata immediately.
/// On the first error, leave later results unobserved, as on early drop.
/// Either case requires finishing or dropping the writer before reuse.
#[must_use = "drain submitted merges before reusing the writer"]
pub struct Merges<'a> {
    pending: std::vec::IntoIter<FutureResult<Option<SegmentMeta>>>,
    blocked: &'a mut Option<&'static str>,
}

impl Iterator for Merges<'_> {
    type Item = Result<Option<String>>;

    fn next(&mut self) -> Option<Self::Item> {
        let next = self.pending.next()?;
        match next.wait() {
            Ok(meta) => {
                if self.pending.len() == 0 {
                    *self.blocked = None;
                }
                Some(Ok(meta.map(|m| m.id().uuid_string())))
            }
            Err(error) => {
                self.pending = Vec::new().into_iter();
                Some(Err(Error::engine(error)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn locked_recheck_refuses_a_duplicate_claim_introduced_after_open() {
        let mut b = Declaration::builder();
        b.labels("key", "label", "terms", "folded").unwrap();
        b.repeated_strings("names", &["value"]).unwrap();
        let d = b.build().unwrap();
        let dir = tempfile::tempdir().unwrap();
        d.create_writer(dir.path(), 15_000_000)
            .unwrap()
            .finish()
            .unwrap();
        let index = inspect(dir.path()).unwrap().index;
        // The host writer checks set equality only. A duplicate can pass
        // that check without matching the original ownership contract.
        let mut meta = index.load_metas().unwrap();
        meta.persisted_custom_extensions.push("cells".to_owned());
        let file = dir.path().join("meta.json");
        let bytes = serde_json::to_vec(&meta).unwrap();
        fs::write(&file, &bytes).unwrap();
        let err = Maintenance::lock(index, 1, 15_000_000, None).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::IncompatibleSchema);
        assert_eq!(fs::read(file).unwrap(), bytes);
    }
}
