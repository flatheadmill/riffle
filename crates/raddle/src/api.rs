use std::ops::RangeInclusive;

use tantivy::schema::{Field, Schema, SchemaBuilder};
use tantivy::{SegmentReader, TantivyDocument};

use crate::input::Admission;
use crate::schema::{Child as SchemaChild, GroupSchema, Kind, TYPE_NAME};
use crate::writer::{InputRows, Scalar};
use crate::{invalid, reader};

/// A child field in the single repeated group. IDs are stable schema identifiers.
#[derive(Clone)]
pub struct Child(SchemaChild);

impl Child {
    /// An optional unsigned integer, queried by an inclusive range.
    pub fn u64(id: u32, name: impl Into<String>) -> Self {
        Self(SchemaChild {
            id,
            name: name.into(),
            kind: Kind::U64,
            indexed: false,
        })
    }

    /// An optional UTF-8 string. Indexed strings support exact, case-sensitive equality.
    pub fn string(id: u32, name: impl Into<String>, indexed: bool) -> Self {
        Self(SchemaChild {
            id,
            name: name.into(),
            kind: Kind::Str,
            indexed,
        })
    }
}

/// A validated group bound to an index schema. Its handles remain valid after reopening the
/// same schema; they cannot be used with a different group definition.
#[derive(Clone)]
pub struct Group {
    schema: GroupSchema,
}

/// A schema-bound unsigned child handle.
#[derive(Clone, Copy, Debug)]
pub struct U64Field {
    id: u32,
    digest: [u8; 32],
}

/// A schema-bound string child handle. Equality also requires the child to be indexed.
#[derive(Clone, Copy, Debug)]
pub struct StringField {
    id: u32,
    digest: [u8; 32],
}

fn same_schema(expected: &[u8; 32], supplied: &[u8; 32]) -> tantivy::Result<()> {
    if expected != supplied {
        return Err(invalid("field or row belongs to another group schema").into());
    }
    Ok(())
}

impl Group {
    /// Adds a validated v0 custom-field definition. Child IDs must be strictly increasing,
    /// with unique nonempty names. The completed schema must contain exactly one Raddle group.
    pub fn add_to_schema(
        builder: &mut SchemaBuilder,
        name: &str,
        children: impl IntoIterator<Item = Child>,
    ) -> tantivy::Result<Field> {
        if name.is_empty() {
            return Err(invalid("group name must not be empty").into());
        }
        let children: Vec<_> = children.into_iter().map(|child| child.0).collect();
        let parameters = serde_json::json!({"version": 0, "fields": children});
        // Validate before mutating the caller's builder.
        let mut trial = Schema::builder();
        trial.add_custom_field(name, TYPE_NAME, parameters.clone());
        GroupSchema::from_schema(&trial.build())?;
        Ok(builder.add_custom_field(name, TYPE_NAME, parameters))
    }

    /// Resolves and validates the single Raddle group in an existing or newly built schema.
    pub fn from_schema(schema: &Schema) -> tantivy::Result<Self> {
        Ok(Self {
            schema: GroupSchema::from_schema(schema)?,
        })
    }

    /// Like [`Self::from_schema`], but returns `None` if there is no Raddle field.
    /// A malformed field or a second group is still an error.
    pub fn optional_from_schema(schema: &Schema) -> tantivy::Result<Option<Self>> {
        Ok(GroupSchema::optional_from_schema(schema)?.map(|schema| Self { schema }))
    }

    /// The Tantivy field holding this group in the schema it was resolved from.
    pub fn field(&self) -> Field {
        self.schema.field
    }

    /// Resolves an unsigned child by name.
    pub fn u64_field(&self, name: &str) -> tantivy::Result<U64Field> {
        let child = self.child(name, Kind::U64)?;
        Ok(U64Field {
            id: child.id,
            digest: self.schema.digest,
        })
    }

    /// Resolves a string child for ingestion, whether indexed or not.
    pub fn string_field(&self, name: &str) -> tantivy::Result<StringField> {
        Ok(self.string_handle(self.child(name, Kind::Str)?))
    }

    /// Resolves a string child for exact equality without opening a segment.
    pub fn indexed_string_field(&self, name: &str) -> tantivy::Result<StringField> {
        let child = self.child(name, Kind::Str)?;
        if !child.indexed {
            return Err(invalid("string child is not indexed").into());
        }
        Ok(self.string_handle(child))
    }

    fn string_handle(&self, child: &SchemaChild) -> StringField {
        StringField {
            id: child.id,
            digest: self.schema.digest,
        }
    }

    fn child(&self, name: &str, kind: Kind) -> tantivy::Result<&SchemaChild> {
        self.schema
            .fields
            .iter()
            .find(|child| child.name == name && child.kind == kind)
            .ok_or_else(|| invalid("unknown child name or wrong scalar type").into())
    }

    /// Makes an empty observation; missing children are distinct from zero or empty string.
    pub fn row(&self) -> Row {
        Row {
            digest: self.schema.digest,
            values: Vec::new(),
        }
    }

    /// Validates and attaches a complete parent's observations. The document is unchanged on
    /// error. Repeated attachment is rejected, including a previous empty group.
    ///
    /// This enforces structural and deterministic per-parent admission limits. Worker memory,
    /// cumulative counts and I/O remain runtime limits; a raw malformed producer can fail a
    /// writer. After such failure, drop that writer and reopen a fresh one at the last commit.
    pub fn attach(
        &self,
        document: &mut TantivyDocument,
        rows: impl IntoIterator<Item = Row>,
    ) -> tantivy::Result<()> {
        if document.get_all(self.schema.field).next().is_some() {
            return Err(invalid("one repeated group value is allowed per parent").into());
        }
        let (payload, _) = self.encode(rows)?;
        document.add_custom(self.schema.field, &payload);
        Ok(())
    }

    /// Encoded bytes and conservative decoded cost from the actual admission path.
    #[cfg(feature = "measure")]
    pub fn admission_bytes(
        &self,
        rows: impl IntoIterator<Item = Row>,
    ) -> tantivy::Result<(usize, u64)> {
        let (payload, cost) = self.encode(rows)?;
        Ok((payload.len(), cost))
    }

    fn encode(&self, rows: impl IntoIterator<Item = Row>) -> tantivy::Result<(Vec<u8>, u64)> {
        let mut admission = Admission::new(&self.schema);
        let mut input: InputRows = Vec::new();
        for row in rows {
            same_schema(&self.schema.digest, &row.digest)?;
            admission.row(&row.values)?;
            input.push(row.values);
        }
        let payload = serde_json::to_vec(&input).map_err(|error| invalid(error.to_string()))?;
        crate::input::encoded(&payload)?;
        Ok((payload, admission.cost))
    }
}

/// One schema-bound observation. Values are optional scalars; explicit null is unsupported.
#[derive(Clone)]
pub struct Row {
    digest: [u8; 32],
    values: Vec<(u32, Scalar)>,
}

impl Row {
    /// Adds a present unsigned scalar. A second value for the same child is rejected.
    pub fn set_u64(&mut self, field: U64Field, value: u64) -> tantivy::Result<()> {
        same_schema(&self.digest, &field.digest)?;
        self.set(field.id, Scalar::U64(value))
    }

    /// Adds a present string, including an empty string. A duplicate child is rejected.
    pub fn set_str(&mut self, field: StringField, value: impl Into<String>) -> tantivy::Result<()> {
        same_schema(&self.digest, &field.digest)?;
        self.set(field.id, Scalar::Str(value.into()))
    }

    fn set(&mut self, id: u32, value: Scalar) -> tantivy::Result<()> {
        if self.values.iter().any(|(existing, _)| *existing == id) {
            return Err(invalid("duplicate scalar child in observation").into());
        }
        self.values.push((id, value));
        Ok(())
    }
}

/// A validated group bound to the caller's existing segment and alive snapshot.
pub struct GroupReader<'s> {
    inner: reader::Reader<'s>,
}

/// Sorted observation IDs belonging to one particular group-reader instance and snapshot.
/// These are observation coordinates, not Tantivy parent document IDs.
pub struct RowMatches<'r, 's> {
    inner: reader::Matches<'r, 's>,
}

#[cfg(feature = "measure")]
static OPENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl<'s> GroupReader<'s> {
    /// Process-wide attempts to open a group, including opens inside scorers.
    #[cfg(feature = "measure")]
    pub fn open_count() -> u64 {
        OPENS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Process-wide structural validation attempts, including merge and unregistered decoding.
    #[cfg(feature = "measure")]
    pub fn validation_count() -> u64 {
        reader::VALIDATIONS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Process-wide uncached group opens without a registered plugin.
    #[cfg(feature = "measure")]
    pub fn legacy_open_count() -> u64 {
        reader::LEGACY_OPENS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Borrow this segment reader's validated group and apply its own alive snapshot.
    /// Without a registered owner this instead reads and validates the five files by name.
    pub fn open(segment: &'s SegmentReader) -> tantivy::Result<Self> {
        #[cfg(feature = "measure")]
        OPENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Self {
            inner: reader::Reader::open(segment)?,
        })
    }

    /// Structural observation count, including rows belonging to deleted parents.
    pub fn num_rows(&self) -> u32 {
        self.inner.bundle.num_rows()
    }

    /// Matches live observations with a present unsigned value in the inclusive range.
    pub fn range(
        &self,
        field: U64Field,
        range: RangeInclusive<u64>,
    ) -> tantivy::Result<RowMatches<'_, 's>> {
        same_schema(&self.inner.bundle.schema.digest, &field.digest)?;
        Ok(RowMatches {
            inner: self.inner.range(field.id, range)?,
        })
    }

    /// Matches live observations by exact string equality on an indexed child.
    pub fn equal(&self, field: StringField, text: &str) -> tantivy::Result<RowMatches<'_, 's>> {
        same_schema(&self.inner.bundle.schema.digest, &field.digest)?;
        Ok(RowMatches {
            inner: self.inner.equal(field.id, text)?,
        })
    }

    /// Every live observation, including observations with no present children.
    pub fn all(&self) -> RowMatches<'_, 's> {
        RowMatches {
            inner: self.inner.all(),
        }
    }

    /// Projects witnesses to sorted unique live parent DocIds in this segment.
    pub fn project(&self, matches: &RowMatches<'_, 's>) -> tantivy::Result<Vec<tantivy::DocId>> {
        Ok(self.inner.project(&matches.inner)?)
    }

    /// Live parents without any witness in `matches`, including live empty-group parents.
    pub fn not_exists(&self, matches: &RowMatches<'_, 's>) -> tantivy::Result<Vec<tantivy::DocId>> {
        Ok(self.inner.not_exists(&matches.inner)?)
    }
}

impl<'r, 's> RowMatches<'r, 's> {
    /// The sorted observation IDs. They remain meaningful only in this reader's row domain.
    pub fn as_slice(&self) -> &[u32] {
        self.inner.as_slice()
    }

    /// Intersects predicates on the same observation and rejects different reader instances.
    pub fn intersect(&self, other: &Self) -> tantivy::Result<Self> {
        Ok(Self {
            inner: self.inner.intersect(&other.inner)?,
        })
    }
}
