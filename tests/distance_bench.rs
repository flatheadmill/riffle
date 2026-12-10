use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tantivy::schema::Term;

fn invoke(binary: &str, args: &[&str], success: bool) -> Output {
    let executable = match binary {
        "ingest" => env!("CARGO_BIN_EXE_ingest"),
        "merge" => env!("CARGO_BIN_EXE_merge"),
        "distance-bench" => env!("CARGO_BIN_EXE_distance-bench"),
        _ => panic!("unknown binary: {binary}"),
    };
    let output = Command::new(executable).args(args).output().unwrap();
    assert_eq!(
        output.status.success(),
        success,
        "{binary} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn write(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}

fn hash(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

fn point(x: f64, y: f64) -> Value {
    json!({"type": "Point", "coordinates": [x,y]})
}

fn run(index: &Path, manifest: &Path, out: &Path, filter: Option<&str>, success: bool) {
    let mut args = vec![
        "run",
        "--dir",
        index.to_str().unwrap(),
        "--queries",
        manifest.to_str().unwrap(),
        "--walk",
        "flood",
        "--repeats",
        "2",
        "--out",
        out.to_str().unwrap(),
    ];
    if let Some(filter) = filter {
        args.extend(["--filter", filter]);
    }
    invoke("distance-bench", &args, success);
}

fn export(index: &Path, out: &Path, selected: Option<&Path>, success: bool) {
    let mut args = vec![
        "export",
        "--dir",
        index.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ];
    if let Some(selected) = selected {
        args.extend(["--ordinals", selected.to_str().unwrap()]);
    }
    invoke("distance-bench", &args, success);
}

#[test]
fn test_distance_bench_lifecycle() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let source = root.join("source.jsonl");
    let inside = point(-85.2, 44.7);
    let polygon = json!({"type":"Polygon", "coordinates":[[
        [-85.201,44.699],[-85.201,44.701],[-85.199,44.701],[-85.199,44.699],[-85.201,44.699]
    ]]});
    let geometries = vec![
        inside.clone(),
        point(-80.0, 40.0),
        point(-85.285, 44.7),
        json!({"type":"LineString","coordinates":[[-85.31,44.7],[-85.1,44.7]]}),
        polygon.clone(),
        json!({"type":"GeometryCollection","geometries":[point(-80.0,40.0),inside.clone()]}),
        json!({"type":"MultiPolygon","coordinates":[polygon["coordinates"].clone()]}),
        json!({"type":"GeometryCollection","geometries":[]}),
        point(-85.28, 44.7),
        json!({"type":"LineString","coordinates":[[-80.0,40.0],[-80.01,40.0]]}),
    ];
    let mut lines = vec![
        json!({"type":"Feature","properties":{},"geometry":inside}).to_string(),
        "".into(),
        "{".into(),
        "[]".into(),
        "{\"type\":\"Feature\"}".into(),
    ];
    for geometry in geometries {
        lines.push(json!({"type":"Feature","properties":{},"geometry":geometry}).to_string());
    }
    fs::write(&source, lines.join("\n") + "\n").unwrap();
    let index = root.join("index");
    let ingest_args = [
        "--input",
        source.to_str().unwrap(),
        "--dir",
        index.to_str().unwrap(),
        "--source-ordinal",
        "--batch-size",
        "2",
    ];
    invoke("ingest", &ingest_args, true);
    invoke("ingest", &ingest_args, false);
    let receipt_path = index.join("source-ingest.json");
    assert!(!index.join("source-ingest.json.partial").exists());
    let receipt = read(&receipt_path);
    assert_eq!(receipt["source_sha256"], hash(&source));
    assert_eq!(receipt["lines_read"], 15);
    assert_eq!(receipt["accepted"], 11);
    assert_eq!(receipt["skipped"].as_array().unwrap().len(), 4);
    assert_eq!(receipt["writer_threads"], 1);
    assert!(receipt["rings_reversed"].as_u64().unwrap() > 0);
    assert_eq!(
        riffle::open_index(&index)
            .unwrap()
            .schema()
            .get_field("geometry")
            .unwrap()
            .field_id(),
        4
    );

    // Neither completed nor interrupted identified indexes accept ordinary append.
    let original_meta = hash(&index.join("meta.json"));
    let receipt_bytes = fs::read(&receipt_path).unwrap();
    for completed in [true, false] {
        if !completed {
            fs::remove_file(&receipt_path).unwrap();
        }
        invoke(
            "ingest",
            &[
                "--input",
                source.to_str().unwrap(),
                "--dir",
                index.to_str().unwrap(),
            ],
            false,
        );
        assert_eq!(hash(&index.join("meta.json")), original_meta);
    }
    fs::write(&receipt_path, receipt_bytes).unwrap();

    let rectangle = json!({"type":"Polygon","coordinates":[[
        [-85.28,44.63],[-85.08,44.63],[-85.08,44.83],[-85.28,44.83],[-85.28,44.63]
    ]]});
    let bits = format!("{:016x}", (2000.0f64 / 6371000.0).to_bits());
    let manifest = root.join("queries.json");
    let mut queries = Vec::new();
    for (name, geometry) in [
        ("box", rectangle),
        ("point", point(-85.2, 44.7)),
        (
            "line",
            json!({"type":"LineString","coordinates":[[-85.3,44.7],[-85.1,44.7]]}),
        ),
    ] {
        let file = root.join(format!("{name}.json"));
        write(&file, &geometry);
        queries.push(
            json!({"name":name, "geometry":file.file_name().unwrap().to_str().unwrap(),
            "sha256":hash(&file), "radians_bits":bits}),
        );
    }
    let specification = json!({"version":1, "queries":queries});
    write(&manifest, &specification);
    let fresh = root.join("fresh-run");
    run(&index, &manifest, &fresh, None, true);
    let expected = json!([1, 6, 8, 9, 10, 11, 12, 14]);
    assert_eq!(read(&fresh.join("box.ids.json")), expected);
    assert_eq!(
        read(&fresh.join("point.ids.json")),
        json!([1, 6, 9, 10, 11, 12])
    );
    assert_eq!(read(&fresh.join("line.ids.json")), expected);
    let report = read(&fresh.join("run.json"));
    assert_eq!(report["filter"], "none");
    assert_eq!(report["index_meta_sha256"], original_meta);
    assert_eq!(
        report["source_ingest"]["source_sha256"],
        receipt["source_sha256"]
    );
    assert_eq!(report["query_manifest_sha256"], hash(&manifest));
    assert_eq!(
        report["executable"]["sha256"],
        hash(Path::new(env!("CARGO_BIN_EXE_distance-bench")))
    );
    assert_eq!(
        report["executable"]["dependencies"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(report["results"][0]["query"]["radians_bits"], bits);
    assert!(report["results"][0]["occupied_walk"].is_null());
    assert!(report["segments"].as_array().unwrap().len() > 1);
    let added: u64 = report["results"][0]["diagnostic_replay"]["segments"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|segment| {
            ["containment", "covering", "flood"]
                .map(|phase| segment[phase]["documents_added"].as_u64().unwrap())
        })
        .sum();
    assert_eq!(added, 8);

    let all = root.join("all.jsonl");
    export(&index, &all, None, true);
    let exported: Vec<Value> = fs::read_to_string(&all)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(exported.len(), 11);
    let export_manifest = read(&root.join("all.jsonl.manifest.json"));
    assert_eq!(
        export_manifest["projection_checks"],
        json!({"match":10,"unindexed_empty":1})
    );
    assert_eq!(export_manifest["executable"], report["executable"]);
    let stored = &exported
        .iter()
        .find(|v| v["properties"]["source_line"] == 10)
        .unwrap()["geometry"];
    assert_ne!(stored, &polygon);
    let selected = root.join("selected.json");
    write(&selected, &json!([6, 10]));
    let subset = root.join("subset.jsonl");
    export(&index, &subset, Some(&selected), true);
    assert_eq!(fs::read_to_string(&subset).unwrap().lines().count(), 2);
    assert_eq!(
        read(&root.join("subset.jsonl.manifest.json"))["ordinals_sha256"],
        hash(&selected)
    );
    write(&selected, &json!([2]));
    let missing = root.join("missing.jsonl");
    export(&index, &missing, Some(&selected), false);
    assert!(!missing.exists());
    let completed_hash = hash(&all);
    export(&index, &all, None, false);
    assert_eq!(hash(&all), completed_hash);

    invoke(
        "merge",
        &[
            "--dir",
            index.to_str().unwrap(),
            "--target",
            "1",
            "--segments",
            "2",
            "--threads",
            "1",
        ],
        true,
    );
    let merged = root.join("merged-run");
    run(&index, &manifest, &merged, None, true);
    for name in ["box", "point", "line"] {
        assert_eq!(
            read(&merged.join(format!("{name}.ids.json"))),
            read(&fresh.join(format!("{name}.ids.json")))
        );
    }
    assert_eq!(
        read(&merged.join("run.json"))["segments"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let merged_export = root.join("merged.jsonl");
    export(&index, &merged_export, None, true);
    assert_eq!(
        read(&root.join("merged.jsonl.manifest.json"))["projection_checks"],
        export_manifest["projection_checks"]
    );

    let opened = riffle::open_index(&index).unwrap();
    let field = opened.schema().get_field("source_line").unwrap();
    let mut writer = opened
        .writer_with_num_threads::<tantivy::TantivyDocument>(1, 20_000_000)
        .unwrap();
    writer.delete_term(Term::from_field_u64(field, 6));
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    let deleted = root.join("deleted-run");
    run(&index, &manifest, &deleted, None, true);
    assert_eq!(
        read(&deleted.join("box.ids.json")),
        json!([1, 8, 9, 10, 11, 12, 14])
    );
    let deleted_report = read(&deleted.join("run.json"));
    assert_eq!(
        deleted_report["results"][0]["repetitions"][0]["deleted_hits_removed"],
        1
    );
    let filtered = root.join("deleted-live");
    run(&index, &manifest, &filtered, Some("live"), true);
    let filtered_report = read(&filtered.join("run.json"));
    assert_eq!(filtered_report["filter"], "live");
    assert_eq!(
        filtered_report["results"][0]["repetitions"][0]["deleted_hits_removed"],
        0
    );
    for name in ["box", "point", "line"] {
        assert_eq!(
            read(&filtered.join(format!("{name}.ids.json"))),
            read(&deleted.join(format!("{name}.ids.json")))
        );
    }

    let mut bad = specification.clone();
    bad["queries"][0]["sha256"] = json!("0".repeat(64));
    write(&manifest, &bad);
    let failed = root.join("bad-hash");
    run(&index, &manifest, &failed, None, false);
    assert!(!failed.exists());
    bad = specification.clone();
    bad["queries"][0]["radians_bits"] = json!("7ff0000000000000");
    write(&manifest, &bad);
    run(&index, &manifest, &root.join("bad-distance"), None, false);
    write(&manifest, &specification);
    run(&index, &manifest, &fresh, None, false);
    assert_eq!(read(&fresh.join("run.json")), report);

    let plane = root.join("plane");
    invoke(
        "ingest",
        &[
            "--input",
            source.to_str().unwrap(),
            "--dir",
            plane.to_str().unwrap(),
            "--source-ordinal",
            "--plane",
            "--limit",
            "2",
        ],
        true,
    );
    let plane_receipt = read(&plane.join("source-ingest.json"));
    assert_eq!(plane_receipt["surface"], "plane");
    assert_eq!(plane_receipt["accepted"], 2);
    assert_eq!(plane_receipt["lines_read"], 6);
    let plane_run = root.join("plane-run");
    run(&plane, &manifest, &plane_run, None, false);
    assert!(!plane_run.exists());
}

#[test]
fn test_ingest_append_requires_matching_surface() {
    let temporary = tempfile::tempdir().unwrap();
    let source = temporary.path().join("source.jsonl");
    write(
        &source,
        &json!({"type":"Feature", "geometry":point(-85.2,44.7)}),
    );
    for plane in [false, true] {
        let index = temporary
            .path()
            .join(if plane { "plane" } else { "sphere" });
        let mut args = vec![
            "--input",
            source.to_str().unwrap(),
            "--dir",
            index.to_str().unwrap(),
        ];
        if plane {
            args.push("--plane");
        }
        invoke("ingest", &args, true);
        invoke("ingest", &args, true);
        assert_eq!(
            riffle::open_index(&index)
                .unwrap()
                .reader()
                .unwrap()
                .searcher()
                .num_docs(),
            2
        );
        let before = hash(&index.join("meta.json"));
        if plane {
            args.pop();
        } else {
            args.push("--plane");
        }
        let refused = invoke("ingest", &args, false);
        assert!(String::from_utf8_lossy(&refused.stderr).contains("schema"));
        assert_eq!(hash(&index.join("meta.json")), before);
    }
}
