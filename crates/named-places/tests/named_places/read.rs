//! Exercise the public read surface against the application's actual writer.
use std::error::Error as _;

use riffle::consumer::{inspect, ErrorKind, Limits};

use super::*;

const ONE: Limits = Limits {
    max_candidates: 2,
    max_results: 2,
    limit: 1,
};
const FUZZY: &str = r#"label:$fuzzy("Market")"#;

fn files(dir: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

#[test]
fn declared_reads_bind_fields_and_separate_the_three_limits() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    let tags = json!({"name":"Market", "ref":"US 14; I 90; US 14", "population":"0012",
        "x.y":"2020-04-30T00:00:00Z"});
    let points = [point(2, tags.clone()), point(10, json!({"name":"Marlet"}))];
    stage(root.path(), &points.join("\n"));
    records(build(&dir, &["--batch-size", "1"]));
    let before = files(&dir);
    let (schema, fields) = declaration::v2().unwrap();
    let index = inspect(&dir).unwrap();
    let meta = read(&dir.join("meta.json"));
    assert_eq!(index.payload(), meta["payload"].as_str());
    let snapshot = index.snapshot(&schema).unwrap();
    snapshot.verify_spatial(&fields.geometry).unwrap();

    // String order differs from the writer's numeric source order. The
    // exact label outranks the typo despite its lexically later identity.
    let mut ordinary = snapshot.search("*", None, ONE).unwrap();
    assert_eq!((ordinary.candidates(), ordinary.len()), (2, 1));
    let first = ordinary.next().unwrap().unwrap();
    assert_eq!(first.identity, "osm:n10");
    assert!(first.matched.is_none());
    assert_eq!(snapshot.count(FUZZY, 2).unwrap(), 2);
    let ranked = Limits {
        max_results: 1,
        ..ONE
    };
    for (query, legacy) in [(FUZZY, None), ("*", Some("Market"))] {
        let mut hits = snapshot.search(query, legacy, ranked).unwrap();
        assert_eq!((hits.candidates(), hits.len()), (2, 1));
        let hit = hits.next().unwrap().unwrap();
        assert_eq!(hit.identity, "osm:n2");
        let witness = hit.matched.as_ref().unwrap();
        assert_eq!(witness.label, "Market");
        assert_eq!(
            (witness.edits, witness.folded, witness.extra_tokens),
            (0, false, 0)
        );
        assert_eq!(hit.text(&fields.name).unwrap(), Some("Market"));
        assert_eq!(
            hit.text(&fields.dataset).unwrap(),
            checkpoint(&meta)["identity"]["dataset"].as_str()
        );
        assert_eq!(hit.text(&fields.representation).unwrap(), Some("n2"));
        assert_eq!(hit.text(&fields.source_type).unwrap(), Some("node"));
        assert_eq!(hit.text(&fields.shape).unwrap(), Some("point"));
        assert_eq!(hit.text(&fields.decision).unwrap(), Some("node"));
        assert_eq!(hit.unsigned(&fields.ordinal).unwrap(), Some(2));
        assert_eq!(hit.unsigned(&fields.export_ordinal).unwrap(), Some(2));
        assert_eq!(hit.unsigned(&fields.source_line).unwrap(), Some(1));
        assert_eq!(hit.unsigned(&fields.population).unwrap(), Some(12));
        assert_eq!(hit.unsigned(&fields.admin_level).unwrap(), None);
        assert_eq!(hit.texts(&fields.route_ref).unwrap(), ["I 90", "US 14"]);
        assert_eq!(json!(hit.string_map(&fields.tags).unwrap()), tags);
        let bytes = hit.bytes(&fields.stored_geometry).unwrap().unwrap();
        assert_eq!(bytes, br#"{"coordinates":[0,0],"type":"Point"}"#);
    }
    let (_, other) = declaration::v2().unwrap();
    assert_eq!(
        first.text(&other.name).unwrap_err().kind(),
        ErrorKind::ForeignField
    );
    let ordinary = snapshot.search("*", None, ranked).err().unwrap();
    assert_eq!(ordinary.kind(), ErrorKind::InvalidArgument);
    let refused = snapshot.count(FUZZY, 1).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidArgument);
    assert!(refused.source().is_none());
    let message = "root.label:$fuzzy: query has 2 candidates; refine it or raise the explicit 1-candidate bound";
    assert_eq!(
        refused.to_string(),
        format!("An invalid argument was passed: '{message}'")
    );
    assert_eq!(
        format!("{refused:?}"),
        format!("InvalidArgument({message:?})")
    );
    assert_eq!(snapshot.count("(", 2).unwrap_err().kind(), ErrorKind::Parse);
    for (args, expected) in [
        (
            &["--query", "(", "--fuzzy", "Market"][..],
            r#"SyntaxError("(")"#.to_owned(),
        ),
        (
            &["--query", FUZZY, "--count", "--max-candidates", "1"][..],
            format!("{refused:?}"),
        ),
        (
            &["--query", FUZZY, "--fuzzy", "Market"][..],
            r#""cannot combine --fuzzy with a root $fuzzy""#.to_owned(),
        ),
    ] {
        let out = run(&dir, "search", args);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert_eq!(out.stderr, format!("Error: {expected}\n").as_bytes());
    }
    assert_eq!(before, files(&dir));
}

#[test]
fn a_payload_only_seal_invalidates_an_unfinished_open() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    stage(root.path(), REPLAY);
    // One segment: sealing only, no group to rewrite or reorder.
    records(build(&dir, &[]));
    let (schema, _) = declaration::v2().unwrap();
    let pending = inspect(&dir).unwrap();
    let before = read(&dir.join("meta.json"));
    records(
        Command::new(env!("CARGO_BIN_EXE_merge"))
            .arg("--dir")
            .arg(&dir)
            .args(["--rounds", "0"])
            .output()
            .unwrap(),
    );
    assert_eq!(before["segments"], read(&dir.join("meta.json"))["segments"]);
    assert_ne!(pending.payload(), inspect(&dir).unwrap().payload());
    assert_eq!(
        pending.snapshot(&schema).err().unwrap().kind(),
        ErrorKind::Storage
    );
    assert_eq!(
        inspect(&dir)
            .unwrap()
            .snapshot(&schema)
            .unwrap()
            .count("*", 1)
            .unwrap(),
        5
    );
}

#[test]
fn cold_snapshot_survives_delete_and_retired_spatial_and_row_paths() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    stage(root.path(), REPLAY);
    records(build(&dir, &["--batch-size", "2"]));
    let (schema, _) = declaration::v2().unwrap();
    let old = inspect(&dir).unwrap().snapshot(&schema).unwrap();
    let pine = search(&dir, names::COMBINED, &[]);
    assert_eq!(pine.len(), 1);
    let extensions = schema.identity().unwrap().extensions;
    let paths: Vec<_> = files(&dir)
        .into_keys()
        .filter(|p| {
            p.extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| extensions.iter().any(|expected| expected == ext))
        })
        .collect();
    assert_eq!(paths.len(), 24);
    delete(&dir, "osm:w219666055");
    let detached = inspect(&dir).unwrap();
    assert!(!detached
        .payload()
        .unwrap()
        .starts_with("riffle.named-places/"));
    drop(detached);
    compact(&dir);
    assert!(paths.iter().all(|p| !p.exists()));

    let fresh = inspect(&dir).unwrap().snapshot(&schema).unwrap();
    assert_eq!(fresh.count(CROSS, 2).unwrap(), 0);
    let combined = format!(r#"{CROSS} AND names:$exists(key:name AND value:"James River")"#);
    assert_eq!(fresh.count(&combined, 2).unwrap(), 0);
    let hit = old
        .search(&combined, None, ONE)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(hit.identity, "osm:w219666055");
    assert_eq!(old.count(TOUCH, 2).unwrap(), 1);
    assert_eq!(search(&dir, names::COMBINED, &[]), pine);
    delete(&dir, "osm:n30049581");
    assert!(search(&dir, names::COMBINED, &[]).is_empty());
    assert_eq!(old.count(names::COMBINED, 1).unwrap(), 1);
}

#[test]
fn check_plugins_then_receipt_then_exact_declaration() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    stage(root.path(), REPLAY);
    records(build(&dir, &[]));
    let path = dir.join("meta.json");
    let original = read(&path);
    let refuse = |meta: &Value, expected: &str| {
        fs::write(&path, meta.to_string()).unwrap();
        let result = run(&dir, "search", &[]);
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty());
        assert_eq!(
            String::from_utf8(result.stderr).unwrap(),
            format!("Error: {expected}\n")
        );
        assert_eq!(read(&path), *meta);
    };
    let schema_error = r#""unexpected corpus schema""#;
    let mut changed = original.clone();
    changed["schema"].as_array_mut().unwrap().swap(0, 1);
    refuse(&changed, schema_error);
    changed["payload"] = json!(r#"riffle.named-places/1:{"phase":"ingesting"}"#);
    refuse(&changed, r#""named-places ingest is incomplete""#);
    changed["persisted_custom_extensions"]
        .as_array_mut()
        .unwrap()
        .push(json!("other"));
    refuse(&changed, r#"MissingPlugin("other")"#);
    for (pointer, replacement) in [
        ("/schema/12/options/indexing/tokenizer", json!("raw")),
        ("/schema/13/options/indexing/record", json!("basic")),
        ("/schema/18/options/params/index", json!("plane")),
        ("/index_settings/docstore_blocksize", json!(32768)),
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(pointer).unwrap() = replacement;
        refuse(&changed, schema_error);
    }
}
