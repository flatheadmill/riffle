use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

// Run the same merge driver in a subprocess with test-only process-exit
// hooks. Both the driver and the production CLI use the real search binary.
#[allow(dead_code)]
#[path = "../src/merge.rs"]
mod driver;
use driver::declaration;

fn run(dir: &Path, command: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_named-places"))
        .arg(command)
        .arg("--dir")
        .arg(dir)
        .args(args)
        .output()
        .unwrap()
}

fn records(out: Output) -> Vec<Value> {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn failure(out: Output, message: &str) {
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains(message), "{error}");
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn checkpoint(meta: &Value) -> Value {
    serde_json::from_str(
        meta["payload"]
            .as_str()
            .unwrap()
            .strip_prefix("riffle.named-places/1:")
            .unwrap(),
    )
    .unwrap()
}

fn search(dir: &Path, query: &str, args: &[&str]) -> Vec<Value> {
    let mut options = vec!["--query", query];
    options.extend_from_slice(args);
    let mut rows = records(run(dir, "search", &options));
    let header = rows.remove(0);
    assert_eq!(header["returned"], rows.len());
    rows
}

fn compact(dir: &Path) {
    let out = Command::new(env!("CARGO_BIN_EXE_merge"))
        .arg("--dir")
        .arg(dir)
        .args(["--target", "1", "--segments", "4"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let index = riffle::consumer::inspect(dir).unwrap();
    let (schema, _) = index
        .select([declaration::v1().unwrap(), declaration::v2().unwrap()])
        .unwrap();
    let snapshot = index.snapshot(&schema).unwrap();
    assert_eq!(snapshot.segments().len(), 1);
}

fn stage(input: &Path, lines: &str) {
    let stream: String = lines.lines().map(|s| format!("\x1e{s}\n")).collect();
    let hash = format!("{:x}", Sha256::digest(&stream));
    let source = "0".repeat(64);
    let manifest = json!({
        "policy":"osm-shape-v1", "dataset":format!("osm:osm-shape-v1:{source}:{hash}"),
        "source_sha256":source, "files":{"features.geojsonseq":hash},
        "counts":{"admitted":lines.lines().count()}
    });
    fs::write(input.join("manifest.json"), manifest.to_string()).unwrap();
    fs::write(input.join("features.geojsonseq"), stream).unwrap();
}

fn build(dir: &Path, args: &[&str]) -> Output {
    let mut options = vec!["--input", dir.parent().unwrap().to_str().unwrap()];
    options.extend_from_slice(args);
    run(dir, "build", &options)
}

// Five witnesses from south-dakota-251010, not a general-purpose sample.
// © OpenStreetMap contributors (ODbL), via Geofabrik; see docs/named-places.md.
const REPLAY: &str = include_str!("fixtures/riverside.jsonl");
const PARKS: &str = "shape:polygon AND tags.leisure:park";
const JAMES: &str = r#"shape:polygon AND tags.leisure:park AND name:"Riverside Park" AND geometry:$within(200ft, $query(shape:line AND tags.waterway:river AND name:"James River"))"#;
const FUZZY: &[&str] = &["--fuzzy", "Riversdie Park"];
const CROSS: &str = "representation_id:w219666055 AND geometry:$intersects(-98.19865 44.36055, -98.19840 44.36055, -98.19840 44.36065, -98.19865 44.36065)";
const TOUCH: &str = "representation_id:w219666055 AND geometry:$intersects(-98.199 44.3608167, -98.1986432 44.3608167, -98.1986432 44.361, -98.199 44.361)";

fn witnesses(dir: &Path) -> Vec<Value> {
    let mut parks = search(dir, PARKS, FUZZY);
    assert_eq!(parks.len(), 2);
    assert_eq!(parks[0]["source_id"], "osm:w478351634");
    assert_eq!(parks[1]["source_id"], "osm:w570064954");
    let james = search(dir, JAMES, &[]);
    assert_eq!(james.len(), 1);
    assert_eq!(james[0]["representation_id"], "a1140129908");
    assert_eq!(
        james,
        search(dir, r#"tags.gnis\:feature_id:"1257409""#, &[])
    );
    assert_eq!(james, search(dir, &JAMES.replace("200ft", "90ft"), &[]));
    assert!(search(dir, &JAMES.replace("200ft", "80ft"), &[]).is_empty());
    let eligible = JAMES.replace(r#"name:"Riverside Park" AND "#, "");
    let fuzzy = search(
        dir,
        &eligible,
        &["--fuzzy", "Riversdie Park", "--max-candidates", "1"],
    );
    assert_eq!(fuzzy, vec![parks[1].clone()]);
    // The first edge crosses the narrow strip with both endpoints outside.
    // Only the first vertex contacts the second rectangle, at its SE corner.
    let line = search(dir, CROSS, &[]);
    assert_eq!(line.len(), 1);
    assert_eq!(line, search(dir, TOUCH, &[]));
    assert!(search(dir, &TOUCH.replace("44.3608167", "44.360817"), &[]).is_empty());
    let town = search(
        dir,
        "tags.place:town AND geometry:$intersects(-103 42.7, -102 42.7, -102 43.3, -103 43.3)",
        &["--fuzzy", "Pine Rigde"],
    );
    assert_eq!(town[0]["name"], "Pine Ridge");
    assert_eq!(town[0]["tags"]["name:lkt"], "Wazíbló");
    assert_eq!(town[0]["match"]["edits"], 1);
    parks.extend(james);
    parks.extend(line);
    parks.extend(town);
    parks
}

#[test]
fn replay_reopens_and_compacts_without_changing_stored_hits() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    stage(root.path(), REPLAY);
    let totals = records(build(&dir, &["--batch-size", "2"]));
    assert_eq!(totals[0]["committed"], 5);
    assert_eq!(totals[0]["segments"], 3);
    failure(
        run(
            &dir,
            "search",
            &[
                "--query",
                PARKS,
                "--fuzzy",
                "Riversdie Park",
                "--max-candidates",
                "1",
            ],
        ),
        "2 candidates",
    );
    let original = witnesses(&dir);
    names::riverside(&dir, original.last().unwrap());
    compact(&dir);
    assert_eq!(original, witnesses(&dir));
    names::riverside(&dir, original.last().unwrap());
    let profile = read(&dir.join("pre-merge.json"));
    let answers = profile["answers"].as_array().unwrap();
    assert_eq!(answers.last().unwrap()["stdout"], "1\n");
    let sample = answers[answers.len() - 2]["stdout"].as_str().unwrap();
    let hit: Value = serde_json::from_str(sample.lines().nth(1).unwrap()).unwrap();
    assert_eq!(hit["source_id"], "osm:n30049581");
    assert_eq!(
        profile["profile"]["schema_sha256"],
        declaration::v2()
            .unwrap()
            .0
            .identity()
            .unwrap()
            .schema_sha256
    );
}

// Deliberately leave the application namespace on a disposable index.
// This is not a new ingest checkpoint and cannot be resumed or sealed.
const DETACHED: &str = "disposable-delete-test";

fn delete(dir: &Path, source: &str) {
    let (schema, _) = riffle::consumer::inspect(dir)
        .unwrap()
        .select([declaration::v1().unwrap(), declaration::v2().unwrap()])
        .unwrap();
    let mut writer = schema.open_writer(dir, 15_000_000).unwrap();
    writer.delete(source).unwrap();
    writer.prepare(DETACHED).unwrap().publish().unwrap();
    writer.finish().unwrap();
}

fn remove_witnesses(dir: &Path, river_count: usize) {
    let original = search(dir, JAMES, &[]);
    assert_eq!(original.len(), 1);
    delete(dir, "osm:w324923313");
    fuzzy_language::remaining_witnesses(dir, river_count - 1, 1);
    assert_eq!(original, search(dir, JAMES, &[]));
    assert!(search(dir, &JAMES.replace("200ft", "90ft"), &[]).is_empty());
    compact(dir);
    assert_eq!(original, search(dir, JAMES, &[]));
    delete(dir, "osm:w219666055");
    fuzzy_language::remaining_witnesses(dir, river_count - 2, 0);
    assert!(search(dir, JAMES, &[]).is_empty());
    assert_eq!(original, search(dir, "representation_id:a1140129908", &[]));
}

#[test]
fn deletion_requires_both_witnesses() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    stage(root.path(), REPLAY);
    records(build(&dir, &["--batch-size", "2"]));
    remove_witnesses(&dir, 2);
}

fn point(id: u64, tags: Value) -> String {
    json!({
        "type":"Feature", "id":format!("n{id}"), "properties":tags,
        "source":{"entity":format!("n{id}"),"ordinal":id,"export_ordinal":id,"decision":"node"},
        "geometry":{"type":"Point","coordinates":[0,0]}
    })
    .to_string()
}

#[test]
fn exact_strings_aliases_and_byte_limits() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    let tags = json!({
        "type":"commercial","id":"002","name":"North Market","name:fr":"Île Verte",
        "alt_name":"South Street","name:etymology:wikidata":"Q555","name:signed":"yes",
        "ref":" I 90; US 14 ;; I 90 ", "population":"0010","admin_level":"+4",
        "x.y":"Case","literal":"true","start_date":"2020-04-30T00:00:00Z"
    });
    let first = point(1, tags.clone());
    let cap = first.len() + 2;
    stage(
        root.path(),
        &format!("{}\n{}", first, point(2, json!({"population":"1,234"}))),
    );
    let result = records(build(&dir, &["--batch-bytes", &cap.to_string()]));
    assert_eq!(
        result[0]["promotion_failures"],
        json!({"admin_level":1,"population":1})
    );
    assert_eq!(result[0]["labeled"], 1);
    let log = fs::read_to_string(dir.join("batches.jsonl")).unwrap();
    assert_eq!(log.lines().count(), 2);
    let batch: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert_eq!(batch["bytes"], cap);
    let query = r#"tags.x\.y:"Case" AND tags.id:"002" AND tags.literal:"true" AND tags.start_date:"2020-04-30T00:00:00Z" AND tags.population:"0010" AND population:>9 AND route_ref:"I 90" AND label:"South Street""#;
    let original = search(&dir, query, &[]);
    assert_eq!(original.len(), 1);
    assert_eq!(original[0]["tags"], tags);
    assert_eq!(original[0]["route_ref"], json!(["I 90", "US 14"]));
    assert_eq!(original[0]["admin_level"], Value::Null);
    assert_eq!(original[0]["population"], 10);
    assert_eq!(original[0]["source_type"], "node");
    assert_eq!(
        search(&dir, "tags.population:\"1,234\"", &[])[0]["source_id"],
        "osm:n2"
    );
    assert!(search(
        &dir,
        r#"tags.x.y:"Case" OR tags.x\.y:"case" OR tags.ref:"I 90" OR label:Q555 OR label:yes"#,
        &[]
    )
    .is_empty());
    assert!(search(&dir, "*", &["--fuzzy", "North Street"]).is_empty());
    let alias = search(&dir, "*", &["--fuzzy", "Ile Verte"]);
    assert_eq!(alias[0]["match"]["label"], "Île Verte");
    assert_eq!(alias[0]["match"]["folded"], true);
    assert!(alias[0]["labels"]
        .as_array()
        .unwrap()
        .contains(&json!({"value":"Île Verte","language":"fr","key":"name:fr"})));
    compact(&dir);
    assert_eq!(original, search(&dir, query, &[]));
    assert_eq!(alias, search(&dir, "*", &["--fuzzy", "Ile Verte"]));
}

#[test]
fn invalid_inputs_never_publish_a_receipt() {
    let root = TempDir::new().unwrap();
    let line = point(1, json!({"name":"Test"}));
    stage(root.path(), &format!("{line}\n{line}"));
    let dir = root.path().join("duplicate");
    failure(
        build(&dir, &["--batch-size", "1"]),
        "duplicate or out-of-order",
    );
    failure(run(&dir, "search", &[]), "missing completed corpus");
    stage(root.path(), &line);
    failure(
        build(&root.path().join("large"), &["--batch-bytes", "12"]),
        "exceeds batch byte limit",
    );
    let path = root.path().join("features.geojsonseq");
    fs::write(&path, format!("{line}\n")).unwrap();
    failure(build(&root.path().join("framing"), &[]), "framing");
    fs::write(&path, format!("\x1e{line} \n")).unwrap();
    failure(
        build(&root.path().join("changed"), &[]),
        "digest or count mismatch",
    );
}

// Exercise the same live-doc checks on a disposable copy of the complete
// index. Never open the retained directory for writing, even on failure.
#[test]
#[ignore = "requires RIFFLE_SD_INDEX pointing at the retained South Dakota index"]
fn statewide_witness_deletion() {
    let path = std::path::PathBuf::from(std::env::var_os("RIFFLE_SD_INDEX").unwrap());
    let root = TempDir::new_in(path.parent().unwrap()).unwrap();
    for entry in fs::read_dir(&path).unwrap() {
        let entry = entry.unwrap();
        assert!(entry.file_type().unwrap().is_file());
        fs::copy(entry.path(), root.path().join(entry.file_name())).unwrap();
    }
    remove_witnesses(root.path(), 45);
}

#[path = "named_places/fuzzy.rs"]
mod fuzzy_language;

#[path = "named_places/names.rs"]
mod names;

#[path = "named_places/read.rs"]
mod reads;

#[path = "named_places/resume.rs"]
mod resume;

#[path = "named_places/seal.rs"]
mod seal;
