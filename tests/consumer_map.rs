//! The flat JSON key contract through the public consumer surface.
use std::collections::BTreeMap;

use riffle::consumer::{inspect, Declaration, ErrorKind, Field, Limits};
use tempfile::TempDir;

const MEMORY: usize = 15_000_000;
const LIMITS: Limits = Limits {
    limit: 2,
    max_candidates: 2,
    max_results: 2,
};

fn declare() -> (Declaration, Field<BTreeMap<String, String>>) {
    let mut b = Declaration::builder();
    b.labels("id", "alias", "terms", "folded").unwrap();
    let tags = b.string_map("tags").unwrap();
    b.sphere("geometry").unwrap();
    (b.build().unwrap(), tags)
}

#[test]
fn reserved_keys_reject_the_whole_map_before_attachment() {
    let (schema, tags) = declare();
    let (_, foreign) = declare();
    let mut record = schema.record("a").unwrap();
    for (bad, code) in [("x\0y", "U+0000"), ("x\u{1}y", "U+0001")] {
        let invalid = BTreeMap::from([
            ("first".into(), "partial".into()),
            (bad.into(), "bad".into()),
        ]);
        assert_eq!(
            record
                .string_map(&foreign, invalid.clone())
                .unwrap_err()
                .kind(),
            ErrorKind::ForeignField
        );
        let error = record.string_map(&tags, invalid).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidArgument);
        assert!(error
            .to_string()
            .contains(&format!("string map key contains reserved {code}")));
    }

    let valid = BTreeMap::from([
        ("".into(), "root".into()),
        ("x.y".into(), "dot".into()),
        ("x\u{2}y".into(), "other".into()),
        ("note".into(), "a\0b\u{1}c".into()),
    ]);
    record.string_map(&tags, valid.clone()).unwrap();
    let mut other = schema.record("b").unwrap();
    other
        .string_map(&tags, BTreeMap::from([("different".into(), "root".into())]))
        .unwrap();
    let dir = TempDir::new().unwrap();
    let mut w = schema.create_writer(dir.path(), MEMORY).unwrap();
    w.add(record).unwrap();
    w.add(other).unwrap();
    w.prepare("test").unwrap().publish().unwrap();
    w.finish().unwrap();

    let view = inspect(dir.path()).unwrap().snapshot(&schema).unwrap();
    for query in [
        "tags:root",
        "tags.:root",
        r"tags.x\.y:dot",
        "tags.x\u{2}y:other",
        "tags.note:\"a\0b\u{1}c\"",
    ] {
        let mut hits = view.search(query, None, LIMITS).unwrap();
        assert_eq!(hits.len(), 1, "{query:?}");
        let hit = hits.next().unwrap().unwrap();
        assert_eq!(hit.identity, "a");
        assert_eq!(hit.string_map(&tags).unwrap().as_ref(), Some(&valid));
    }
    for query in [
        "tags:dot",
        "tags.x.y:dot",
        "tags.first:partial",
        "tags.x.y:bad",
    ] {
        assert_eq!(view.count(query, 2).unwrap(), 0, "{query:?}");
    }
}

#[test]
fn literal_backslashes_survive_both_field_and_json_path_escaping() {
    let (schema, tags) = declare();
    let dir = TempDir::new().unwrap();
    let mut writer = schema.create_writer(dir.path(), MEMORY).unwrap();
    // The same value under different keys makes a misaddressed hit visible.
    for (id, key) in [
        ("plain", "ab"),
        ("slash", r"a\b"),
        ("trailing", r"a\"),
        ("dot", "a.b"),
        ("slash-dot", r"a\.b"),
    ] {
        let mut record = schema.record(id).unwrap();
        record
            .string_map(&tags, BTreeMap::from([(key.into(), "Case".into())]))
            .unwrap();
        writer.add(record).unwrap();
    }
    writer.prepare("test").unwrap().publish().unwrap();
    let view = writer.snapshot().unwrap();
    for (query, expected) in [
        (r"tags.ab:Case", "plain"),
        (r"tags.a\b:Case", "plain"),
        (r"tags.a\\b:Case", "plain"),
        (r"tags.a\\\\b:Case", "slash"),
        (r"tags.a\\\\:Case", "trailing"),
        (r"tags.a\.b:Case", "dot"),
        (r"tags.a\\\\\.b:Case", "slash-dot"),
    ] {
        let mut hits = view.search(query, None, LIMITS).unwrap();
        assert_eq!(hits.len(), 1, "{query}");
        assert_eq!(hits.next().unwrap().unwrap().identity, expected, "{query}");
    }
    writer.finish().unwrap();
}

#[test]
fn reserved_query_paths_fail_during_planning_even_without_documents() {
    let (schema, _) = declare();
    let dir = TempDir::new().unwrap();
    let writer = schema.create_writer(dir.path(), MEMORY).unwrap();
    let view = writer.snapshot().unwrap();
    for (bad, code) in [("x\0y", "U+0000"), ("x\u{1}y", "U+0001")] {
        for query in [
            format!("tags.{bad}:word"),
            format!("tags.{bad}:[a TO z]"),
            format!("tags.{bad}: IN [a b]"),
            format!("tags.{bad}:*"),
            format!("tags.{bad}:/word/"),
            format!("geometry:$within(200ft, $query(tags.{bad}:word))"),
        ] {
            for error in [
                view.count(&query, 2).unwrap_err(),
                view.search(&query, None, LIMITS).err().unwrap(),
            ] {
                assert_eq!(error.kind(), ErrorKind::Parse);
                assert!(
                    error
                        .to_string()
                        .contains(&format!("JSON path contains reserved {code}")),
                    "{query:?}: {error}"
                );
            }
        }
    }
    writer.finish().unwrap();
}
