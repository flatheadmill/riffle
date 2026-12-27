use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tantivy::index::IndexMeta;
use tantivy::schema::{
    is_valid_field_name, Field as Physical, IndexRecordOption, Schema, SchemaBuilder,
    TextFieldIndexing, TextOptions, INDEXED, STORED, STRING,
};
use tantivy::{Index, IndexSettings};

use super::{Error, ErrorKind, GeoJson, Result};
use crate::fuzzy;

/// A field of type T. Even an identical slot in a second declaration
/// is not this field. Cloning a handle preserves its original owner.
#[derive(Clone)]
pub struct Field<T> {
    owner: Arc<()>,
    ordinal: u32,
    value: PhantomData<T>,
}

impl<T> Field<T> {
    pub(super) fn resolve(&self, owner: &Arc<()>) -> Result<Physical> {
        if !Arc::ptr_eq(owner, &self.owner) {
            return Err(Error::new(
                ErrorKind::ForeignField,
                "field belongs to another declaration",
            ));
        }
        Ok(Physical::from_field_id(self.ordinal))
    }
}

/// An ordered declaration with one identity and fuzzy label family.
pub struct Declaration {
    pub(super) owner: Arc<()>,
    pub(super) schema: Schema,
    pub(super) labels: fuzzy::Fields,
}

/// Canonical engine facts for an application's own checkpoint format.
pub struct Identity {
    pub schema_sha256: String,
    pub settings: serde_json::Value,
    pub extensions: Vec<String>,
}

impl Declaration {
    pub fn identity(&self) -> Result<Identity> {
        let storage = |error| Error::new(ErrorKind::Storage, error);
        let bytes = serde_json::to_vec(&self.schema).map_err(storage)?;
        Ok(Identity {
            schema_sha256: format!("{:x}", Sha256::digest(bytes)),
            settings: serde_json::to_value(IndexSettings::default()).map_err(storage)?,
            extensions: crate::opaque_spatial_plugin()
                .extensions()
                .iter()
                .map(|s| s.to_string())
                .collect(),
        })
    }

    pub(super) fn check(&self, index: &Index, meta: &IndexMeta) -> Result<()> {
        if index.schema() != self.schema
            || meta.schema != self.schema
            || index.settings() != &meta.index_settings
            || meta.index_settings != IndexSettings::default()
            || meta.persisted_custom_extensions != crate::opaque_spatial_plugin().extensions()
        {
            return Err(Error::new(
                ErrorKind::IncompatibleSchema,
                "unexpected index declaration",
            ));
        }
        Ok(())
    }

    pub fn builder() -> Builder {
        Builder::default()
    }
}

#[derive(Default)]
pub struct Builder {
    owner: Arc<()>,
    schema: SchemaBuilder,
    names: BTreeSet<String>,
    labels: Option<fuzzy::Fields>,
}

impl Builder {
    // Validate a whole role before adding any fields. The physical builder
    // panics on duplicate or invalid names.
    fn reserve(&mut self, names: &[&str]) -> Result<()> {
        for (i, &name) in names.iter().enumerate() {
            if !is_valid_field_name(name) || self.names.contains(name) || names[..i].contains(&name)
            {
                return Err(Error::new(
                    ErrorKind::Declaration,
                    format!("invalid or duplicate field: {name}"),
                ));
            }
        }
        self.names.extend(names.iter().map(|name| name.to_string()));
        Ok(())
    }

    fn handle<T>(&self, field: Physical) -> Field<T> {
        Field {
            owner: self.owner.clone(),
            ordinal: field.field_id(),
            value: PhantomData,
        }
    }

    /// Exact indexed text, including repeated values in stored order.
    pub fn text(&mut self, name: &str) -> Result<Field<String>> {
        self.reserve(&[name])?;
        let field = self.schema.add_text_field(name, STRING | STORED);
        Ok(self.handle(field))
    }

    pub fn unsigned(&mut self, name: &str) -> Result<Field<u64>> {
        self.reserve(&[name])?;
        let field = self.schema.add_u64_field(name, INDEXED | STORED);
        Ok(self.handle(field))
    }

    /// Exact string keys and values, without dotted-key expansion.
    pub fn string_map(&mut self, name: &str) -> Result<Field<BTreeMap<String, String>>> {
        self.reserve(&[name])?;
        let field = self.schema.add_json_field(name, STRING | STORED);
        Ok(self.handle(field))
    }

    pub fn bytes(&mut self, name: &str) -> Result<Field<Vec<u8>>> {
        self.reserve(&[name])?;
        let field = self.schema.add_bytes_field(name, STORED);
        Ok(self.handle(field))
    }

    /// Opaque GeoJSON indexed on the sphere, separate from stored bytes.
    pub fn sphere(&mut self, name: &str) -> Result<Field<GeoJson>> {
        self.reserve(&[name])?;
        let field =
            self.schema
                .add_custom_field(name, "spatial", serde_json::json!({"index":"sphere"}));
        Ok(self.handle(field))
    }

    /// Declare the identity, stored labels and both postings together.
    /// The canonical field is also the default for unqualified queries.
    pub fn labels(
        &mut self,
        identity: &str,
        stored: &str,
        canonical: &str,
        folded: &str,
    ) -> Result<()> {
        if self.labels.is_some() {
            return Err(Error::new(ErrorKind::Declaration, "duplicate label family"));
        }
        self.reserve(&[identity, stored, canonical, folded])?;
        let analyzed = |tokenizer: &str| {
            TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer(tokenizer)
                    .set_index_option(IndexRecordOption::WithFreqs),
            )
        };
        self.labels = Some(fuzzy::Fields {
            identity: self.schema.add_text_field(identity, STRING | STORED),
            stored: self.schema.add_text_field(stored, STRING | STORED),
            canonical: self
                .schema
                .add_text_field(canonical, analyzed(fuzzy::NAME_TOKENIZER)),
            folded: self
                .schema
                .add_text_field(folded, analyzed(fuzzy::FOLDED_NAME_TOKENIZER)),
        });
        Ok(())
    }

    pub fn build(self) -> Result<Declaration> {
        Ok(Declaration {
            owner: self.owner,
            schema: self.schema.build(),
            labels: self
                .labels
                .ok_or_else(|| Error::new(ErrorKind::Declaration, "missing label family"))?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_roles_do_not_panic_or_reserve_partial_families() {
        let mut b = Declaration::builder();
        assert!(b.text("-invalid").is_err());
        b.unsigned("sequence").unwrap();
        assert!(b.text("sequence").is_err());
        assert!(b.labels("key", "alias", "terms", "terms").is_err());
        b.labels("key", "alias", "terms", "folded").unwrap();
        assert!(b.labels("a", "b", "c", "d").is_err());
        assert!(b.build().is_ok());
        assert!(Declaration::builder().build().is_err());
    }
}
