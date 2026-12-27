//! Checked reads and controlled writes to a declared spatial index with a fuzzy label family.
//!
//! Inspect the opaque commit payload before admitting a snapshot. The
//! declaration fixes the physical field order, analyzers, spatial owner
//! and optional repeated group of exact strings.
//! Handles bind both record admission and hit access to that declaration.

mod declaration;
mod identity;
mod maintenance;
mod read;
mod record;
mod rows;
mod write;

use std::fmt;

pub use declaration::{Builder, Declaration, Field};
pub use identity::{inspect, Identity, Inspection};
pub use maintenance::{Generation, Maintenance, Merges, Prepared, Segment};
pub use read::{Hit, Limits, Match, Results, Snapshot};
pub use record::{GeoJson, Record};
pub use rows::{Child, Group, Row};
pub use write::Writer;

/// Engine sources to retain when recording a workspace lockfile's provenance.
pub const ENGINE_PACKAGES: &[&str] = &["tantivy", "tantivy-spatial", "tantivy-common", "raddle"];

pub type Result<T> = std::result::Result<T, Error>;

/// The lower query layer reports bound refusals as invalid arguments,
/// not structured counts. Never reconstruct numbers by parsing a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    Declaration,
    IncompatibleSchema,
    ForeignField,
    Parse,
    InvalidArgument,
    ConflictingRanking,
    MissingIdentity,
    Storage,
}

/// Own both renderings. A command returning a Result prints Debug, whereas
/// a caller reporting a diagnostic typically prints Display. Neither needs
/// the original error object or its source chain.
pub struct Error {
    kind: ErrorKind,
    display: String,
    debug: String,
}

impl Error {
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    fn new(kind: ErrorKind, error: impl fmt::Display + fmt::Debug) -> Self {
        Self {
            kind,
            display: error.to_string(),
            debug: format!("{error:?}"),
        }
    }

    fn engine(error: tantivy::TantivyError) -> Self {
        let kind = match error {
            tantivy::TantivyError::InvalidArgument(_) => ErrorKind::InvalidArgument,
            _ => ErrorKind::Storage,
        };
        Self::new(kind, error)
    }

    fn parse(error: crate::query::QueryParserError) -> Self {
        Self::new(ErrorKind::Parse, error)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.debug)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display)
    }
}

impl std::error::Error for Error {}

/// Compile-time proofs of the write boundary. Each failing example names
/// its expected error, beside one passing twin.
///
/// Passing twin: prepare, publish, then add.
/// ```
/// use riffle::consumer::Declaration;
/// let dir = tempfile::tempdir().unwrap();
/// let mut b = Declaration::builder();
/// b.labels("key", "alias", "terms", "folded").unwrap();
/// let geo = b.sphere("geometry").unwrap();
/// let tag = b.text("tag").unwrap();
/// let schema = b.build().unwrap();
/// let mut w = schema.create_writer(dir.path(), 15_000_000).unwrap();
/// let p = w.prepare("x").unwrap();
/// p.publish().unwrap();
/// let mut r = schema.record("a").unwrap();
/// r.text(&tag, "t").unwrap();
/// r.geojson(&geo, br#"{"type":"Point","coordinates":[0,0]}"#).unwrap();
/// w.add(r).unwrap();
/// w.finish().unwrap();
/// ```
///
/// Add while a preparation is alive.
/// ```compile_fail,E0499
/// use riffle::consumer::Declaration;
/// let dir = tempfile::tempdir().unwrap();
/// let mut b = Declaration::builder();
/// b.labels("key", "alias", "terms", "folded").unwrap();
/// let schema = b.build().unwrap();
/// let mut w = schema.create_writer(dir.path(), 15_000_000).unwrap();
/// let p = w.prepare("x").unwrap();
/// w.add(schema.record("a").unwrap()).unwrap();
/// p.publish().unwrap();
/// ```
///
/// A plain commit.
/// ```compile_fail,E0599
/// use riffle::consumer::Declaration;
/// let dir = tempfile::tempdir().unwrap();
/// let mut b = Declaration::builder();
/// b.labels("key", "alias", "terms", "folded").unwrap();
/// let schema = b.build().unwrap();
/// let mut w = schema.create_writer(dir.path(), 15_000_000).unwrap();
/// w.commit().unwrap();
/// ```
///
/// Use after finish.
/// ```compile_fail,E0382
/// use riffle::consumer::Declaration;
/// let dir = tempfile::tempdir().unwrap();
/// let mut b = Declaration::builder();
/// b.labels("key", "alias", "terms", "folded").unwrap();
/// let schema = b.build().unwrap();
/// let mut w = schema.create_writer(dir.path(), 15_000_000).unwrap();
/// w.finish().unwrap();
/// w.prepare("late").unwrap();
/// ```
///
/// A spatial handle is write only.
/// ```compile_fail,E0308
/// use riffle::consumer::{Declaration, Field, GeoJson, Hit};
/// fn read(hit: &Hit, geo: &Field<GeoJson>) { let _ = hit.bytes(geo); }
/// ```
///
/// A record cannot outlive its declaration.
/// ```compile_fail,E0597
/// use riffle::consumer::Declaration;
/// let record = {
///     let mut b = Declaration::builder();
///     b.labels("key", "alias", "terms", "folded").unwrap();
///     let schema = b.build().unwrap();
///     schema.record("a").unwrap()
/// };
/// drop(record);
/// ```
///
/// The engine writer underneath is not reachable.
/// ```compile_fail,E0599
/// use riffle::consumer::Declaration;
/// let dir = tempfile::tempdir().unwrap();
/// let mut b = Declaration::builder();
/// b.labels("key", "alias", "terms", "folded").unwrap();
/// let schema = b.build().unwrap();
/// let w = schema.create_writer(dir.path(), 15_000_000).unwrap();
/// w.merge(&[]);
/// ```
///
/// Drain the submitted groups before further maintenance.
/// ```
/// use riffle::consumer::{Maintenance, Segment};
/// fn drain(mut m: Maintenance, group: &[Segment]) {
///     for result in m.submit(&[group]).unwrap() {
///         result.unwrap();
///     }
///     m.collect_garbage().unwrap();
///     m.prepare("new").unwrap().publish().unwrap();
///     m.finish().unwrap();
/// }
/// ```
///
/// ```compile_fail,E0499
/// use riffle::consumer::{Maintenance, Segment};
/// fn outstanding(mut m: Maintenance, group: &[Segment]) {
///     let mut pending = m.submit(&[group]).unwrap();
///     m.prepare("new").unwrap();
///     let _ = pending.next();
/// }
/// ```
///
/// ```compile_fail,E0502
/// use riffle::consumer::{Maintenance, Segment};
/// fn outstanding(mut m: Maintenance, group: &[Segment]) {
///     let mut pending = m.submit(&[group]).unwrap();
///     m.collect_garbage().unwrap();
///     let _ = pending.next();
/// }
/// ```
///
/// ```compile_fail,E0505
/// use riffle::consumer::{Maintenance, Segment};
/// fn outstanding(mut m: Maintenance, group: &[Segment]) {
///     let mut pending = m.submit(&[group]).unwrap();
///     m.finish().unwrap();
///     let _ = pending.next();
/// }
/// ```
///
/// Maintenance has no record writes, plain commit or raw merge handle.
/// ```compile_fail,E0599
/// use riffle::consumer::Maintenance;
/// fn forbidden(mut m: Maintenance, r: riffle::consumer::Record<'_>) { m.add(r); }
/// ```
/// ```compile_fail,E0599
/// use riffle::consumer::Maintenance;
/// fn forbidden(mut m: Maintenance) { m.delete("a"); }
/// ```
/// ```compile_fail,E0599
/// use riffle::consumer::Maintenance;
/// fn forbidden(mut m: Maintenance) { m.commit(); }
/// ```
/// ```compile_fail,E0599
/// use riffle::consumer::Maintenance;
/// fn forbidden(mut m: Maintenance) { m.merge(&[]); }
/// ```
///
/// A public inventory row alone cannot manufacture a merge selection.
/// ```compile_fail,E0451
/// use riffle::consumer::Segment;
/// fn forge(row: Segment) -> Segment {
///     Segment { id: "fake".into(), max_doc: 1, live_docs: 1, deleted_docs: 0, ..row }
/// }
/// ```
#[doc(hidden)]
pub mod boundary_proofs {}
