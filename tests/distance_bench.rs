use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tantivy::schema::Term;

fn invoke(binary: &str, args: &[&str], success: bool) -> Output {
    let executable = match binary {
        "ingest" => env!("CARGO_BIN_EXE_ingest"),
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

// These are untagged engine fixtures. Keep the original pairwise merge
// ancestry (a final trio instead of a singleton) without a sibling CLI.
fn compact(index: &Path) {
    let index = riffle::open_index(index).unwrap();
    let mut writer: tantivy::IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    loop {
        let ids = index.searchable_segment_ids().unwrap();
        if ids.len() <= 1 {
            break;
        }
        let mut pending = Vec::new();
        let mut rest = ids.as_slice();
        while !rest.is_empty() {
            let (group, tail) = rest.split_at(if rest.len() == 3 { 3 } else { 2 });
            pending.push(writer.merge(group));
            rest = tail;
        }
        for merge in pending {
            merge.wait().unwrap();
        }
    }
    writer.wait_merging_threads().unwrap();
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn write(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}

fn json_lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn hash(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

fn point(x: f64, y: f64) -> Value {
    json!({"type": "Point", "coordinates": [x,y]})
}

fn run(
    index: &Path,
    manifest: &Path,
    out: &Path,
    filter: Option<&str>,
    storage: &[&str],
    success: bool,
) {
    let mut args = vec![
        "run",
        "--dir",
        index.to_str().unwrap(),
        "--queries",
        manifest.to_str().unwrap(),
        "--repeats",
        "2",
        "--out",
        out.to_str().unwrap(),
    ];
    if let Some(filter) = filter {
        args.extend(["--filter", filter]);
    }
    args.extend_from_slice(storage);
    invoke("distance-bench", &args, success);
}

fn reference(index: &Path, manifest: &Path, out: &Path) {
    invoke(
        "distance-bench",
        &[
            "reference",
            "--dir",
            index.to_str().unwrap(),
            "--queries",
            manifest.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
        true,
    );
}

// Use all live complete values, not a different invocation of the indexed search.
fn check_run(out: &Path, reference: &Path) -> Value {
    let expected = read(&reference.join("reference.json"));
    let actual = read(&out.join("run.json"));
    assert_eq!(expected["scope"], "complete live corpus");
    for key in [
        "index_meta_sha256",
        "source_ingest_sha256",
        "query_manifest_sha256",
        "segments",
    ] {
        assert_eq!(actual[key], expected[key], "{key}");
    }
    let rows = actual["results"].as_array().unwrap();
    let answers = expected["results"].as_array().unwrap();
    assert_eq!(rows.len(), answers.len());
    for (row, answer) in rows.iter().zip(answers) {
        assert_eq!(row["query"], answer["query"]);
        assert_eq!(row["hits"], answer["hits"]);
        assert_eq!(row["result_file"], answer["result_file"]);
        let file = row["result_file"].as_str().unwrap();
        assert_eq!(hash(&out.join(file)), row["result_sha256"]);
        assert_eq!(
            fs::read(out.join(file)).unwrap(),
            fs::read(reference.join(file)).unwrap(),
            "{file}"
        );
    }
    actual
}

fn check_segments(index: &Path, manifest: &Path, reference: &Path, filter: &str) {
    for (path, clients) in [("direct", 1), ("searcher", 2)] {
        for workers in [1, 2] {
            let out = reference.join(format!("{filter}-{path}-{workers}"));
            invoke(
                "distance-bench",
                &[
                    "segments",
                    "--dir",
                    index.to_str().unwrap(),
                    "--queries",
                    manifest.to_str().unwrap(),
                    "--path",
                    path,
                    "--workers",
                    &workers.to_string(),
                    "--clients",
                    &clients.to_string(),
                    "--filter",
                    filter,
                    "--repeats",
                    "2",
                    "--out",
                    out.to_str().unwrap(),
                ],
                true,
            );
            let run = check_run(&out, reference);
            let merged = run["segments"].as_array().unwrap().len() == 1;
            assert_eq!(run["filter"], filter);
            assert_eq!(run["path"], path);
            assert_eq!(run["workers"], workers);
            assert_eq!(
                run["pool_threads"],
                if merged || workers == 1 { 0 } else { 2 }
            );
            assert_eq!(run["results"].as_array().unwrap().len(), 3);
            for row in run["results"].as_array().unwrap() {
                let measurement = &row["measurement"];
                let batches = measurement["clients"].as_array().unwrap();
                assert_eq!(batches.len(), clients);
                assert!(measurement["requests_per_second"].as_f64().unwrap() > 0.0);
                for batch in batches {
                    let requests = batch["requests"].as_array().unwrap();
                    assert_eq!(requests.len(), 2);
                    for request in requests {
                        assert_eq!(request["map_ns"].is_number(), path == "direct");
                        assert!(request["latency_ns"].as_u64().unwrap() > 0);
                    }
                }
            }
        }
    }
}

fn check_variants(
    index: &Path,
    manifest: &Path,
    reference: &Path,
    out: &Path,
    filter: Option<&str>,
) -> Value {
    run(index, manifest, out, filter, &[], true);
    let ignore = check_run(out, reference);
    assert_eq!(ignore["docids"], "ignore");
    assert!(ignore["blocks"].is_null());
    check_diagnostics(&ignore);
    for blocks in [false, true] {
        let dest = out.join(if blocks { "blocks" } else { "sidecar" });
        let mut storage = vec!["--docids", "sidecar"];
        if blocks {
            storage.push("--blocks");
        }
        run(index, manifest, &dest, filter, &storage, true);
        let report = check_run(&dest, reference);
        assert_eq!(report["docids"], "sidecar");
        assert_eq!(report["filter"], ignore["filter"]);
        if blocks {
            assert!(report["blocks"]["fields"].as_u64().unwrap() > 0);
            assert!(report["blocks"]["list_bytes"].as_u64().unwrap() > 0);
        } else {
            assert!(report["blocks"].is_null());
        }
        check_diagnostics(&report);
        // The reference skips deletions entirely. Compare raw deleted hits across storage modes.
        for (result, prior) in report["results"]
            .as_array()
            .unwrap()
            .iter()
            .zip(ignore["results"].as_array().unwrap())
        {
            assert_eq!(
                result["repetitions"][0]["deleted_doc_addresses"],
                prior["repetitions"][0]["deleted_doc_addresses"]
            );
        }
    }
    ignore
}

fn check_diagnostics(report: &Value) {
    assert_eq!(report["version"], 2);
    assert_eq!(report["walk"], "occupied");
    for result in report["results"].as_array().unwrap() {
        assert!(result.get("flood_cover").is_none());
        assert!(result["adaptive_query_cells"].as_u64().unwrap() > 0);
        assert!(result["query_hierarchy_nodes"].as_u64().unwrap() > 0);
        let levels = result["query_boundary_leaf_levels"].as_array().unwrap();
        assert_eq!(levels.len(), 31);
        let leaves = levels.iter().map(|v| v.as_u64().unwrap()).sum::<u64>();
        assert!(leaves > 0 && leaves <= result["query_hierarchy_nodes"].as_u64().unwrap());
        assert_eq!(result["occupied_walk"]["range_acceptance"], true);
        let mut added = 0;
        for segment in result["diagnostic_replay"]["segments"].as_array().unwrap() {
            assert_eq!(segment.get("intersects_elapsed_ns"), Some(&Value::Null));
            assert!(segment.get("covering").is_none());
            assert!(segment.get("flood").is_none());
            assert!(segment["containment"]["complete_member_contains_tests"].is_u64());
            for phase in ["containment", "occupied"] {
                let count = |key: &str| segment[phase][key].as_u64().unwrap();
                assert_eq!(
                    count("clipped_shape_refs"),
                    count("document_lookups") + count("seen_skips")
                );
                assert!(
                    count("settled_document_skips") + count("filtered_skips")
                        <= count("document_lookups")
                );
                added += count("documents_added");
            }
            let occupied = &segment["occupied"];
            let acceptance = &occupied["acceptance"];
            let count = |key: &str| acceptance[key].as_u64().unwrap();
            let ranges = count("accepted_ranges");
            assert_eq!(
                ranges,
                count("hint_accepts")
                    + count("vertex_accepts")
                    + count("edge_accepts")
                    + count("interior_accepts")
            );
            let work = |key: &str| occupied[key].as_u64().unwrap();
            let skips = work("all_seen_leaves") + work("sidecar_settled_leaves");
            assert_eq!(
                work("leaf_prechecks"),
                skips
                    + work("rejected_leaves")
                    + count("accepted_leaves")
                    + work("stored_cells_opened")
            );
            assert_eq!(
                count("accepted_positions")
                    + work("rejected_positions")
                    + skips
                    + work("stored_cells_opened"),
                segment["cell_count"].as_u64().unwrap()
            );
            assert!(count("interior_accepts") <= count("interior_tests"));
            assert!(count("interior_positions") <= count("accepted_positions"));
            assert!(count("interior_documents_added") <= count("bulk_documents_added"));
            assert_eq!(
                count("bulk_shape_refs") + count("bulk_sidecar_refs") + count("bulk_list_refs"),
                count("bulk_seen_skips")
                    + count("bulk_filtered_skips")
                    + count("bulk_repeat_skips")
                    + count("bulk_documents_added")
            );
            if report["docids"] == "ignore" {
                assert_eq!(work("sidecar_settled_leaves"), 0);
                assert_eq!(work("precheck_sidecar_refs"), 0);
                assert_eq!(work("leaf_decodes"), work("leaf_prechecks"));
                assert_eq!(count("bulk_sidecar_refs"), 0);
                assert_eq!(
                    count("bulk_cells_decoded"),
                    count("accepted_positions") - count("accepted_leaves")
                );
            } else {
                assert_eq!(work("all_seen_leaves"), 0);
                assert_eq!(work("leaf_decodes"), work("stored_cells_opened"));
                assert_eq!(
                    work("leaf_prechecks"),
                    skips + work("precheck_short_circuits")
                );
                assert!(work("precheck_sidecar_refs") >= work("leaf_prechecks"));
                assert_eq!(count("bulk_shape_refs"), 0);
                assert_eq!(count("bulk_cells_decoded"), 0);
            }
            for (histogram, total) in [
                ("occupied_leaf_levels", "stored_cells_opened"),
                ("rejected_range_levels", "boundary_rejected_ranges"),
            ] {
                let levels = occupied[histogram].as_array().unwrap();
                assert_eq!(levels.len(), 31);
                assert_eq!(
                    levels.iter().map(|v| v.as_u64().unwrap()).sum::<u64>(),
                    occupied[total].as_u64().unwrap()
                );
            }
            assert_eq!(work("range_lookups"), 6 + 3 * work("range_splits"));
            assert_eq!(
                work("queue_pops") + work("empty_lookups"),
                6 + 4 * work("range_splits")
            );
        }
        assert_eq!(
            added,
            result["hits"].as_u64().unwrap()
                + result["repetitions"][0]["deleted_hits_removed"]
                    .as_u64()
                    .unwrap()
        );
    }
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
    let direct = root.join("direct");
    reference(&index, &manifest, &direct);
    let report = check_variants(&index, &manifest, &direct, &fresh, None);
    let invalid = root.join("blocks-without-sidecar");
    run(&index, &manifest, &invalid, None, &["--blocks"], false);
    assert!(!invalid.exists());
    let expected = json!([1, 6, 8, 9, 10, 11, 12, 14]);
    assert_eq!(read(&fresh.join("box.ids.json")), expected);
    assert_eq!(
        read(&fresh.join("point.ids.json")),
        json!([1, 6, 9, 10, 11, 12])
    );
    assert_eq!(read(&fresh.join("line.ids.json")), expected);
    check_segments(&index, &manifest, &direct, "none");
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
    assert_eq!(
        report["results"][0]["query"]["squared_chord_threshold_bits"],
        format!(
            "{:016x}",
            tantivy_spatial::s1chord_angle::S1ChordAngle::from_radians(2000.0 / 6371000.0)
                .length2()
                .to_bits()
        )
    );
    assert!(report["segments"].as_array().unwrap().len() > 1);

    let direct_report = read(&direct.join("reference.json"));
    assert_eq!(direct_report["scope"], "complete live corpus");
    assert_eq!(direct_report["population_documents"], 11);
    for result in direct_report["results"].as_array().unwrap() {
        assert!(result["distance_rows"].is_null());
        assert_eq!(result["documents_without_geometry"], 1);
        assert_eq!(
            result["nearest_value_below_or_at_threshold"]["scope"],
            "complete live corpus"
        );
        assert_eq!(
            result["nearest_value_above_threshold"]["scope"],
            "complete live corpus"
        );
        let threshold = 2000.0 / 6371000.0;
        assert!(
            result["nearest_value_below_or_at_threshold"]["radians"]
                .as_f64()
                .unwrap()
                <= threshold
        );
        assert!(
            result["nearest_value_above_threshold"]["radians"]
                .as_f64()
                .unwrap()
                > threshold
        );
    }
    assert!(direct_report["results"]
        .as_array()
        .unwrap()
        .iter()
        .all(|q| q["origin_true_members"] == 0));

    let reference_selection = root.join("reference-selection.json");
    write(&reference_selection, &json!([1, 6, 13]));
    let subset_reference = root.join("subset-reference");
    invoke(
        "distance-bench",
        &[
            "reference",
            "--dir",
            index.to_str().unwrap(),
            "--queries",
            manifest.to_str().unwrap(),
            "--out",
            subset_reference.to_str().unwrap(),
            "--ordinals",
            reference_selection.to_str().unwrap(),
            "--record-distances",
        ],
        true,
    );
    let subset_report = read(&subset_reference.join("reference.json"));
    assert_eq!(subset_report["scope"], "selected source ordinals");
    assert_eq!(subset_report["population_documents"], 3);
    assert_eq!(subset_report["ordinals_sha256"], hash(&reference_selection));
    for result in subset_report["results"].as_array().unwrap() {
        assert_eq!(
            result["nearest_value_below_or_at_threshold"]["scope"],
            "selected source ordinals"
        );
        assert_eq!(result["complete_values"], 2);
        assert_eq!(result["documents_without_geometry"], 1);
        let row_record = &result["distance_rows"];
        assert_eq!(row_record["rows"], 3);
        assert_eq!(row_record["value_rows"], 2);
        assert_eq!(row_record["no_geometry_rows"], 1);
        let path = subset_reference.join(row_record["file"].as_str().unwrap());
        assert_eq!(row_record["sha256"], hash(&path));
        let mut rows = json_lines(&path);
        rows.sort_by_key(|row| row["source_line"].as_u64().unwrap());
        assert_eq!(
            rows.iter()
                .map(|row| row["source_line"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 6, 13]
        );
        for row in &rows[..2] {
            assert_eq!(row["kind"], "value");
            assert!(row["segment_id"].is_string());
            assert!(row["value_head"].is_u64());
            assert!(row["special"].is_null());
            let distance = f64::from_bits(
                u64::from_str_radix(row["squared_chord_bits"].as_str().unwrap(), 16).unwrap(),
            );
            let threshold = f64::from_bits(
                u64::from_str_radix(
                    result["query"]["squared_chord_threshold_bits"]
                        .as_str()
                        .unwrap(),
                    16,
                )
                .unwrap(),
            );
            assert!(distance <= threshold);
            assert!(row["radians"].as_f64().unwrap().is_finite());
            assert!(row["members"].as_u64().unwrap() > 0);
            assert!(row["vertices"].as_u64().unwrap() > 0);
            assert!(row["edges"].as_u64().unwrap() > 0);
            assert_eq!(row["origin_true_members"], 0);
            assert!([
                "edge_minimum",
                "query_vertex_in_candidate",
                "candidate_vertex_in_query"
            ]
            .contains(&row["route"].as_str().unwrap()));
        }
        assert_eq!(rows[2]["kind"], "no_geometry");
        assert!(rows[2]["value_head"].is_null());
        assert!(rows[2].get("squared_chord_bits").is_none());
        assert_eq!(
            read(&subset_reference.join(result["result_file"].as_str().unwrap())),
            json!([1, 6])
        );
    }
    let full_rows = root.join("full-reference-rows");
    invoke(
        "distance-bench",
        &[
            "reference",
            "--dir",
            index.to_str().unwrap(),
            "--queries",
            manifest.to_str().unwrap(),
            "--out",
            full_rows.to_str().unwrap(),
            "--record-distances",
        ],
        true,
    );
    let full_report = read(&full_rows.join("reference.json"));
    assert_eq!(full_report["scope"], "complete live corpus");
    for result in full_report["results"].as_array().unwrap() {
        assert_eq!(result["distance_rows"]["rows"], 11);
        let file = result["result_file"].as_str().unwrap();
        assert_eq!(
            fs::read(full_rows.join(file)).unwrap(),
            fs::read(direct.join(file)).unwrap()
        );
    }
    for selection in [json!([2]), json!([1, 1]), json!([0])] {
        write(&reference_selection, &selection);
        let failed_reference = root.join("bad-reference-selection");
        invoke(
            "distance-bench",
            &[
                "reference",
                "--dir",
                index.to_str().unwrap(),
                "--queries",
                manifest.to_str().unwrap(),
                "--out",
                failed_reference.to_str().unwrap(),
                "--ordinals",
                reference_selection.to_str().unwrap(),
            ],
            false,
        );
        assert!(!failed_reference.exists());
    }

    let listing_selection = root.join("listing-selection.json");
    write(&listing_selection, &json!([1, 6, 9, 10, 11, 12, 13]));
    let fresh_listings = root.join("fresh-listings");
    invoke(
        "distance-bench",
        &[
            "listings",
            "--dir",
            index.to_str().unwrap(),
            "--ordinals",
            listing_selection.to_str().unwrap(),
            "--out",
            fresh_listings.to_str().unwrap(),
        ],
        true,
    );
    let listing_manifest = read(&fresh_listings.join("manifest.json"));
    assert_eq!(listing_manifest["version"], 3);
    assert!(listing_manifest["omitted_cells"].as_u64().unwrap() > 0);
    assert_eq!(
        listing_manifest["omitted_sha256"],
        hash(&fresh_listings.join("omitted.jsonl"))
    );
    assert_eq!(listing_manifest["identity"]["population_documents"], 7);
    assert_eq!(
        listing_manifest["identity"]["unindexed_source_lines"],
        json!([13])
    );
    assert_eq!(
        listing_manifest["members_sha256"],
        hash(&fresh_listings.join("members.jsonl"))
    );
    assert_eq!(
        listing_manifest["listings_sha256"],
        hash(&fresh_listings.join("listings.jsonl"))
    );
    assert!(
        listing_manifest["directory_cells_scanned"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(listing_manifest["identity"]["parity_preflight"].is_null());
    let budgeted = root.join("budgeted-listings");
    invoke(
        "distance-bench",
        &[
            "listings",
            "--dir",
            index.to_str().unwrap(),
            "--ordinals",
            listing_selection.to_str().unwrap(),
            "--out",
            budgeted.to_str().unwrap(),
            "--max-parity-crossings",
            "18446744073709551615",
        ],
        true,
    );
    let budget_manifest = read(&budgeted.join("manifest.json"));
    let preflight = &budget_manifest["identity"]["parity_preflight"];
    assert_eq!(preflight["exceeded"], false);
    let charge = preflight["upper_bound_crossing_tests"].as_u64().unwrap();
    assert!(charge > 0);
    let actual = budget_manifest["identity"]["actual_parity_crossing_tests"]
        .as_u64()
        .unwrap();
    assert!(actual > 0 && actual <= charge);
    assert_eq!(
        listing_manifest["identity"]["actual_parity_crossing_tests"],
        actual
    );
    let sum: u64 = preflight["closed_members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|member| {
            let expected = 2
                * member["edges"].as_u64().unwrap()
                * (member["listing_centers"].as_u64().unwrap()
                    + member["omitted_centers"].as_u64().unwrap());
            assert_eq!(
                member["upper_bound_crossing_tests"].as_u64().unwrap(),
                expected
            );
            expected
        })
        .sum();
    assert_eq!(sum, charge);
    for file in ["members.jsonl", "listings.jsonl", "omitted.jsonl"] {
        assert_eq!(
            fs::read(budgeted.join(file)).unwrap(),
            fs::read(fresh_listings.join(file)).unwrap()
        );
    }
    for (limit, success) in [(charge, true), (charge - 1, false)] {
        let out = root.join(format!("charge-{limit}"));
        invoke(
            "distance-bench",
            &[
                "listings",
                "--dir",
                index.to_str().unwrap(),
                "--ordinals",
                listing_selection.to_str().unwrap(),
                "--out",
                out.to_str().unwrap(),
                "--max-parity-crossings",
                &limit.to_string(),
            ],
            success,
        );
        if success {
            assert!(out.join("manifest.json").exists());
        } else {
            let exhausted = read(&out.join("budget-exceeded.json"));
            assert_eq!(exhausted["status"], "not completed");
            assert_eq!(
                exhausted["parity_preflight"]["upper_bound_crossing_tests"],
                charge
            );
            assert_eq!(exhausted["parity_preflight"]["exceeded"], true);
            assert!(!out.join("manifest.json").exists());
            assert!(!out.join("members.jsonl").exists());
        }
    }
    let canonical_members = |out: &Path| {
        let mut members: Vec<_> = json_lines(&out.join("members.jsonl"))
            .into_iter()
            .map(|m| {
                (
                    m["source_line"].as_u64().unwrap(),
                    m["member_in_value"].as_u64().unwrap(),
                    m["edges"].clone(),
                )
            })
            .collect();
        members.sort_by_key(|m| (m.0, m.1));
        members
    };
    assert_eq!(canonical_members(&fresh_listings).len(), 7);
    for member in json_lines(&fresh_listings.join("members.jsonl")) {
        assert_eq!(
            member["frame_checks"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|sample| sample["face"] == sample["preferred_face"])
                .count(),
            2
        );
    }
    for listing in json_lines(&fresh_listings.join("listings.jsonl")) {
        for padding in ["nominal", "padded", "support"] {
            assert_eq!(listing["bounds_bits"][padding].as_array().unwrap().len(), 4);
        }
        assert_eq!(listing["center_bits"].as_array().unwrap().len(), 3);
        assert!(listing["complete_center_inside"].is_boolean());
    }
    let query_listings = root.join("query-listings");
    invoke(
        "distance-bench",
        &[
            "query-listings",
            "--queries",
            manifest.to_str().unwrap(),
            "--out",
            query_listings.to_str().unwrap(),
        ],
        true,
    );
    assert_eq!(read(&query_listings.join("manifest.json"))["members"], 3);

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

    compact(&index);
    let merged = root.join("merged-run");
    let merged_reference = root.join("merged-reference");
    reference(&index, &manifest, &merged_reference);
    let merged_report = check_variants(&index, &manifest, &merged_reference, &merged, None);
    let merged_listings = root.join("merged-listings");
    invoke(
        "distance-bench",
        &[
            "listings",
            "--dir",
            index.to_str().unwrap(),
            "--ordinals",
            listing_selection.to_str().unwrap(),
            "--out",
            merged_listings.to_str().unwrap(),
        ],
        true,
    );
    assert_eq!(
        canonical_members(&fresh_listings),
        canonical_members(&merged_listings)
    );
    for name in ["box", "point", "line"] {
        assert_eq!(
            read(&merged.join(format!("{name}.ids.json"))),
            read(&fresh.join(format!("{name}.ids.json")))
        );
    }
    assert_eq!(merged_report["segments"].as_array().unwrap().len(), 1);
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
    let deleted_listings = root.join("deleted-listings");
    invoke(
        "distance-bench",
        &[
            "listings",
            "--dir",
            index.to_str().unwrap(),
            "--ordinals",
            listing_selection.to_str().unwrap(),
            "--out",
            deleted_listings.to_str().unwrap(),
        ],
        false,
    );
    assert!(!deleted_listings.exists());
    let deleted = root.join("deleted-run");
    let deleted_reference = root.join("deleted-reference");
    reference(&index, &manifest, &deleted_reference);
    let deleted_report = check_variants(&index, &manifest, &deleted_reference, &deleted, None);
    assert_eq!(
        read(&deleted.join("box.ids.json")),
        json!([1, 8, 9, 10, 11, 12, 14])
    );
    check_segments(&index, &manifest, &deleted_reference, "none");
    assert_eq!(
        deleted_report["results"][0]["repetitions"][0]["deleted_hits_removed"],
        1
    );
    let filtered = root.join("deleted-live");
    let filtered_report = check_variants(
        &index,
        &manifest,
        &deleted_reference,
        &filtered,
        Some("live"),
    );
    check_segments(&index, &manifest, &deleted_reference, "live");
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
    run(&index, &manifest, &failed, None, &[], false);
    assert!(!failed.exists());
    bad = specification.clone();
    bad["queries"][0]["radians_bits"] = json!("7ff0000000000000");
    write(&manifest, &bad);
    run(
        &index,
        &manifest,
        &root.join("bad-distance"),
        None,
        &[],
        false,
    );
    write(&manifest, &specification);
    run(&index, &manifest, &fresh, None, &[], false);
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
    run(&plane, &manifest, &plane_run, None, &[], false);
    assert!(!plane_run.exists());
}

#[test]
fn test_reference_failure_identifies_source_without_completion() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let source = root.join("source.jsonl");
    let near = point(-85.2, 44.7);
    let far = point(90.0, 0.0);
    fs::write(
        &source,
        [near.clone(), far]
            .iter()
            .map(|geometry| json!({"type":"Feature", "geometry":geometry}).to_string() + "\n")
            .collect::<String>(),
    )
    .unwrap();
    let index = root.join("index");
    invoke(
        "ingest",
        &[
            "--input",
            source.to_str().unwrap(),
            "--dir",
            index.to_str().unwrap(),
            "--source-ordinal",
        ],
        true,
    );
    let query = root.join("query.json");
    write(&query, &near);
    let manifest = root.join("queries.json");
    write(
        &manifest,
        &json!({"version":1, "queries":[{
            "name":"point", "geometry":"query.json", "sha256":hash(&query),
            "radians_bits":format!("{:016x}", 0.001f64.to_bits())
        }]}),
    );
    let out = root.join("reference");
    let failed = invoke(
        "distance-bench",
        &[
            "reference",
            "--dir",
            index.to_str().unwrap(),
            "--queries",
            manifest.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
        false,
    );
    assert!(String::from_utf8_lossy(&failed.stderr).contains("source line 2"));
    assert!(!out.join("reference.json").exists());
    assert!(!out.join("point.ids.json").exists());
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

#[test]
fn test_origin_export_uses_whole_cells_and_checks_restrictions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("source.jsonl");
    let feature = json!({"type":"Feature", "properties":{}, "geometry":point(-85.2,44.7)});
    fs::write(&source, (feature.to_string() + "\n").repeat(4)).unwrap();
    let fresh = root.join("fresh");
    invoke(
        "ingest",
        &[
            "--input",
            source.to_str().unwrap(),
            "--dir",
            fresh.to_str().unwrap(),
            "--source-ordinal",
            "--batch-size",
            "1",
        ],
        true,
    );
    let merged = root.join("merged");
    fs::create_dir(&merged).unwrap();
    for entry in fs::read_dir(&fresh).unwrap() {
        let entry = entry.unwrap();
        assert!(entry.path().is_file());
        fs::copy(entry.path(), merged.join(entry.file_name())).unwrap();
    }
    compact(&merged);
    let selection = root.join("ordinals.json");
    write(&selection, &json!([1]));
    let out = root.join("origins");
    let args = [
        "origins",
        "--fresh",
        fresh.to_str().unwrap(),
        "--merged",
        merged.to_str().unwrap(),
        "--ordinals",
        selection.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ];
    invoke("distance-bench", &args, true);
    let report = read(&out.join("origins.json"));
    assert_eq!(report["documents"], 4);
    assert_eq!(report["sha256"], hash(&out.join("origins.jsonl")));
    let rows = json_lines(&out.join("origins.jsonl"));
    assert!(!rows.is_empty());
    for row in &rows {
        assert_eq!(row["classification"], "rewritten");
        let listing = row["listing"].as_array().unwrap();
        assert_eq!(listing.len(), 4);
        assert_eq!(
            listing
                .iter()
                .map(|item| item["source_line"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert!(row["overlapping_fresh_cells"].as_array().unwrap().len() >= 4);
    }
    invoke("distance-bench", &args, false);
    assert_eq!(read(&out.join("origins.json")), report);
    let references = root.join("references");
    let reference_args = [
        "references",
        "--dir",
        merged.to_str().unwrap(),
        "--fresh",
        fresh.to_str().unwrap(),
        "--out",
        references.to_str().unwrap(),
    ];
    invoke("distance-bench", &reference_args, true);
    let distribution = read(&references.join("references.json"));
    let member_rows = json_lines(&references.join("members.jsonl"));
    assert_eq!(distribution["members"], 4);
    assert_eq!(distribution["unlisted_nonempty_members"]["expected"], 0);
    assert_eq!(distribution["unlisted_nonempty_members"]["rows"], 0);
    assert_eq!(
        distribution["unlisted_nonempty_members"]["sha256"],
        hash(&references.join("unlisted-nonempty-members.jsonl"))
    );
    assert!(fs::read(references.join("unlisted-nonempty-members.jsonl"))
        .unwrap()
        .is_empty());
    assert_eq!(
        distribution["member_rows"]["sha256"],
        hash(&references.join("members.jsonl"))
    );
    assert_eq!(distribution["storage"]["section_lengths_checked"], true);
    assert_eq!(
        distribution["fresh"]["sections"].as_array().unwrap().len(),
        4
    );
    assert_eq!(
        distribution["summary"]["counts"]["references"],
        4 * rows.len()
    );
    assert_eq!(member_rows.len(), 4);
    let mut source_lines: Vec<_> = member_rows
        .iter()
        .map(|r| r["source_line"].as_u64().unwrap())
        .collect();
    source_lines.sort_unstable();
    assert_eq!(source_lines, [1, 2, 3, 4]);
    for member in member_rows {
        assert_eq!(member["member_in_value"], 0);
        assert_eq!(member["kind"], "Point");
        assert_eq!(member["complete_edges"], 1);
        assert_eq!(member["counts"]["references"], rows.len());
        assert_eq!(member["derived_listing_and_docid_bytes"], 17 * rows.len());
    }
    for entry in distribution["concentration"].as_array().unwrap() {
        assert_eq!(entry["members_included"], 4);
        assert_eq!(entry["share"], 1.0);
    }
    let presence = root.join("presence");
    let reference_report = references.join("references.json");
    let presence_args = [
        "edge-presence",
        "--fresh",
        fresh.to_str().unwrap(),
        "--merged",
        merged.to_str().unwrap(),
        "--references",
        reference_report.to_str().unwrap(),
        "--out",
        presence.to_str().unwrap(),
    ];
    invoke("distance-bench", &presence_args, true);
    let presence_report = read(&presence.join("presence.json"));
    assert_eq!(presence_report["pass"], true);
    assert_eq!(
        presence_report["references"]["sha256"],
        hash(&reference_report)
    );
    for result in presence_report["results"].as_array().unwrap() {
        assert_eq!(result["counts"]["real_edges"], 4);
        assert_eq!(result["counts"]["vertices"], 4);
        assert_eq!(result["counts"]["missing_real_edges"], 0);
        assert_eq!(result["counts"]["invalid_listing_occurrences"], 0);
        assert_eq!(result["every_real_member_edge_is_listed"], true);
        assert_eq!(result["every_listed_index_is_a_real_member_edge"], true);
        for key in ["missing_edges", "invalid_occurrences"] {
            let file = presence.join(result[key]["file"].as_str().unwrap());
            assert_eq!(result[key]["sha256"], hash(&file));
            assert!(fs::read(file).unwrap().is_empty());
        }
    }
    invoke("distance-bench", &presence_args, false);
    let wrong_reference = root.join("wrong-reference.json");
    let mut wrong = distribution.clone();
    wrong["summary"]["counts"]["edge_occurrences"] = json!(999);
    write(&wrong_reference, &wrong);
    let failed_presence = root.join("failed-presence");
    let rejected = invoke(
        "distance-bench",
        &[
            "edge-presence",
            "--fresh",
            fresh.to_str().unwrap(),
            "--merged",
            merged.to_str().unwrap(),
            "--references",
            wrong_reference.to_str().unwrap(),
            "--out",
            failed_presence.to_str().unwrap(),
        ],
        false,
    );
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("totals differ"));
    assert!(!failed_presence.join("presence.json").exists());
    invoke("distance-bench", &reference_args, false);
    assert_eq!(read(&references.join("references.json")), distribution);
    let invalid_references = root.join("invalid-references");
    let rejected = invoke(
        "distance-bench",
        &[
            "references",
            "--dir",
            fresh.to_str().unwrap(),
            "--fresh",
            fresh.to_str().unwrap(),
            "--out",
            invalid_references.to_str().unwrap(),
        ],
        false,
    );
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("one final segment"));
    assert!(!invalid_references.exists());
    let identity = root.join("identity");
    invoke(
        "distance-bench",
        &[
            "origins",
            "--fresh",
            merged.to_str().unwrap(),
            "--merged",
            merged.to_str().unwrap(),
            "--ordinals",
            selection.to_str().unwrap(),
            "--out",
            identity.to_str().unwrap(),
        ],
        true,
    );
    assert!(json_lines(&identity.join("origins.jsonl"))
        .iter()
        .all(|row| row["classification"] == "source_disjoint"));

    let invalid = root.join("invalid");
    let result = invoke(
        "distance-bench",
        &[
            "origins",
            "--fresh",
            merged.to_str().unwrap(),
            "--merged",
            fresh.to_str().unwrap(),
            "--ordinals",
            selection.to_str().unwrap(),
            "--out",
            invalid.to_str().unwrap(),
        ],
        false,
    );
    assert!(String::from_utf8_lossy(&result.stderr).contains("one final segment"));
    assert!(!invalid.exists());

    let multi = root.join("multi");
    fs::create_dir(&multi).unwrap();
    let schema = riffle::open_index(&merged).unwrap().schema();
    let index = riffle::create_index(&multi, schema.clone()).unwrap();
    let mut writer = index
        .writer_with_num_threads::<tantivy::TantivyDocument>(1, 15_000_000)
        .unwrap();
    let mut document = tantivy::TantivyDocument::new();
    document.add_u64(schema.get_field("source_line").unwrap(), 1);
    let geometry = serde_json::to_vec(&point(-85.2, 44.7)).unwrap();
    document.add_custom(schema.get_field("geometry").unwrap(), &geometry);
    document.add_custom(schema.get_field("geometry").unwrap(), &geometry);
    writer.add_document(document).unwrap();
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    fs::copy(
        merged.join("source-ingest.json"),
        multi.join("source-ingest.json"),
    )
    .unwrap();
    let multi_out = root.join("multi-out");
    let result = invoke(
        "distance-bench",
        &[
            "origins",
            "--fresh",
            multi.to_str().unwrap(),
            "--merged",
            multi.to_str().unwrap(),
            "--ordinals",
            selection.to_str().unwrap(),
            "--out",
            multi_out.to_str().unwrap(),
        ],
        false,
    );
    assert!(String::from_utf8_lossy(&result.stderr).contains("exactly one geometry value"));
    assert!(!multi_out.exists());
    let rejected = invoke(
        "distance-bench",
        &[
            "references",
            "--dir",
            multi.to_str().unwrap(),
            "--fresh",
            multi.to_str().unwrap(),
            "--out",
            multi_out.to_str().unwrap(),
        ],
        false,
    );
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("exactly one geometry value"));
    assert!(!multi_out.exists());

    let index = riffle::open_index(&merged).unwrap();
    let mut writer = index
        .writer_with_num_threads::<tantivy::TantivyDocument>(1, 15_000_000)
        .unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let field = index.schema().get_field("source_line").unwrap();
    writer.delete_term(Term::from_field_u64(field, 2));
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    let deleted = root.join("deleted-origins");
    let result = invoke(
        "distance-bench",
        &[
            "origins",
            "--fresh",
            fresh.to_str().unwrap(),
            "--merged",
            merged.to_str().unwrap(),
            "--ordinals",
            selection.to_str().unwrap(),
            "--out",
            deleted.to_str().unwrap(),
        ],
        false,
    );
    assert!(String::from_utf8_lossy(&result.stderr).contains("no deleted documents"));
    assert!(!deleted.exists());
    let rejected = invoke(
        "distance-bench",
        &[
            "references",
            "--dir",
            merged.to_str().unwrap(),
            "--fresh",
            fresh.to_str().unwrap(),
            "--out",
            deleted.to_str().unwrap(),
        ],
        false,
    );
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("no deleted documents"));
    assert!(!deleted.exists());
}
