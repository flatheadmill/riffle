use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tantivy::indexer::{NoMergePolicy, PreparedCommit};
use tantivy::{Index, IndexWriter, Term};

use super::{Declaration, Error, ErrorKind, Inspection, Record, Result, Snapshot};
use crate::fuzzy;

/// Committed metadata, read under the exclusive writer lock. No segment
/// handles are retained across garbage collection.
pub struct Generation {
    pub opstamp: u64,
    pub payload: Option<String>,
}

/// Value facts from one committed reader.
#[derive(Debug, PartialEq, Eq)]
pub struct Segment {
    pub id: String,
    pub max_doc: u32,
    pub live_docs: u32,
    pub deleted_docs: u32,
}

/// Single indexing thread, explicit publication, no automatic merges.
pub struct Writer<'a> {
    declaration: &'a Declaration,
    index: Index,
    writer: IndexWriter,
    ready: bool,
}

impl Declaration {
    /// Create in an existing empty directory.
    pub fn create_writer(&self, path: impl AsRef<Path>, memory: usize) -> Result<Writer<'_>> {
        let index = crate::create_opaque_index(path, self.schema.clone()).map_err(Error::engine)?;
        self.lock(index, memory)
    }

    pub fn open_writer(&self, path: impl AsRef<Path>, memory: usize) -> Result<Writer<'_>> {
        let index = crate::open_opaque_index(path).map_err(Error::engine)?;
        self.lock(index, memory)
    }

    fn lock(&self, index: Index, memory: usize) -> Result<Writer<'_>> {
        fuzzy::register_tokenizers(&index);
        let writer = index
            .writer_with_num_threads(1, memory)
            .map_err(Error::engine)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        // Opening an index does not lock its generation. Check only now.
        self.check(&index, &index.load_metas().map_err(Error::engine)?)?;
        Ok(Writer {
            declaration: self,
            index,
            writer,
            ready: true,
        })
    }
}

impl Writer<'_> {
    pub fn generation(&self) -> Result<Generation> {
        self.check_ready()?;
        let meta = self.index.load_metas().map_err(Error::engine)?;
        Ok(Generation {
            opstamp: meta.opstamp,
            payload: meta.payload,
        })
    }

    pub fn damaged_files(&self) -> Result<HashSet<PathBuf>> {
        self.check_ready()?;
        self.index.validate_checksum().map_err(Error::engine)
    }

    /// Open fresh readers against the latest committed generation, not
    /// the metadata seen before obtaining the lock.
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.check_ready()?;
        Inspection::from_index(self.index.clone())?.snapshot(self.declaration)
    }

    fn check_ready(&self) -> Result<()> {
        if !self.ready {
            return Err(Error::new(
                ErrorKind::Storage,
                "unpublished preparation; reopen the writer",
            ));
        }
        Ok(())
    }

    pub fn add(&mut self, record: Record<'_>) -> Result<()> {
        self.check_ready()?;
        if !Arc::ptr_eq(&self.declaration.owner, &record.declaration.owner) {
            return Err(Error::new(
                ErrorKind::ForeignField,
                "record belongs to another declaration",
            ));
        }
        self.writer
            .add_document(record.document)
            .map_err(Error::engine)?;
        Ok(())
    }

    /// Stage an exact identity deletion. Publishing a replacement payload
    /// remains a separate decision of the caller.
    pub fn delete(&mut self, identity: &str) -> Result<()> {
        self.check_ready()?;
        if identity.is_empty() {
            return Err(Error::new(ErrorKind::InvalidArgument, "empty identity"));
        }
        self.writer.delete_term(Term::from_field_text(
            self.declaration.labels.identity,
            identity,
        ));
        Ok(())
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
        self.ready = false;
        let mut commit = self.writer.prepare_commit().map_err(Error::engine)?;
        commit.set_payload(payload);
        Ok(Prepared {
            commit,
            ready: &mut self.ready,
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
    ready: &'a mut bool,
}

impl Prepared<'_> {
    pub fn publish(self) -> Result<()> {
        self.commit.commit().map_err(Error::engine)?;
        *self.ready = true;
        Ok(())
    }
}
