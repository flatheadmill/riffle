//! Repeated rows through the consumer API alone.
use riffle::consumer::{
    inspect, Declaration, ErrorKind, Field, GeoJson, Group, Limits, Maintenance, Row, Snapshot,
};
use tempfile::TempDir;

const MEMORY: usize = 15_000_000;
const POINT: &[u8] = br#"{"type":"Point","coordinates":[-102.5,43]}"#;

fn declare() -> (Declaration, Field<GeoJson>) {
    let mut b = Declaration::builder();
    b.labels("key", "label", "terms", "folded").unwrap();
    b.repeated_strings("names", &["language", "value"]).unwrap();
    let geometry = b.sphere("geometry").unwrap();
    (b.build().unwrap(), geometry)
}

fn name(g: &Group, lang: Option<&str>, value: &str) -> Row {
    let mut row = g.row();
    if let Some(lang) = lang {
        row.text(&g.child("language").unwrap(), lang).unwrap();
    }
    row.text(&g.child("value").unwrap(), value).unwrap();
    row
}

fn ids(snapshot: &Snapshot, query: &str) -> Vec<String> {
    let limits = Limits {
        limit: 10,
        max_candidates: 10,
        max_results: 10,
    };
    let hits = snapshot.search(query, None, limits).unwrap();
    assert_eq!(snapshot.count(query, 10).unwrap(), hits.len());
    hits.map(|h| h.unwrap().identity).collect()
}

#[test]
fn invalid_declarations_and_failed_attachments_are_atomic() {
    let mut b = Declaration::builder();
    b.labels("key", "label", "terms", "folded").unwrap();
    assert!(b.repeated_strings("key", &["x"]).is_err());
    assert!(b.repeated_strings("-invalid", &["x"]).is_err());
    for bad in [&[][..], &[""], &["-invalid"], &["x", "x"]] {
        assert!(b.repeated_strings("names", bad).is_err());
    }
    b.repeated_strings("names", &["language", "value"]).unwrap();
    assert!(b.repeated_strings("more", &["other"]).is_err());
    assert!(b.text("names").is_err());
    b.sphere("geometry").unwrap();
    let d = b.build().unwrap();
    let (foreign, _) = declare();
    assert_eq!(d.identity().unwrap(), foreign.identity().unwrap());
    let g = d.group().unwrap();
    let other = foreign.group().unwrap();
    assert!(g.child("key").is_err());
    let mut row = g.row();
    assert_eq!(
        row.text(&other.child("language").unwrap(), "en")
            .unwrap_err()
            .kind(),
        ErrorKind::ForeignField
    );
    let child = g.child("language").unwrap();
    row.text(&child, "").unwrap();
    assert_eq!(
        row.text(&child.clone(), "en").unwrap_err().kind(),
        ErrorKind::InvalidArgument
    );
    let mut record = d.record("a").unwrap();
    assert_eq!(
        record.rows(vec![g.row(), other.row()]).unwrap_err().kind(),
        ErrorKind::ForeignField
    );
    // Escaped control characters overflow the encoded bound only. Dense
    // empty observations exceed the decoded bound with a small transport.
    let encoded = vec![name(g, None, &"\0".repeat(50_000))];
    let decoded = (0..4000).map(|_| g.row()).collect();
    for (bad, reason) in [(encoded, "encoded"), (decoded, "decoded")] {
        let error = record.rows(bad).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidArgument);
        assert!(error.to_string().contains(reason));
    }
    record.rows(vec![row]).unwrap();
    assert!(record.rows(vec![]).is_err());
    let mut empty = d.record("b").unwrap();
    empty.rows(vec![]).unwrap();
    assert!(empty.rows(vec![g.row()]).is_err());

    let dir = TempDir::new().unwrap();
    let mut w = d.create_writer(dir.path(), MEMORY).unwrap();
    w.add(record).unwrap();
    w.add(empty).unwrap();
    w.prepare("valid").unwrap().publish().unwrap();
    let view = w.snapshot().unwrap();
    assert_eq!(ids(&view, r#"names:$exists(language:"")"#), ["a"]);
    assert!(ids(&view, "names:$exists(language:en)").is_empty());
    w.finish().unwrap();
}

#[test]
fn missing_empty_and_correlated_values_survive_delete_merge_and_collection() {
    let (d, geometry) = declare();
    let g = d.group().unwrap();
    let dir = TempDir::new().unwrap();
    let path = dir.path();
    let mut w = d.create_writer(path, MEMORY).unwrap();
    let split = vec![name(g, Some("fr"), "Île"), name(g, Some("en"), "Island")];
    for (id, rows) in [
        ("a", Some(split)),
        ("b", Some(vec![name(g, None, "Île")])),
        ("c", Some(vec![name(g, Some(""), "Île")])),
        ("d", Some(vec![])),
        ("e", None),
        ("f", Some(vec![name(g, Some("fr"), "Île")])),
    ] {
        let mut r = d.record(id).unwrap();
        if let Some(rows) = rows {
            r.rows(rows).unwrap();
        }
        r.label("Island Park").unwrap();
        r.geojson(&geometry, POINT).unwrap();
        w.add(r).unwrap();
        if matches!(id, "b" | "d" | "f") {
            w.prepare(id).unwrap().publish().unwrap();
        }
    }
    w.finish().unwrap();
    let old = inspect(path).unwrap().snapshot(&d).unwrap();
    let mut w = d.open_writer(path, MEMORY).unwrap();
    w.delete("f").unwrap();
    w.prepare("deleted").unwrap().publish().unwrap();
    let combined = r#"label:$fuzzy("Isalnd Park") AND names:$exists(language:fr AND value:"Île") AND geometry:$intersects(-103 42, -102 42, -102 44, -103 44)"#;
    let check = |s: &Snapshot| {
        s.verify_spatial(&geometry).unwrap();
        assert_eq!(ids(s, combined), ["a"]);
        assert!(ids(s, r#"names:$exists(language:en AND value:"Île")"#).is_empty());
        assert_eq!(
            ids(
                s,
                r#"names:$exists(language:en) AND names:$exists(value:"Île")"#
            ),
            ["a"]
        );
        assert_eq!(ids(s, r#"names:$exists(language:"")"#), ["c"]);
        assert_eq!(
            ids(s, r#"* AND -names:$exists(language:"")"#),
            ["a", "b", "d", "e"]
        );
        assert!(ids(s, "names:$exists(value:ile)").is_empty());
    };
    check(&w.snapshot().unwrap());
    w.finish().unwrap();
    let mut m = Maintenance::open(path, 1).unwrap();
    let segments = m.generation().unwrap().segments;
    assert_eq!(segments.len(), 3);
    assert!(m
        .submit(&[&segments])
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .is_some());
    m.collect_garbage().unwrap();
    assert!(m.damaged_files().unwrap().is_empty());
    m.finish().unwrap();
    for ext in d.identity().unwrap().extensions {
        for segment in &segments {
            assert!(!path.join(format!("{}.{ext}", segment.id)).exists());
        }
    }
    let current = inspect(path).unwrap();
    assert_eq!(current.payload(), Some("deleted"));
    assert_eq!(current.segment_count(), 1);
    check(&current.snapshot(&d).unwrap());
    // Neither plugin was queried through the original snapshot until now.
    assert_eq!(ids(&old, combined), ["a", "f"]);
}

#[test]
fn abandoned_preparation_and_partial_merge_drain_block_reuse() {
    let (d, _) = declare();
    let dir = TempDir::new().unwrap();
    let path = dir.path();
    let mut w = d.create_writer(path, MEMORY).unwrap();
    for id in ["a", "b", "c", "d", "discard"] {
        let mut r = d.record(id).unwrap();
        r.rows(vec![name(d.group().unwrap(), Some("en"), id)])
            .unwrap();
        w.add(r).unwrap();
        let prepared = w.prepare(id).unwrap();
        if id != "discard" {
            prepared.publish().unwrap();
        }
    }
    assert!(w.snapshot().is_err());
    assert!(w.prepare("later").is_err());
    w.finish().unwrap();
    let mut m = Maintenance::open(path, 1).unwrap();
    let s = m.generation().unwrap().segments;
    assert_eq!(s.len(), 4);
    let mut pending = m.submit(&[&s[..2], &s[2..]]).unwrap();
    assert!(pending.next().unwrap().unwrap().is_some());
    drop(pending);
    assert!(m.prepare("later").is_err());
    assert!(m.collect_garbage().is_err());
    m.finish().unwrap();
    let reopened = inspect(path).unwrap();
    assert_eq!(reopened.payload(), Some("d"));
    let s = reopened.snapshot(&d).unwrap();
    assert_eq!(ids(&s, "names:$exists(language:en)"), ["a", "b", "c", "d"]);
}
