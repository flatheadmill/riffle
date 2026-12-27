//! The field order here is part of the persisted corpus identity.
use std::collections::BTreeMap;

use riffle::consumer::{Declaration, Field, GeoJson, Result};

pub struct Fields {
    pub dataset: Field<String>,
    pub representation: Field<String>,
    pub source_type: Field<String>,
    pub shape: Field<String>,
    pub decision: Field<String>,
    pub ordinal: Field<u64>,
    pub export_ordinal: Field<u64>,
    pub source_line: Field<u64>,
    pub tags: Field<BTreeMap<String, String>>,
    pub name: Field<String>,
    pub route_ref: Field<String>,
    pub population: Field<u64>,
    pub admin_level: Field<u64>,
    pub stored_geometry: Field<Vec<u8>>,
    pub geometry: Field<GeoJson>,
}

pub const GROUP: &str = "names";
pub const CHILDREN: [&str; 3] = ["key", "language", "value"];

pub fn v1() -> Result<(Declaration, Fields)> {
    declare(false)
}

pub fn v2() -> Result<(Declaration, Fields)> {
    declare(true)
}

// Both versions have the exact v1 field order. Only v2 appends a group.
fn declare(with_names: bool) -> Result<(Declaration, Fields)> {
    let mut b = Declaration::builder();
    let dataset = b.text("dataset")?;
    let representation = b.text("representation_id")?;
    let source_type = b.text("source_type")?;
    let shape = b.text("shape")?;
    let decision = b.text("decision")?;
    let ordinal = b.unsigned("source_ordinal")?;
    let export_ordinal = b.unsigned("export_ordinal")?;
    let source_line = b.unsigned("source_line")?;
    let tags = b.string_map("tags")?;
    let name = b.text("name")?;
    b.labels("source_id", "label", "name_text", "name_folded")?;
    let fields = Fields {
        dataset,
        representation,
        source_type,
        shape,
        decision,
        ordinal,
        export_ordinal,
        source_line,
        tags,
        name,
        route_ref: b.text("route_ref")?,
        population: b.unsigned("population")?,
        admin_level: b.unsigned("admin_level")?,
        stored_geometry: b.bytes("source_geometry")?,
        geometry: b.sphere("geometry")?,
    };
    if with_names {
        b.repeated_strings(GROUP, &CHILDREN)?;
    }
    Ok((b.build()?, fields))
}
