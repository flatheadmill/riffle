//! One row scope, followed by one projection to exact live parent membership.
//! No ranking, candidate cutoff, or reinterpretation of outer document predicates.

use std::fmt;
use std::sync::Arc;

use common::BitSet;
use raddle::{Group, GroupReader, RowMatches, StringField, U64Field};
use tantivy::query::{
    BitSetDocSet, ConstScorer, EnableScoring, Explanation, Query, Scorer, Weight,
};
use tantivy::schema::{FieldType, Schema};
use tantivy::{DocId, Score, SegmentReader, TantivyError};

/// A local predicate, never a parent field or a reference to another scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowPredicate {
    /// Exact UTF-8 equality on an indexed string.
    Equal { child: String, value: String },
    /// Inclusive endpoints. Keep inputs wide until resolution can reject overflow.
    U64Range {
        child: String,
        lower: i128,
        upper: i128,
    },
}

impl RowPredicate {
    pub fn equal(child: impl Into<String>, value: impl Into<String>) -> Self {
        Self::Equal {
            child: child.into(),
            value: value.into(),
        }
    }

    pub fn u64_range(
        child: impl Into<String>,
        lower: impl Into<i128>,
        upper: impl Into<i128>,
    ) -> Self {
        Self::U64Range {
            child: child.into(),
            lower: lower.into(),
            upper: upper.into(),
        }
    }
}

enum Leaf {
    Equal {
        child: String,
        field: StringField,
        value: String,
    },
    Range {
        child: String,
        field: U64Field,
        lower: u64,
        upper: u64,
    },
}

impl Leaf {
    fn matches<'r, 's>(&self, reader: &'r GroupReader<'s>) -> tantivy::Result<RowMatches<'r, 's>> {
        match self {
            Self::Equal { field, value, .. } => reader.equal(*field, value),
            Self::Range {
                field,
                lower,
                upper,
                ..
            } => reader.range(*field, *lower..=*upper),
        }
    }

    fn predicate(&self) -> RowPredicate {
        match self {
            Self::Equal { child, value, .. } => RowPredicate::equal(child, value),
            Self::Range {
                child,
                lower,
                upper,
                ..
            } => RowPredicate::u64_range(child, *lower, *upper),
        }
    }
}

/// Raddle v0 validates the definition and resolves typed handles, but Group
/// does not expose its field or the indexed flag. Check just those two facts
/// in the public custom-field metadata, even on an index with no segments.
fn resolve_leaves(
    schema: &Schema,
    name: &str,
    predicates: impl IntoIterator<Item = RowPredicate>,
) -> tantivy::Result<Vec<Leaf>> {
    let invalid =
        |why: &str| TantivyError::InvalidArgument(format!("exists group {name:?}: {why}"));
    let field = schema.get_field(name)?;
    let fields = match schema.get_field_entry(field).field_type() {
        FieldType::Custom(options) if options.type_name() == "raddle-experiment-v0" => {
            let parameters = options.params();
            parameters["fields"]
                .as_array()
                .ok_or_else(|| invalid("missing child definitions"))?
        }
        _ => return Err(invalid("not a Raddle group")),
    };
    let group = Group::from_schema(schema)?;
    let mut leaves = Vec::new();
    for predicate in predicates {
        leaves.push(match predicate {
            RowPredicate::Equal { child, value } => {
                let field = group
                    .string_field(&child)
                    .map_err(|_| invalid(&format!("unknown or non-string child {child:?}")))?;
                if !fields
                    .iter()
                    .any(|def| def["name"] == child && def["indexed"] == true)
                {
                    return Err(invalid(&format!("string child {child:?} is not indexed")));
                }
                Leaf::Equal {
                    child,
                    field,
                    value,
                }
            }
            RowPredicate::U64Range {
                child,
                lower,
                upper,
            } => {
                let field = group
                    .u64_field(&child)
                    .map_err(|_| invalid(&format!("unknown or non-u64 child {child:?}")))?;
                let bounds_error = || {
                    invalid(&format!(
                        "invalid inclusive u64 range for {child:?}: {lower}..={upper}"
                    ))
                };
                let lower = u64::try_from(lower).map_err(|_| bounds_error())?;
                let upper = u64::try_from(upper).map_err(|_| bounds_error())?;
                if lower > upper {
                    return Err(bounds_error());
                }
                Leaf::Range {
                    child,
                    field,
                    lower,
                    upper,
                }
            }
        });
    }
    if leaves.is_empty() {
        return Err(invalid("empty conjunction"));
    }
    Ok(leaves)
}

/// A schema-resolved positive conjunction over **one** repeated row.
///
/// The complete node is an exact parent predicate and implements Tantivy's
/// [Query]. Only its output can participate in a document conjunction or
/// exclusion. Calling it twice creates two independent witness scopes.
#[derive(Clone)]
pub struct ExistsPlan {
    schema: Schema,
    group: String,
    leaves: Arc<[Leaf]>,
}

impl ExistsPlan {
    /// Resolve every child and bound before visiting any segment.
    pub fn resolve(
        schema: &Schema,
        group: &str,
        predicates: impl IntoIterator<Item = RowPredicate>,
    ) -> tantivy::Result<Self> {
        let leaves = resolve_leaves(schema, group, predicates)?;
        Ok(Self {
            schema: schema.clone(),
            group: group.to_owned(),
            leaves: leaves.into(),
        })
    }

    pub fn group(&self) -> &str {
        &self.group
    }

    /// Logical predicates in input order, without physical handles or row IDs.
    pub fn predicates(&self) -> impl Iterator<Item = RowPredicate> + '_ {
        self.leaves.iter().map(Leaf::predicate)
    }

    fn parents(&self, segment: &SegmentReader) -> tantivy::Result<Vec<DocId>> {
        // The caller may hold an old deletion snapshot or supply an additional
        // alive restriction. Segment identity alone cannot key these witnesses.
        let reader = GroupReader::open(segment)?;
        let mut rows = self.leaves[0].matches(&reader)?;
        for leaf in &self.leaves[1..] {
            rows = rows.intersect(&leaf.matches(&reader)?)?;
        }
        reader.project(&rows)
    }
}

impl fmt::Debug for ExistsPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExistsPlan")
            .field("group", &self.group)
            .field("same_row", &self.predicates().collect::<Vec<_>>())
            .finish()
    }
}

impl Query for ExistsPlan {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        if scoring.schema() != &self.schema {
            return Err(TantivyError::InvalidArgument(
                "exists plan was resolved against a different schema".into(),
            ));
        }
        Ok(Box::new(ExistsWeight(self.clone())))
    }
}

struct ExistsWeight(ExistsPlan);

impl Weight for ExistsWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut docs = BitSet::with_max_value(segment.max_doc());
        for parent in self.0.parents(segment)? {
            docs.insert(parent);
        }
        Ok(Box::new(ConstScorer::new(BitSetDocSet::from(docs), boost)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        if self.0.parents(segment)?.binary_search(&doc).is_err() {
            return Err(TantivyError::InvalidArgument(format!(
                "document {doc} does not match"
            )));
        }
        Ok(Explanation::new_with_string(
            format!("{:?}: exact live parent", self.0),
            1.0,
        ))
    }
}
