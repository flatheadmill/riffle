//! OSM fixtures © OpenStreetMap contributors (ODbL), via Geofabrik; see docs/named-places.md.
use std::collections::BTreeMap;

use raddle::{Child, Group};
use riffle::fuzzy;
use riffle::query::QueryParser;
use serde::Deserialize;
use serde_json::{json, Value};
use tantivy::collector::DocSetCollector;
use tantivy::schema::{Schema, TextFieldIndexing, TextOptions, Value as _, STORED, STRING};
use tantivy::{Index, Result, Searcher, TantivyDocument};

pub const FAR: &str = "osm:w478351634";
pub const NEAR: &str = "osm:w570064954";
pub const CROSSING: &str = "osm:w219666055";
pub const CLOSEST: &str = "osm:w324923313";
pub const APPEND: &str = "osm:n30049581";
pub const PARKS: &[&str] = &[FAR, NEAR];
pub const RIVERS: &[&str] = &[CROSSING, CLOSEST];
pub const PARK: &str = "tags:$exists(key:leisure AND value:park)";
const RIVER: &str = r#"label:"James River""#;
pub const CROSS_QUERY: &str = r#"label:"James River" AND geometry:$intersects(-98.19865 44.36055, -98.19840 44.36055, -98.19840 44.36065, -98.19865 44.36065)"#;
pub const JOIN: &str = r#"tags:$exists(key:leisure AND value:park) AND label:$fuzzy("Riversdie Park") AND geometry:$within(200ft, $query(label:$fuzzy("Jmaes River")))"#;

#[derive(Deserialize)]
pub struct Feature {
    pub geometry: Value,
    properties: BTreeMap<String, String>,
    source: Source,
}

#[derive(Deserialize)]
struct Source {
    entity: String,
}

pub type Records = BTreeMap<String, Feature>;

pub fn records() -> Records {
    let mut records = Records::new();
    for line in include_str!("../fixtures/riverside.jsonl").lines() {
        let item: Feature = serde_json::from_str(line).unwrap();
        let id = format!("osm:{}", item.source.entity);
        assert!(records.insert(id, item).is_none());
    }
    records
}

pub fn schema() -> Result<Schema> {
    let mut builder = Schema::builder();
    builder.add_text_field("source_id", STRING | STORED);
    builder.add_text_field("label", STRING | STORED);
    for (field, tokenizer) in [
        ("name_text", fuzzy::NAME_TOKENIZER),
        ("name_folded", fuzzy::FOLDED_NAME_TOKENIZER),
    ] {
        builder.add_text_field(
            field,
            TextOptions::default()
                .set_indexing_options(TextFieldIndexing::default().set_tokenizer(tokenizer)),
        );
    }
    builder.add_custom_field("geometry", "spatial", json!({"index":"sphere"}));
    builder.add_bytes_field("raw", STORED);
    Group::add_to_schema(
        &mut builder,
        "tags",
        [
            Child::string(1, "key", true),
            Child::string(2, "value", true),
        ],
    )?;
    Ok(builder.build())
}

pub fn document(index: &Index, item: &Feature) -> Result<TantivyDocument> {
    let schema = index.schema();
    let mut doc = TantivyDocument::new();
    doc.add_text(
        schema.get_field("source_id")?,
        format!("osm:{}", item.source.entity),
    );
    for field in ["label", "name_text", "name_folded"] {
        doc.add_text(schema.get_field(field)?, &item.properties["name"]);
    }
    let bytes = serde_json::to_vec(&item.geometry)?;
    doc.add_custom(schema.get_field("geometry")?, &bytes);
    doc.add_bytes(schema.get_field("raw")?, &bytes);
    let group = Group::from_schema(&schema)?;
    let key = group.string_field("key")?;
    let value = group.string_field("value")?;
    let mut rows = vec![];
    // The river layer deliberately has zero rows, not a missing bundle.
    if item.geometry["type"] != "LineString" {
        for (k, v) in &item.properties {
            let mut row = group.row();
            row.set_str(key, k)?;
            row.set_str(value, v)?;
            rows.push(row);
        }
    }
    group.attach(&mut doc, rows)?;
    Ok(doc)
}

pub fn hits(searcher: &Searcher, query: &str, cap: usize) -> Result<BTreeMap<String, Value>> {
    let schema = searcher.schema();
    let mut parser = QueryParser::for_index(searcher.index(), vec![]);
    let identity = schema.get_field("source_id")?;
    parser
        .register_fuzzy(
            fuzzy::Fields {
                canonical: schema.get_field("name_text")?,
                folded: schema.get_field("name_folded")?,
                stored: schema.get_field("label")?,
                identity,
            },
            cap,
        )
        .unwrap();
    let raw = schema.get_field("raw")?;
    let query = parser.parse_query(query).unwrap();
    let mut found = BTreeMap::new();
    for address in searcher.search(&*query, &DocSetCollector)? {
        let doc: TantivyDocument = searcher.doc(address)?;
        let id = doc.get_first(identity).unwrap().as_str().unwrap();
        let geometry = serde_json::from_slice(doc.get_first(raw).unwrap().as_bytes().unwrap())?;
        assert!(
            found.insert(id.to_owned(), geometry).is_none(),
            "duplicate {id}"
        );
    }
    Ok(found)
}

pub fn answers(searcher: &Searcher, updated: bool) -> Result<()> {
    let source = records();
    let check = |text: &str, ids: &[&str]| -> Result<()> {
        let expected = ids
            .iter()
            .map(|&id| (id.to_owned(), source[id].geometry.clone()))
            .collect();
        assert_eq!(hits(searcher, text, 2)?, expected, "{text}");
        Ok(())
    };
    let (parks, rivers): (&[&str], &[&str]) = if updated {
        check("*", &[NEAR, CROSSING, APPEND])?;
        check(&format!("* AND -{PARK}"), &[CROSSING, APPEND])?;
        (&[NEAR], &[CROSSING])
    } else {
        check("*", &[NEAR, FAR, CROSSING, CLOSEST])?;
        check(&format!("* AND -{PARK}"), RIVERS)?;
        let err = hits(searcher, JOIN, 1).unwrap_err().to_string();
        assert!(
            err.contains("2 candidates") && err.contains("$query"),
            "{err}"
        );
        (PARKS, RIVERS)
    };
    check(PARK, parks)?;
    check(RIVER, rivers)?;
    check(r#"tags:$exists(key:leisure AND value:bing)"#, &[])?;
    check(
        r#"tags:$exists(key:leisure) AND tags:$exists(value:bing)"#,
        &[NEAR],
    )?;
    check(JOIN, &[NEAR])?;
    // First edge of w219666055 crosses the strip, both vertices outside.
    check(CROSS_QUERY, &[CROSSING])?;
    // Independent fixture distances, projecting the raw lon/lat at 44.36°:
    // NEAR to CROSSING ~120.5 ft; NEAR to CLOSEST ~84.8 ft; FAR > 300,000 ft.
    for ft in [80, 90, 200] {
        let ways: &[&str] = match ft {
            200 => rivers,
            90 if !updated => &[CLOSEST],
            _ => &[],
        };
        check(
            &format!("{PARK} AND geometry:$within({ft}ft, $query({RIVER}))"),
            if ways.is_empty() { &[] } else { &[NEAR] },
        )?;
        check(
            &format!("{RIVER} AND geometry:$within({ft}ft, $query({PARK}))"),
            ways,
        )?;
    }
    Ok(())
}
