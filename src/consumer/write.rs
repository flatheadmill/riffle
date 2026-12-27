use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tantivy::{Index, Term};

use super::{
    Declaration, Error, ErrorKind, Generation, Inspection, Maintenance, Prepared, Record, Result,
    Snapshot,
};
use crate::fuzzy;

/// Single indexing thread, explicit publication, no automatic merges.
pub struct Writer<'a> {
    declaration: &'a Declaration,
    maintenance: Maintenance,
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
        let maintenance = Maintenance::lock(index, 1, memory)?;
        // Opening an index does not lock its generation. Check only now.
        let index = &maintenance.index;
        self.check(index, &index.load_metas().map_err(Error::engine)?)?;
        Ok(Writer {
            declaration: self,
            maintenance,
        })
    }
}

impl Writer<'_> {
    pub fn generation(&self) -> Result<Generation> {
        self.maintenance.generation()
    }

    pub fn damaged_files(&self) -> Result<HashSet<PathBuf>> {
        self.maintenance.damaged_files()
    }

    /// Open fresh readers against the latest committed generation, not
    /// the metadata seen before obtaining the lock.
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.maintenance.check_ready()?;
        Inspection::from_index(self.maintenance.index.clone())?.snapshot(self.declaration)
    }

    pub fn add(&mut self, record: Record<'_>) -> Result<()> {
        self.maintenance.check_ready()?;
        if !Arc::ptr_eq(&self.declaration.owner, &record.declaration.owner) {
            return Err(Error::new(
                ErrorKind::ForeignField,
                "record belongs to another declaration",
            ));
        }
        self.maintenance
            .writer
            .add_document(record.document)
            .map_err(Error::engine)?;
        Ok(())
    }

    /// Stage an exact identity deletion. Publishing a replacement payload
    /// remains a separate decision of the caller.
    pub fn delete(&mut self, identity: &str) -> Result<()> {
        self.maintenance.check_ready()?;
        if identity.is_empty() {
            return Err(Error::new(ErrorKind::InvalidArgument, "empty identity"));
        }
        self.maintenance.writer.delete_term(Term::from_field_text(
            self.declaration.labels.identity,
            identity,
        ));
        Ok(())
    }

    /// Flush pending records without publishing. If preparation fails or
    /// is abandoned, a later commit cannot accidentally adopt its batch.
    pub fn prepare(&mut self, payload: &str) -> Result<Prepared<'_>> {
        self.maintenance.prepare(payload)
    }

    pub fn collect_garbage(&self) -> Result<()> {
        self.maintenance.collect_garbage()
    }

    /// Join workers and release the lock. Never issue a trailing commit.
    pub fn finish(self) -> Result<()> {
        self.maintenance.finish()
    }
}
