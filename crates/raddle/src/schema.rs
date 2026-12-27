use std::collections::BTreeSet;
use std::io;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tantivy::schema::{Field, FieldType, Schema};

use super::invalid;

pub(super) const TYPE_NAME: &str = "raddle-experiment-v0";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    U64,
    Str,
}

impl Kind {
    pub(super) fn tag(self) -> u32 {
        match self {
            Self::U64 => 1,
            Self::Str => 2,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Child {
    pub id: u32,
    pub name: String,
    pub kind: Kind,
    pub indexed: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Parameters {
    pub version: u32,
    pub fields: Vec<Child>,
}

#[derive(Clone)]
pub(super) struct GroupSchema {
    pub field: Field,
    pub fields: Vec<Child>,
    pub digest: [u8; 32],
}

impl GroupSchema {
    pub fn memory_bytes(&self) -> usize {
        self.fields.capacity() * std::mem::size_of::<Child>()
            + self
                .fields
                .iter()
                .map(|child| child.name.capacity())
                .sum::<usize>()
    }

    pub fn from_schema(schema: &Schema) -> io::Result<Self> {
        Self::optional_from_schema(schema)?.ok_or_else(|| invalid("missing raddle schema"))
    }

    pub fn optional_from_schema(schema: &Schema) -> io::Result<Option<Self>> {
        let mut groups = schema.fields().filter_map(|(field, entry)| {
            if let FieldType::Custom(options) = entry.field_type() {
                if options.type_name() == TYPE_NAME {
                    return Some((field, entry.name(), options));
                }
            }
            None
        });
        let Some((field, name, options)) = groups.next() else {
            return Ok(None);
        };
        if groups.next().is_some() {
            return Err(invalid("v0 supports exactly one repeated group"));
        }
        let params: Parameters = serde_json::from_value(options.params().clone())
            .map_err(|error| invalid(format!("invalid raddle schema: {error}")))?;
        if params.version != 0 {
            return Err(invalid("unsupported raddle schema version"));
        }
        let mut names = BTreeSet::new();
        let mut previous = None;
        for child in &params.fields {
            if previous.is_some_and(|id| id >= child.id)
                || child.name.is_empty()
                || !names.insert(&child.name)
            {
                return Err(invalid(
                    "child IDs must increase and child names must be unique",
                ));
            }
            if child.indexed && child.kind != Kind::Str {
                return Err(invalid(
                    "v0 indexes exact strings; numeric predicates use columns",
                ));
            }
            previous = Some(child.id);
        }
        u32::try_from(params.fields.len()).map_err(|_| invalid("too many child fields"))?;
        // Canonical preimage: [group field name, custom type name, parameters]. Every JSON
        // object is recursively sorted by key; array order and explicit values are preserved.
        // Typed schema validation excludes floating parameters and implicit/default options.
        let identity = serde_json::json!([name, TYPE_NAME, options.params()]);
        let bytes =
            serde_json::to_vec(&canonical(identity)).map_err(|error| invalid(error.to_string()))?;
        Ok(Some(Self {
            field,
            fields: params.fields,
            digest: Sha256::digest(bytes).into(),
        }))
    }

    pub fn ordinal(&self, id: u32) -> io::Result<usize> {
        self.fields
            .binary_search_by_key(&id, |field| field.id)
            .map_err(|_| invalid(format!("unknown child field {id}")))
    }
}

fn canonical(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(object) => {
            let mut entries: Vec<_> = object.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, canonical(value)))
                    .collect(),
            )
        }
        Value::Array(array) => Value::Array(array.into_iter().map(canonical).collect()),
        value => value,
    }
}
