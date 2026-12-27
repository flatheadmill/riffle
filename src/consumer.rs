//! Checked reads and controlled writes to a declared spatial index with a fuzzy label family.
//!
//! Inspect the opaque commit payload before admitting a snapshot. The
//! declaration fixes the physical field order, analyzers and spatial owner.
//! Handles bind both record admission and hit access to that declaration.

mod declaration;
mod read;
mod record;
mod write;

use std::fmt;

pub use declaration::{Builder, Declaration, Field, Identity};
pub use read::{inspect, Hit, Inspection, Limits, Match, Results, Snapshot};
pub use record::{GeoJson, Record};
pub use write::{Generation, Prepared, Segment, Writer};

/// Engine sources to retain when recording a workspace lockfile's provenance.
pub const ENGINE_PACKAGES: &[&str] = &["tantivy", "tantivy-spatial", "tantivy-common"];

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
