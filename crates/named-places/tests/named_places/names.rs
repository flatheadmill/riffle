use super::*;

const LAKOTA: &str = r#"names:$exists(language:lkt AND value:"Wazíbló")"#;
pub(super) const COMBINED: &str = r#"tags.place:town AND label:$fuzzy("Pine Rigde") AND names:$exists(language:lkt) AND geometry:$intersects(-103 42.7, -102 42.7, -102 43.3, -103 43.3)"#;

pub(super) fn riverside(dir: &Path, town: &Value) {
    let pine = search(dir, LAKOTA, &[]);
    assert_eq!(pine.len(), 1);
    assert_eq!(pine[0]["source_id"], "osm:n30049581");
    assert_eq!(pine, search(dir, r#"names:$exists(key:"name:lkt")"#, &[]));
    assert!(search(dir, &LAKOTA.replace("lkt", "en"), &[]).is_empty());
    assert_eq!(
        pine,
        search(
            dir,
            r#"names:$exists(language:en) AND names:$exists(value:"Wazíbló")"#,
            &[]
        )
    );
    assert_eq!(
        pine,
        search(
            dir,
            r#"names:$exists(language:zh AND value:"派恩里奇")"#,
            &[]
        )
    );
    let ranked = search(dir, COMBINED, &[]);
    assert_eq!(ranked, std::slice::from_ref(town));
    assert_eq!(ranked[0]["match"]["label"], "Pine Ridge");
    let source: Value = serde_json::from_str(REPLAY.lines().next().unwrap()).unwrap();
    assert_eq!(ranked[0]["geometry"], source["geometry"]);
    let expected: Vec<_> = [
        ("name", None),
        ("name:en", Some("en")),
        ("name:lkt", Some("lkt")),
        ("name:zh", Some("zh")),
    ]
    .into_iter()
    .map(|(key, lang)| json!({"key":key,"language":lang,"value":source["properties"][key]}))
    .collect();
    assert_eq!(ranked[0]["labels"], json!(expected));
    for negative in [
        COMBINED.replace("place:town", "place:city"),
        COMBINED.replace("lkt", "es"),
        COMBINED.replace("-103", "-101").replace("-102", "-100"),
        COMBINED.replace("Pine Rigde", "James River"),
    ] {
        assert!(search(dir, &negative, &[]).is_empty());
    }
    let other = search(dir, "* AND -names:$exists(language:lkt)", &[]);
    assert_eq!(
        other
            .iter()
            .map(|r| r["source_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "osm:w219666055",
            "osm:w324923313",
            "osm:w478351634",
            "osm:w570064954"
        ]
    );
}

#[test]
fn only_selected_labels_supply_rows_and_only_localized_keys_supply_language() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    let a = point(
        1,
        json!({"name:alt":"  Exact  ", "name:fr-CA":"Île", "name:signed":"yes", "name:en":" "}),
    );
    let b = point(2, json!({"name:etymology:wikidata":"Q555"}));
    stage(root.path(), &format!("{a}\n{b}"));
    assert_eq!(
        records(build(&dir, &["--batch-size", "1"]))[0]["labeled"],
        1
    );
    for query in [
        r#"names:$exists(key:"name:alt" AND value:"  Exact  ")"#,
        r#"names:$exists(language:fr-CA AND value:"Île")"#,
    ] {
        let hits = search(&dir, query, &[]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["source_id"], "osm:n1");
    }
    for query in [
        "names:$exists(language:alt)",
        "names:$exists(language:en)",
        r#"names:$exists(language:"")"#,
        "names:$exists(value:Exact)",
        "names:$exists(value:yes)",
        "names:$exists(value:Q555)",
    ] {
        assert!(search(&dir, query, &[]).is_empty());
    }
    let unnamed = search(&dir, "* AND -names:$exists(language:fr-CA)", &[]);
    assert_eq!(unnamed.len(), 1);
    assert_eq!(unnamed[0]["source_id"], "osm:n2");
    assert_eq!(unnamed[0]["labels"], json!([]));
}

#[test]
fn row_admission_is_identical_at_ingest_and_during_prefix_replay() {
    refused_at_ingest_and_replay(
        json!({"name":"\0".repeat(50_000)}),
        "encoded admission limit",
    );
}

#[test]
fn exact_label_and_tag_limits_apply_at_ingest_and_during_prefix_replay() {
    refused_at_ingest_and_replay(
        json!({"alt_name":"x".repeat(65_531)}),
        "label is 65531 UTF-8 bytes",
    );
    refused_at_ingest_and_replay(
        json!({"note":"x".repeat(65_527)}),
        "string map value is 65527 UTF-8 bytes",
    );
}

#[test]
fn reserved_tag_keys_fail_at_ingest_and_during_prefix_replay() {
    refused_at_ingest_and_replay(
        json!({"x\0y":"nul"}),
        "string map key contains reserved U+0000",
    );
    refused_at_ingest_and_replay(
        json!({"x\u{1}y":"separator"}),
        "string map key contains reserved U+0001",
    );
}

fn refused_at_ingest_and_replay(properties: Value, reason: &str) {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    let args = ["--batch-size", "1"];
    let small = point(1, json!({"name":"kept"}));
    let large = |n| point(n, properties.clone());
    stage(root.path(), &format!("{small}\n{}", large(2)));
    let output = build(&dir, &args);
    assert!(String::from_utf8_lossy(&output.stderr).contains("line 2:"));
    failure(output, reason);
    let meta = dir.join("meta.json");
    let before = read(&meta);
    assert_eq!(checkpoint(&before)["cursor"]["line"], 1);
    fs::write(
        root.path().join("features.geojsonseq"),
        format!("\x1e{}\n", large(1)),
    )
    .unwrap();
    let replay = build(&dir, &["--batch-size", "1", "--resume"]);
    assert!(String::from_utf8_lossy(&replay.stderr).contains("line 1:"));
    failure(replay, reason);
    assert_eq!(read(&meta), before);
    assert!(!dir.join("corpus-ingest.json").exists());
}
