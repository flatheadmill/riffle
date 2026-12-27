//! Historical projection frozen at Riffle 6971590. Keep this copy independent
//! of the evolving application: the declaration and the projected values are
//! inputs to the experiment, while the engine under test remains live.
use std::collections::{BTreeMap, BTreeSet};

use riffle::fuzzy::{Fields as FuzzyFields, FOLDED_NAME_TOKENIZER, NAME_TOKENIZER};
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::value::RawValue;
use tantivy::schema::{
    Field, IndexRecordOption, OwnedValue, TextFieldIndexing, TextOptions, INDEXED, STORED, STRING,
};
use tantivy::TantivyDocument;

use super::Result;

#[derive(Clone, Copy)]
pub(super) struct Fields {
    dataset: Field,
    representation: Field,
    source_type: Field,
    shape: Field,
    decision: Field,
    ordinal: Field,
    export_ordinal: Field,
    source_line: Field,
    pub(super) tags: Field,
    name: Field,
    pub(super) names: FuzzyFields,
    route_ref: Field,
    population: Field,
    admin_level: Field,
    pub(super) stored_geometry: Field,
    pub(super) geometry: Field,
}

pub(super) fn add_fields(
    b: &mut tantivy::schema::SchemaBuilder,
    json_name: &str,
    json_options: impl Into<tantivy::schema::JsonObjectOptions>,
) -> Fields {
    let analyzed = |tokenizer: &str| {
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(tokenizer)
                .set_index_option(IndexRecordOption::WithFreqs),
        )
    };
    Fields {
        dataset: b.add_text_field("dataset", STRING | STORED),
        representation: b.add_text_field("representation_id", STRING | STORED),
        source_type: b.add_text_field("source_type", STRING | STORED),
        shape: b.add_text_field("shape", STRING | STORED),
        decision: b.add_text_field("decision", STRING | STORED),
        ordinal: b.add_u64_field("source_ordinal", INDEXED | STORED),
        export_ordinal: b.add_u64_field("export_ordinal", INDEXED | STORED),
        source_line: b.add_u64_field("source_line", INDEXED | STORED),
        tags: b.add_json_field(json_name, json_options),
        name: b.add_text_field("name", STRING | STORED),
        names: FuzzyFields {
            identity: b.add_text_field("source_id", STRING | STORED),
            stored: b.add_text_field("label", STRING | STORED),
            canonical: b.add_text_field("name_text", analyzed(NAME_TOKENIZER)),
            folded: b.add_text_field("name_folded", analyzed(FOLDED_NAME_TOKENIZER)),
        },
        route_ref: b.add_text_field("route_ref", STRING | STORED),
        population: b.add_u64_field("population", INDEXED | STORED),
        admin_level: b.add_u64_field("admin_level", INDEXED | STORED),
        stored_geometry: b.add_bytes_field("source_geometry", STORED),
        geometry: b.add_custom_field("geometry", "spatial", json!({"index":"sphere"})),
    }
}

pub(super) type Tags = BTreeMap<String, String>;

#[derive(Serialize)]
pub(super) struct Label<'a> {
    key: &'a str,
    language: Option<&'a str>,
    pub(super) value: &'a str,
}

// A syntactic hint, not a language registry. In particular, do not index
// name:etymology:wikidata, name:signed, etc. as names.
fn localized(suffix: &str) -> bool {
    let mut parts = suffix.split('-');
    let primary = parts.next().unwrap_or_default();
    (2..=3).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

pub(super) fn labels(tags: &Tags) -> impl Iterator<Item = Label<'_>> {
    tags.iter().filter_map(|(key, value)| {
        let language = key
            .strip_prefix("name:")
            .filter(|s| *s != "alt" && localized(s));
        let variant = matches!(
            key.as_str(),
            "name" | "official_name" | "short_name" | "loc_name" | "alt_name" | "name:alt"
        );
        (!value.trim().is_empty() && (variant || language.is_some())).then_some(Label {
            key,
            language,
            value,
        })
    })
}

#[derive(Deserialize)]
pub(super) struct Feature<'a> {
    r#type: String,
    id: String,
    pub(super) properties: Tags,
    pub(super) source: Source,
    #[serde(borrow)]
    pub(super) geometry: &'a RawValue,
}

#[derive(Deserialize)]
pub(super) struct Source {
    pub(super) entity: String,
    ordinal: u64,
    export_ordinal: u64,
    decision: String,
}

#[derive(Deserialize)]
struct Geometry<'a> {
    r#type: &'a str,
}

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cursor {
    entity: (u8, u64),
    ordinal: u64,
    pub(super) line: u64,
    labeled: u64,
    promotion_failures: BTreeMap<String, u64>,
}

impl Cursor {
    pub(super) fn document(
        &mut self,
        f: Feature<'_>,
        fields: Fields,
        dataset: &str,
    ) -> Result<TantivyDocument> {
        let source = f.source;
        let tags = f.properties;
        let geometry: Geometry = serde_json::from_str(f.geometry.get())?;
        let (prefix, digits) = source.entity.split_at_checked(1).ok_or("empty source ID")?;
        let id: u64 = digits.parse()?;
        let (rank, kind, shape, representation) = match (prefix, geometry.r#type) {
            ("n", "Point") => (0, "node", "point", format!("n{id}")),
            ("w", "LineString") => (1, "way", "line", format!("w{id}")),
            ("w", "MultiPolygon") => (1, "way", "polygon", format!("a{}", 2 * u128::from(id))),
            ("r", "MultiPolygon") => (
                2,
                "relation",
                "polygon",
                format!("a{}", 2 * u128::from(id) + 1),
            ),
            _ => return Err("invalid source/geometry combination".into()),
        };
        if f.r#type != "Feature"
            || id == 0
            || digits != id.to_string()
            || f.id != representation
            || tags.is_empty()
            || source.export_ordinal == 0
            || source.decision.is_empty()
        {
            return Err(format!("invalid feature for {}", source.entity).into());
        }
        // Sorted extract order proves uniqueness without a statewide HashSet.
        if (rank, id) <= self.entity || source.ordinal <= self.ordinal {
            return Err(format!("duplicate or out-of-order source {}", source.entity).into());
        }
        self.entity = (rank, id);
        self.ordinal = source.ordinal;
        self.line += 1;

        let mut doc = TantivyDocument::new();
        doc.add_text(fields.names.identity, format!("osm:{}", source.entity));
        doc.add_text(fields.dataset, dataset);
        doc.add_text(fields.representation, f.id);
        doc.add_text(fields.source_type, kind);
        doc.add_text(fields.shape, shape);
        doc.add_text(fields.decision, source.decision);
        doc.add_u64(fields.ordinal, self.ordinal);
        doc.add_u64(fields.export_ordinal, source.export_ordinal);
        doc.add_u64(fields.source_line, self.line);
        doc.add_bytes(fields.stored_geometry, f.geometry.get().as_bytes());
        doc.add_custom(fields.geometry, f.geometry.get().as_bytes());

        if let Some(name) = tags.get("name") {
            doc.add_text(fields.name, name);
        }
        let mut labeled = false;
        for label in labels(&tags) {
            doc.add_text(fields.names.stored, label.value);
            doc.add_text(fields.names.canonical, label.value);
            doc.add_text(fields.names.folded, label.value);
            labeled = true;
        }
        self.labeled += u64::from(labeled);
        if let Some(raw) = tags.get("ref") {
            for part in raw
                .split(';')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .collect::<BTreeSet<_>>()
            {
                doc.add_text(fields.route_ref, part);
            }
        }
        for (key, field) in [
            ("population", fields.population),
            ("admin_level", fields.admin_level),
        ] {
            if let Some(raw) = tags.get(key) {
                match raw.parse::<u64>() {
                    Ok(n) if raw.bytes().all(|b| b.is_ascii_digit()) => doc.add_u64(field, n),
                    _ => *self.promotion_failures.entry(key.to_string()).or_default() += 1,
                }
            }
        }
        // Do not let JSON conversion infer dates from RFC 3339 strings.
        doc.add_object(
            fields.tags,
            tags.into_iter()
                .map(|(k, v)| (k, OwnedValue::Str(v)))
                .collect(),
        );
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use tantivy::schema::Value as _;

    use super::*;

    #[test]
    fn historical_label_selection() {
        for (key, included, language) in [
            ("name", true, None),
            ("name:fr", true, Some("fr")),
            ("name:zh-Hant", true, Some("zh-Hant")),
            ("alt_name", true, None),
            ("name:alt", true, None),
            ("name:signed", false, None),
            ("name:etymology:wikidata", false, None),
        ] {
            let tags = Tags::from([(key.to_owned(), "Hill".to_owned())]);
            let label = labels(&tags).next();
            assert_eq!(label.is_some(), included, "{key}");
            assert_eq!(label.and_then(|l| l.language), language, "{key}");
        }
    }

    #[test]
    fn historical_projection_keeps_strings_and_promotes_only_digits() -> Result<()> {
        let (_, fields) = crate::profile()?;
        let mut cursor = Cursor::default();
        let feature = serde_json::from_str(
            r#"{
            "type":"Feature","id":"n1","geometry":{"type":"Point","coordinates":[0,0]},
            "source":{"entity":"n1","ordinal":1,"export_ordinal":1,"decision":"node"},
            "properties":{"name":"Hill","name:fr":"Colline","name:signed":"yes",
                "ref":"US 14; I 90;;US 14 ","population":"0042","admin_level":"+3",
                "date.key":"2020-04-30T00:00:00Z"}
        }"#,
        )?;
        let doc = cursor.document(feature, fields, "fixture")?;
        let texts = |field| {
            doc.get_all(field)
                .map(|v| v.as_str().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(fields.route_ref), ["I 90", "US 14"]);
        for field in [
            fields.names.stored,
            fields.names.canonical,
            fields.names.folded,
        ] {
            assert_eq!(texts(field), ["Hill", "Colline"]);
        }
        assert_eq!(doc.get_first(fields.population).unwrap().as_u64(), Some(42));
        assert!(doc.get_first(fields.admin_level).is_none());
        assert_eq!(cursor.promotion_failures["admin_level"], 1);
        let tags = doc.get_first(fields.tags).unwrap();
        let (_, date) = tags
            .as_object()
            .unwrap()
            .find(|(k, _)| *k == "date.key")
            .unwrap();
        assert_eq!(date.as_str(), Some("2020-04-30T00:00:00Z"));
        Ok(())
    }
}
