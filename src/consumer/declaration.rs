use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::sync::Arc;

use tantivy::schema::{
    is_valid_field_name, Field as Physical, IndexRecordOption, Schema, SchemaBuilder,
    TextFieldIndexing, TextOptions, INDEXED, STORED, STRING,
};

use super::{Error, ErrorKind, GeoJson, Group, Result};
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
    group: Option<Group>,
}

impl Declaration {
    /// The one repeated group, if declared.
    pub fn group(&self) -> Option<&Group> {
        self.group.as_ref()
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
    repeated: bool,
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
    /// For a map named `tags`, use `tags:value` for the empty key and
    /// `tags.x\.y:value` for the literal key `x.y`. Write four backslashes
    /// in query text per literal backslash: `tags.a\\\\b:value` addresses
    /// `a\b`, whereas `tags.a\\b:value` addresses `ab`. U+0000 and U+0001
    /// are reserved in keys and query paths, not in values.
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

    /// Declare one group of optional, exact indexed strings. Child IDs start
    /// at one in the supplied order, which is part of the schema identity.
    pub fn repeated_strings(&mut self, name: &str, children: &[&str]) -> Result<()> {
        if self.repeated {
            return Err(Error::new(
                ErrorKind::Declaration,
                "duplicate repeated group",
            ));
        }
        if children.is_empty() || children.iter().any(|s| !is_valid_field_name(s)) {
            return Err(Error::new(
                ErrorKind::Declaration,
                "invalid repeated children",
            ));
        }
        let count = u32::try_from(children.len())
            .map_err(|_| Error::new(ErrorKind::Declaration, "too many children"))?;
        let fields = (1..=count)
            .zip(children)
            .map(|(id, &child)| raddle::Child::string(id, child, true));
        self.reserve(&[name])?;
        // The leaf validates the entire group before changing the schema.
        if let Err(error) = raddle::Group::add_to_schema(&mut self.schema, name, fields) {
            self.names.remove(name);
            return Err(Error::new(ErrorKind::Declaration, error));
        }
        self.repeated = true;
        Ok(())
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
        let schema = self.schema.build();
        let group = raddle::Group::optional_from_schema(&schema)
            .map_err(|e| Error::new(ErrorKind::Declaration, e))?
            .map(|inner| Group {
                owner: self.owner.clone(),
                inner,
            });
        Ok(Declaration {
            owner: self.owner,
            schema,
            group,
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
