//! Process-wide spatial reader diagnostics for isolated measurement runs.
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

pub(crate) static READERS: AtomicU64 = AtomicU64::new(0);
pub(crate) static CAPTURES: AtomicU64 = AtomicU64::new(0);
pub(super) static LEGACY: AtomicU64 = AtomicU64::new(0);
pub(super) static DECODES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct Counts {
    /// Successful finishes, not calls to SpatialFieldReader::open.
    pub readers: u64,
    /// Component open attempts through PluginReaderContext.
    pub captures: u64,
    /// By-name component open attempts outside reader construction.
    pub legacy: u64,
    /// CompositeFile::open attempts (not lightweight spatial footer checks).
    pub decodes: u64,
}

impl Counts {
    pub fn now() -> Self {
        Self {
            readers: READERS.load(Ordering::Relaxed),
            captures: CAPTURES.load(Ordering::Relaxed),
            legacy: LEGACY.load(Ordering::Relaxed),
            decodes: DECODES.load(Ordering::Relaxed),
        }
    }

    pub fn elapsed(self) -> Self {
        let end = Self::now();
        Self {
            readers: end.readers - self.readers,
            captures: end.captures - self.captures,
            legacy: end.legacy - self.legacy,
            decodes: end.decodes - self.decodes,
        }
    }
}
