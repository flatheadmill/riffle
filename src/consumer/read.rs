use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use tantivy::collector::{Count, DocSetCollector};
use tantivy::index::IndexMeta;
use tantivy::query::TermQuery;
use tantivy::schema::{IndexRecordOption, OwnedValue, Value as _};
use tantivy::{DocAddress, Index, Searcher, TantivyDocument, Term};

use super::{Declaration, Error, ErrorKind, Field, GeoJson, Result, Segment};
use crate::fuzzy;
use crate::query::{QueryParser, QueryPlan};

/// A plugin-checked open. The payload and segment count are advisory until
/// the caller admits a snapshot or acquires the maintenance lock.
pub struct Inspection {
    index: Index,
    meta: IndexMeta,
}

/// Attach the spatial owner and inspect commit metadata without opening a writer.
pub fn inspect(path: impl AsRef<Path>) -> Result<Inspection> {
    let index = crate::open_opaque_index(path).map_err(Error::engine)?;
    Inspection::from_index(index)
}

impl Inspection {
    pub(super) fn from_index(index: Index) -> Result<Self> {
        let meta = index.load_metas().map_err(Error::engine)?;
        Ok(Self { index, meta })
    }

    pub fn payload(&self) -> Option<&str> {
        self.meta.payload.as_deref()
    }

    pub fn segment_count(&self) -> usize {
        self.meta.segments.len()
    }

    /// Check the ordered schema, settings and extension declaration before
    /// opening any segment readers. Never pair a checked payload with hits
    /// from another segment generation.
    pub fn snapshot(self, declaration: &Declaration) -> Result<Snapshot> {
        let Self { index, meta } = self;
        declaration.check(&index, &meta)?;
        fuzzy::register_tokenizers(&index);
        let searcher = index.reader().map_err(Error::engine)?.searcher();
        let segments = searcher.generation().segments();
        // A payload-only commit can change admission without changing a
        // single segment. Check it separately from the readers' delete stamps.
        let current = index.load_metas().map_err(Error::engine)?;
        if current.opstamp != meta.opstamp
            || current.payload != meta.payload
            || meta.segments.len() != segments.len()
            || meta
                .segments
                .iter()
                .any(|s| segments.get(&s.id()) != Some(&s.delete_opstamp()))
        {
            return Err(Error::new(ErrorKind::Storage, "index changed during open"));
        }
        Ok(Snapshot {
            searcher,
            labels: declaration.labels,
            owner: declaration.owner.clone(),
        })
    }
}

/// One fixed set of readers serves planning, membership, ranking and fetch.
pub struct Snapshot {
    searcher: Searcher,
    labels: fuzzy::Fields,
    owner: Arc<()>,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Posting candidates per fuzzy scope, including nested predicates.
    pub max_candidates: usize,
    /// Retrieval bound for an ordinary root, before identity ordering.
    pub max_results: usize,
    /// Display limit after identity ordering or lexical ranking.
    pub limit: usize,
}

/// Lexical witness selected by the ranked root.
pub struct Match {
    pub label: String,
    pub edits: usize,
    pub folded: bool,
    pub extra_tokens: usize,
}

struct Pending {
    address: DocAddress,
    identity: Option<String>,
    matched: Option<Match>,
}

/// Search identities and order are settled before fetching rows for display.
/// Unranked exact lookups defer even the identity until the row is read.
/// The iterator retains the snapshot it resolves against.
pub struct Results<'a> {
    snapshot: &'a Snapshot,
    candidates: usize,
    pending: std::vec::IntoIter<Pending>,
}

impl Results<'_> {
    /// Posting candidates before fuzzy verification, or all ordinary matches.
    pub fn candidates(&self) -> usize {
        self.candidates
    }
}

impl Snapshot {
    pub fn num_docs(&self) -> u64 {
        self.searcher.num_docs()
    }

    pub fn segments(&self) -> Vec<Segment> {
        self.searcher
            .segment_readers()
            .iter()
            .map(|reader| Segment {
                key: reader.segment_id(),
                id: reader.segment_id().uuid_string(),
                max_doc: reader.max_doc(),
                live_docs: reader.num_docs(),
                deleted_docs: reader.num_deleted_docs(),
            })
            .collect()
    }

    /// Assert that every segment already retains a reader for this spatial field.
    /// This does not reopen or revalidate the underlying files.
    pub fn verify_spatial(&self, field: &Field<GeoJson>) -> Result<()> {
        let field = field.resolve(&self.owner)?;
        for reader in self.searcher.segment_readers() {
            crate::spatial::SpatialFieldReader::retained(reader, field).map_err(Error::engine)?;
        }
        Ok(())
    }

    /// Exact term lookup for a numeric checkpoint. Check the cardinality
    /// before fetching even one stored row. Results are unordered.
    pub fn exact_unsigned(&self, field: &Field<u64>, value: u64) -> Result<Results<'_>> {
        let term = Term::from_field_u64(field.resolve(&self.owner)?, value);
        let query = TermQuery::new(term, IndexRecordOption::Basic);
        let addresses = self
            .searcher
            .search(&query, &DocSetCollector)
            .map_err(Error::engine)?;
        let pending: Vec<_> = addresses
            .into_iter()
            .map(|address| Pending {
                address,
                identity: None,
                matched: None,
            })
            .collect();
        Ok(Results {
            snapshot: self,
            candidates: pending.len(),
            pending: pending.into_iter(),
        })
    }

    fn fetch(&self, pending: Pending) -> Result<Hit> {
        let stored: TantivyDocument = self.searcher.doc(pending.address).map_err(Error::engine)?;
        let identity = match pending.identity {
            Some(identity) => identity,
            None => stored
                .get_first(self.labels.identity)
                .and_then(|v| v.as_str())
                .ok_or_else(|| Error::new(ErrorKind::MissingIdentity, "missing stored identity"))?
                .to_owned(),
        };
        Ok(Hit {
            identity,
            matched: pending.matched,
            stored,
            owner: self.owner.clone(),
        })
    }

    fn plan(&self, text: &str, max_candidates: usize) -> Result<QueryPlan> {
        let mut parser = QueryParser::for_index(self.searcher.index(), vec![self.labels.canonical]);
        parser
            .register_fuzzy(self.labels, max_candidates)
            .map_err(Error::parse)?;
        parser.parse_plan(text).map_err(Error::parse)
    }

    /// Count verified membership without retrieving or truncating ranked hits.
    pub fn count(&self, text: &str, max_candidates: usize) -> Result<usize> {
        let query = self.plan(text, max_candidates)?.into_query();
        self.searcher.search(&*query, &Count).map_err(Error::engine)
    }

    /// An explicit fuzzy input ranks an ordinary root. A parsed fuzzy root
    /// already specifies its own ranking; it cannot be ranked a second time.
    pub fn search(
        &self,
        text: &str,
        fuzzy_input: Option<&str>,
        limits: Limits,
    ) -> Result<Results<'_>> {
        let Limits {
            max_candidates,
            max_results,
            limit,
        } = limits;
        if max_candidates == 0 || max_results == 0 || limit == 0 {
            return Err(Error::new(
                ErrorKind::InvalidArgument,
                "search limits must be positive",
            ));
        }
        let ranked = match (self.plan(text, max_candidates)?, fuzzy_input) {
            (QueryPlan::Fuzzy(_), Some(_)) => {
                return Err(Error::new(
                    ErrorKind::ConflictingRanking,
                    "multiple root rankings",
                ));
            }
            (QueryPlan::Fuzzy(plan), None) => plan.search(&self.searcher, limit),
            (QueryPlan::Ordinary(query), Some(input)) => fuzzy::search(
                self.searcher.index(),
                &self.searcher,
                self.labels,
                input,
                Some(query),
                limit,
                max_candidates,
            ),
            (QueryPlan::Ordinary(query), None) => {
                let addresses = fuzzy::bounded_matches(&self.searcher, &*query, max_results)
                    .map_err(Error::engine)?;
                let candidates = addresses.len();
                let mut hits = Vec::with_capacity(candidates);
                for address in addresses {
                    let doc: TantivyDocument = self.searcher.doc(address).map_err(Error::engine)?;
                    let identity = doc
                        .get_first(self.labels.identity)
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            Error::new(ErrorKind::MissingIdentity, "missing stored identity")
                        })?;
                    hits.push(Pending {
                        address,
                        identity: Some(identity.to_owned()),
                        matched: None,
                    });
                }
                hits.sort_unstable_by(|a, b| a.identity.cmp(&b.identity));
                hits.truncate(limit);
                return Ok(Results {
                    snapshot: self,
                    candidates,
                    pending: hits.into_iter(),
                });
            }
        }
        .map_err(Error::engine)?;
        let hits: Vec<_> = ranked
            .hits
            .into_iter()
            .map(|hit| Pending {
                address: hit.address,
                identity: Some(hit.source_id),
                matched: Some(Match {
                    label: hit.name,
                    edits: hit.edit_distance,
                    folded: hit.folded,
                    extra_tokens: hit.extra_tokens,
                }),
            })
            .collect();
        Ok(Results {
            snapshot: self,
            candidates: ranked.candidates,
            pending: hits.into_iter(),
        })
    }
}

impl Iterator for Results<'_> {
    type Item = Result<Hit>;

    fn next(&mut self) -> Option<Self::Item> {
        self.pending
            .next()
            .map(|pending| self.snapshot.fetch(pending))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.pending.size_hint()
    }
}

impl ExactSizeIterator for Results<'_> {}

/// An owned row. Only stable identity, lexical facts and declared stored
/// values leave the snapshot; no reader or segment address is needed.
pub struct Hit {
    pub identity: String,
    pub matched: Option<Match>,
    stored: TantivyDocument,
    owner: Arc<()>,
}

impl Hit {
    pub fn text(&self, field: &Field<String>) -> Result<Option<&str>> {
        Ok(self
            .stored
            .get_first(field.resolve(&self.owner)?)
            .and_then(|v| v.as_str()))
    }

    pub fn texts(&self, field: &Field<String>) -> Result<Vec<&str>> {
        Ok(self
            .stored
            .get_all(field.resolve(&self.owner)?)
            .filter_map(|v| v.as_str())
            .collect())
    }

    pub fn unsigned(&self, field: &Field<u64>) -> Result<Option<u64>> {
        Ok(self
            .stored
            .get_first(field.resolve(&self.owner)?)
            .and_then(|v| v.as_u64()))
    }

    pub fn bytes(&self, field: &Field<Vec<u8>>) -> Result<Option<&[u8]>> {
        Ok(self
            .stored
            .get_first(field.resolve(&self.owner)?)
            .and_then(|v| v.as_bytes()))
    }

    pub fn string_map(
        &self,
        field: &Field<BTreeMap<String, String>>,
    ) -> Result<Option<BTreeMap<String, String>>> {
        let Some(value) = self.stored.get_first(field.resolve(&self.owner)?) else {
            return Ok(None);
        };
        serde_json::to_value(OwnedValue::from(value))
            .and_then(serde_json::from_value)
            .map(Some)
            .map_err(|e| Error::new(ErrorKind::Storage, e))
    }
}
