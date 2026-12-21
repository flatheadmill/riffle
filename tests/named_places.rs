use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};
use tempfile::TempDir;

fn named_places(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_named-places"))
        .args(args)
        .output()
        .expect("run named-places")
}

fn merge(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_merge"))
        .args(args)
        .output()
        .expect("run merge")
}

fn text(output: &[u8]) -> String {
    String::from_utf8(output.to_vec()).expect("UTF-8 process output")
}

fn fixture(path: &Path) {
    let source = json!({
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "id": "n1",
                "properties": {"name": "Pine Ridge", "place": "town", "population": "3308"},
                "geometry": {"type": "Point", "coordinates": [-102.552263, 43.028378]}
            },
            {
                "type": "Feature",
                "id": "n2",
                "properties": {"name": "Pine Ridge", "place": "village"},
                "geometry": {"type": "Point", "coordinates": [-96.7, 44.3]}
            },
            {
                "type": "Feature",
                "id": "n3",
                "properties": {"name": "Alpha City", "place": "city"},
                "geometry": {"type": "Point", "coordinates": [-100.0, 44.0]}
            },
            {
                "type": "Feature",
                "id": "n4",
                "properties": {"name": "Beta City", "place": "city"},
                "geometry": {"type": "Point", "coordinates": [-101.0, 44.0]}
            },
            {
                "type": "Feature",
                "properties": {"name": "No identity", "place": "town"},
                "geometry": {"type": "Point", "coordinates": [-99.0, 44.0]}
            }
        ]
    });
    fs::write(path, serde_json::to_vec(&source).unwrap()).unwrap();
}

#[test]
fn builds_compacts_reopens_and_searches_the_application_slice() {
    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join("places.geojson");
    let index = temporary.path().join("index");
    fixture(&source);

    let build = named_places(&[
        "build",
        "--input",
        source.to_str().unwrap(),
        "--dir",
        index.to_str().unwrap(),
        "--dataset",
        "fixture-2026-12-21",
        "--batch-size",
        "2",
    ]);
    assert!(build.status.success(), "{}", text(&build.stderr));
    let summary: Value = serde_json::from_slice(&build.stdout).unwrap();
    assert_eq!(summary["source_features"], 5);
    assert_eq!(summary["admitted"], 4);
    assert_eq!(summary["named"], 4);
    assert_eq!(summary["rejected"], 1);
    assert_eq!(summary["segments"], 2);

    let compact = merge(&[
        "--dir",
        index.to_str().unwrap(),
        "--target",
        "1",
        "--segments",
        "4",
    ]);
    assert!(compact.status.success(), "{}", text(&compact.stderr));

    let search = named_places(&[
        "search",
        "--dir",
        index.to_str().unwrap(),
        "--name",
        "Pine Rigde",
        "--bbox",
        "-103",
        "42.7",
        "-102",
        "43.3",
    ]);
    assert!(search.status.success(), "{}", text(&search.stderr));
    let records: Vec<Value> = text(&search.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records[0]["candidates"], 1);
    assert_eq!(records[1]["source_id"], "n1");
    assert_eq!(records[1]["dataset"], "fixture-2026-12-21");
    assert_eq!(records[1]["name"], "Pine Ridge");
    assert_eq!(records[1]["edit_distance"], 1);
    assert_eq!(records[1]["properties"]["population"], "3308");
    assert_eq!(records[1]["geometry"]["type"], "Point");

    let broad = named_places(&[
        "search",
        "--dir",
        index.to_str().unwrap(),
        "--name",
        "city",
        "--bbox",
        "-105",
        "40",
        "-95",
        "46",
        "--max-candidates",
        "1",
    ]);
    assert!(!broad.status.success());
    assert!(text(&broad.stderr).contains("2 candidates"));
}
