use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use raddle::RaddlePlugin;
use sha2::{Digest, Sha256};
use tantivy::index::IndexMeta;
use tantivy::schema::Schema;
use tantivy::{Index, IndexSettings, SegmentPlugin};

use super::{Declaration, Error, ErrorKind, Result};

/// Canonical engine facts for an application's own checkpoint format.
#[derive(Debug, PartialEq, Eq)]
pub struct Identity {
    pub schema_sha256: String,
    pub settings: serde_json::Value,
    /// Spatial components first, followed by any repeated-row components.
    pub extensions: Vec<String>,
}

// Spatial ownership is unconditional, even for a schema with no geometry.
// Only the repeated group can add a second owner.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Owners {
    rows: bool,
}

impl Owners {
    fn extensions(self) -> impl Iterator<Item = &'static str> {
        let rows = if self.rows {
            RaddlePlugin::EXTENSIONS
        } else {
            &[]
        };
        crate::spatial::EXTENSIONS.iter().chain(rows).copied()
    }

    fn identity(self, schema: &Schema, settings: &IndexSettings) -> Result<Identity> {
        let storage = |error| Error::new(ErrorKind::Storage, error);
        let bytes = serde_json::to_vec(schema).map_err(storage)?;
        Ok(Identity {
            schema_sha256: format!("{:x}", Sha256::digest(bytes)),
            settings: serde_json::to_value(settings).map_err(storage)?,
            extensions: self.extensions().map(str::to_owned).collect(),
        })
    }

    fn classify(meta: &IndexMeta) -> Result<Self> {
        let rows = raddle::Group::optional_from_schema(&meta.schema)
            .map_err(ownership_error)?
            .is_some();
        let owners = Self { rows };
        let persisted = &meta.persisted_custom_extensions;
        let required: BTreeSet<_> = persisted.iter().map(String::as_str).collect();
        if required.len() != persisted.len() {
            return Err(Error::new(
                ErrorKind::IncompatibleSchema,
                "duplicate persisted extension",
            ));
        }
        crate::check_extensions(&owners.extensions().collect(), &required)
            .map_err(ownership_error)?;
        Ok(owners)
    }

    pub(super) fn plugins(self, schema: &Schema) -> tantivy::Result<Vec<Arc<dyn SegmentPlugin>>> {
        let mut plugins = vec![crate::opaque_spatial_plugin()];
        if self.rows {
            plugins.push(Arc::new(RaddlePlugin::new(schema)?));
        }
        Ok(plugins)
    }
}

impl Declaration {
    pub(super) fn owners(&self) -> Owners {
        Owners {
            rows: self.group().is_some(),
        }
    }

    pub fn identity(&self) -> Result<Identity> {
        self.owners()
            .identity(&self.schema, &IndexSettings::default())
    }
}

/// Plugin-checked metadata, not a validation of any component bytes.
/// The inventory is advisory until a snapshot or a locked open.
pub struct Inspection {
    pub(super) index: Index,
    pub(super) meta: IndexMeta,
    owners: Owners,
}

/// Classify the committed schema and extensions before attaching any owners.
/// Payloads never select plugins. No writer or segment reader is opened.
pub fn inspect(path: impl AsRef<Path>) -> Result<Inspection> {
    let mut loaded = Inspection::load(Index::open_in_dir(path).map_err(Error::engine)?)?;
    let plugins = loaded
        .owners
        .plugins(&loaded.meta.schema)
        .map_err(Error::engine)?;
    for plugin in plugins {
        loaded.index.register_plugin(plugin);
    }
    loaded.verify_plugins()
}

// These checks concern only declarations, even when malformed group
// metadata reaches us as an I/O error. Keep the original diagnostic.
fn ownership_error(error: tantivy::TantivyError) -> Error {
    Error::new(ErrorKind::IncompatibleSchema, error)
}

fn incompatible() -> Error {
    Error::new(
        ErrorKind::IncompatibleSchema,
        "unexpected index declaration",
    )
}

impl Inspection {
    fn load(index: Index) -> Result<Self> {
        let meta = index.load_metas().map_err(Error::engine)?;
        if index.schema() != meta.schema || index.settings() != &meta.index_settings {
            return Err(incompatible());
        }
        let owners = Owners::classify(&meta)?;
        Ok(Self {
            index,
            meta,
            owners,
        })
    }

    fn verify_plugins(self) -> Result<Self> {
        crate::check_plugins(
            self.index.custom_plugins(),
            Some(&self.meta.persisted_custom_extensions),
        )
        .map_err(ownership_error)?;
        Ok(self)
    }

    // A post-lock check or writer snapshot must verify the owners this
    // handle already has, never register new ones on a clone.
    pub(super) fn from_index(index: Index) -> Result<Self> {
        Self::load(index)?.verify_plugins()
    }

    pub fn payload(&self) -> Option<&str> {
        self.meta.payload.as_deref()
    }

    pub fn segment_count(&self) -> usize {
        self.meta.segments.len()
    }

    /// Committed facts in the same canonical order as [`Declaration::identity`].
    pub fn identity(&self) -> Result<Identity> {
        self.owners
            .identity(&self.meta.schema, &self.meta.index_settings)
    }

    fn matches(&self, declaration: &Declaration) -> bool {
        self.owners == declaration.owners()
            && self.meta.schema == declaration.schema
            && self.meta.index_settings == IndexSettings::default()
    }

    pub(super) fn check(&self, declaration: &Declaration) -> Result<()> {
        if !self.matches(declaration) {
            return Err(incompatible());
        }
        Ok(())
    }

    /// Select exactly one declaration by schema value, settings and verified
    /// owner set, not by a serialized digest. Keep its associated handles or
    /// other application data together with the declaration.
    pub fn select<T>(
        &self,
        candidates: impl IntoIterator<Item = (Declaration, T)>,
    ) -> Result<(Declaration, T)> {
        let mut matches = candidates.into_iter().filter(|(d, _)| self.matches(d));
        let found = matches.next().ok_or_else(incompatible)?;
        if matches.next().is_some() {
            return Err(Error::new(
                ErrorKind::Declaration,
                "ambiguous index declaration",
            ));
        }
        Ok(found)
    }
}
