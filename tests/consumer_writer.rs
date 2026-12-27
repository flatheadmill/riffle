//! Publication and declaration checks using only the public consumer API.
use std::collections::BTreeMap;

use riffle::consumer::{inspect, Declaration, ErrorKind, Field, Limits, Writer};
use tempfile::TempDir;

const MEMORY: usize = 15_000_000;

fn declare() -> (Declaration, Field<u64>) {
    let mut builder = Declaration::builder();
    builder.labels("key", "alias", "terms", "folded").unwrap();
    let number = builder.unsigned("number").unwrap();
    (builder.build().unwrap(), number)
}

#[test]
fn exact_terms_are_searchable_and_deletable_through_the_utf8_byte_limit() {
    const LIMIT: usize = 65_530;
    let mut builder = Declaration::builder();
    builder.labels("key", "alias", "terms", "folded").unwrap();
    let code = builder.text("code").unwrap();
    let number = builder.unsigned("number").unwrap();
    let schema = builder.build().unwrap();
    let foreign = Declaration::builder().text("code").unwrap();

    for value in ["x".repeat(LIMIT), "é".repeat(LIMIT / 2)] {
        let root = TempDir::new().unwrap();
        let mut writer = schema.create_writer(root.path(), MEMORY).unwrap();
        let over = format!("{value}x");
        let mut record = schema.record(&value).unwrap();
        assert_eq!(
            record.text(&foreign, &over).unwrap_err().kind(),
            ErrorKind::ForeignField
        );
        for error in [
            schema.record(&over).err().expect("oversized identity"),
            record.text(&code, &over).unwrap_err(),
            record.label(&over).unwrap_err(),
            writer.delete(&over).unwrap_err(),
        ] {
            assert_eq!(error.kind(), ErrorKind::InvalidArgument);
            assert!(error.to_string().contains("65531 UTF-8 bytes"));
            assert!(error.to_string().contains("65530"));
        }
        record.text(&code, "").unwrap();
        record.text(&code, &value).unwrap();
        record.label(&value).unwrap();
        record.unsigned(&number, 7).unwrap();
        writer.add(record).unwrap();
        writer.prepare("first").unwrap().publish().unwrap();

        let snapshot = writer.snapshot().unwrap();
        assert_eq!(snapshot.count(&format!("key:{value}"), 1).unwrap(), 1);
        assert_eq!(snapshot.count(&format!("code:{value}"), 1).unwrap(), 1);
        assert_eq!(snapshot.count(&format!("alias:{value}"), 1).unwrap(), 1);
        let mut hits = snapshot.exact_unsigned(&number, 7).unwrap();
        let hit = hits.next().unwrap().unwrap();
        assert_eq!(hit.identity, value);
        assert_eq!(hit.texts(&code).unwrap(), ["", value.as_str()]);

        writer.delete(&value).unwrap();
        writer.prepare("second").unwrap().publish().unwrap();
        writer.finish().unwrap();
        let reopened = inspect(root.path()).unwrap();
        assert_eq!(reopened.payload(), Some("second"));
        assert_eq!(reopened.snapshot(&schema).unwrap().num_docs(), 0);
    }
}

#[test]
fn exact_map_values_have_a_separate_byte_limit_independent_of_key_length() {
    const LIMIT: usize = 65_526;
    let mut builder = Declaration::builder();
    builder.labels("key", "alias", "terms", "folded").unwrap();
    let tags = builder.string_map("tags").unwrap();
    let number = builder.unsigned("number").unwrap();
    let schema = builder.build().unwrap();
    let long_key = "k".repeat(127);

    for value in ["x".repeat(LIMIT), "é".repeat(LIMIT / 2)] {
        let root = TempDir::new().unwrap();
        let mut writer = schema.create_writer(root.path(), MEMORY).unwrap();
        let mut record = schema.record("a").unwrap();
        let invalid = BTreeMap::from([
            ("first".into(), "partial".into()),
            ("last".into(), format!("{value}x")),
        ]);
        let error = record.string_map(&tags, invalid).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidArgument);
        assert!(error.to_string().contains("65527 UTF-8 bytes"));
        assert!(error.to_string().contains("65526"));

        let valid = BTreeMap::from([
            ("k".into(), value.clone()),
            (long_key.clone(), value.clone()),
        ]);
        record.string_map(&tags, valid.clone()).unwrap();
        record.unsigned(&number, 1).unwrap();
        writer.add(record).unwrap();
        writer.prepare("valid").unwrap().publish().unwrap();
        writer.finish().unwrap();

        let view = inspect(root.path()).unwrap().snapshot(&schema).unwrap();
        for key in ["k", &long_key] {
            assert_eq!(view.count(&format!("tags.{key}:{value}"), 1).unwrap(), 1);
        }
        assert_eq!(view.count("tags.first:partial", 1).unwrap(), 0);
        // A truncated posting would make this prefix a false positive.
        assert_eq!(view.count(&format!("tags.last:{value}"), 1).unwrap(), 0);
        let hit = view
            .exact_unsigned(&number, 1)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(hit.string_map(&tags).unwrap(), Some(valid));
    }
}

#[test]
fn records_and_publication_are_bound_to_the_declared_generation() {
    let root = TempDir::new().unwrap();
    let (schema, number) = declare();
    let (foreign, other) = declare();
    let mut writer = schema.create_writer(root.path(), MEMORY).unwrap();
    assert!(schema.open_writer(root.path(), MEMORY).is_err());
    assert!(writer.generation().unwrap().payload.is_none());
    assert!(schema.record("").is_err());
    assert!(writer.delete("").is_err());
    assert!(writer.prepare("").is_err());
    assert_eq!(
        writer.add(foreign.record("a").unwrap()).unwrap_err().kind(),
        ErrorKind::ForeignField
    );

    let mut record = schema.record("a").unwrap();
    assert_eq!(
        record.unsigned(&other, 1).unwrap_err().kind(),
        ErrorKind::ForeignField
    );
    record.unsigned(&number, 7).unwrap();
    record.label("North Market").unwrap();
    record.label("Île Verte").unwrap();
    writer.add(record).unwrap();
    let prepared = writer.prepare("first").unwrap();
    assert!(inspect(root.path()).unwrap().payload().is_none());
    prepared.publish().unwrap();
    let first = writer.generation().unwrap();
    assert_eq!(first.payload.as_deref(), Some("first"));
    let old = writer.snapshot().unwrap();
    assert_eq!(old.exact_unsigned(&number, 7).unwrap().len(), 1);
    assert!(old.exact_unsigned(&other, 7).is_err());
    let limits = Limits {
        limit: 1,
        max_candidates: 1,
        max_results: 1,
    };
    let mut hits = old
        .search(r#"alias:$fuzzy("Ile Verte")"#, None, limits)
        .unwrap();
    let hit = hits.next().unwrap().unwrap();
    assert_eq!(hit.identity, "a");
    assert!(hit.matched.unwrap().folded);

    writer.delete("a").unwrap();
    writer.prepare("second").unwrap().publish().unwrap();
    assert!(writer.generation().unwrap().opstamp > first.opstamp);
    assert_eq!(writer.snapshot().unwrap().num_docs(), 0);
    writer.collect_garbage().unwrap();
    writer.finish().unwrap();
    assert_eq!(old.count(r#"alias:$fuzzy("North Market")"#, 1).unwrap(), 1);
    let reopened = inspect(root.path()).unwrap();
    assert_eq!(reopened.payload(), Some("second"));
    assert_eq!(reopened.snapshot(&schema).unwrap().num_docs(), 0);
}

#[test]
fn abandoned_preparation_cannot_be_published_by_a_later_batch_or_finish() {
    let root = TempDir::new().unwrap();
    let (schema, _) = declare();
    let mut writer = schema.create_writer(root.path(), MEMORY).unwrap();
    writer.prepare("empty").unwrap().publish().unwrap();
    writer.add(schema.record("discard").unwrap()).unwrap();
    {
        let _abandoned = writer.prepare("discard").unwrap();
    }
    assert_eq!(
        writer.prepare("later").err().unwrap().to_string(),
        "unpublished preparation; reopen the writer"
    );
    assert!(writer.add(schema.record("other").unwrap()).is_err());
    assert!(writer.delete("discard").is_err());
    assert!(writer.collect_garbage().is_err());
    assert!(writer.generation().is_err());
    assert!(writer.snapshot().is_err());
    assert!(writer.damaged_files().is_err());
    writer.finish().unwrap();

    let writer = schema.open_writer(root.path(), MEMORY).unwrap();
    assert_eq!(
        writer.generation().unwrap().payload.as_deref(),
        Some("empty")
    );
    assert_eq!(writer.snapshot().unwrap().num_docs(), 0);
    writer.finish().unwrap();
}

#[test]
fn malformed_geojson_cannot_publish_a_generation() {
    let root = TempDir::new().unwrap();
    let mut builder = Declaration::builder();
    builder.labels("id", "name", "terms", "folded").unwrap();
    let geometry = builder.sphere("geometry").unwrap();
    let schema = builder.build().unwrap();
    // The spatial owner parses opaque bytes on the indexing thread.
    // Joining that thread must fail before a publishable token exists.
    let reject = |mut writer: Writer<'_>| {
        let mut bad = schema.record("discard").unwrap();
        bad.geojson(&geometry, b"not GeoJSON").unwrap();
        writer.add(bad).unwrap();
        let error = writer.prepare("bad").err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidArgument);
        assert!(error.to_string().contains("invalid GeoJSON geometry"));
        assert!(writer.prepare("later").is_err());
        writer.finish().unwrap();
    };
    reject(schema.create_writer(root.path(), MEMORY).unwrap());
    let mut writer = schema.open_writer(root.path(), MEMORY).unwrap();
    assert!(writer.generation().unwrap().payload.is_none());
    assert_eq!(writer.snapshot().unwrap().num_docs(), 0);

    // A failed batch must not publish even a deletion queued before it.
    let mut good = schema.record("keep").unwrap();
    good.geojson(&geometry, br#"{"type":"Point","coordinates":[0,0]}"#)
        .unwrap();
    writer.add(good).unwrap();
    writer.prepare("valid").unwrap().publish().unwrap();
    let before = writer.generation().unwrap();
    writer.delete("keep").unwrap();
    reject(writer);

    let (wrong, _) = declare();
    assert_eq!(
        wrong.open_writer(root.path(), MEMORY).err().unwrap().kind(),
        ErrorKind::IncompatibleSchema
    );
    let reopened = schema.open_writer(root.path(), MEMORY).unwrap();
    let after = reopened.generation().unwrap();
    assert_eq!(after.opstamp, before.opstamp);
    assert_eq!(after.payload.as_deref(), Some("valid"));
    let snapshot = reopened.snapshot().unwrap();
    snapshot.verify_spatial(&geometry).unwrap();
    assert_eq!(snapshot.num_docs(), 1);
    assert_eq!(snapshot.count("id:keep", 1).unwrap(), 1);
    reopened.finish().unwrap();
}
