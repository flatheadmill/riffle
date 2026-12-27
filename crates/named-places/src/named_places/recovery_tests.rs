use std::fs;
use std::path::Path;
use std::process::Command;

use riffle::consumer::{self, Limits};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::declaration::declare;
use super::{ingest, protocol, search, support};

const REPLAY: &str = include_str!("../../tests/fixtures/riverside.jsonl");
// The long river line (record 3) forces two short byte-boundary batches.
const BYTES: usize = 21_500;

fn stage(root: &Path, records: &[&str]) {
    let bytes: String = records.iter().map(|row| format!("\x1e{row}\n")).collect();
    let sha = support::sha256(bytes.as_bytes());
    let source = "0".repeat(64);
    let manifest = json!({
        "policy":"osm-shape-v1", "dataset":format!("osm:osm-shape-v1:{source}:{sha}"),
        "source_sha256":source, "files":{"features.geojsonseq":sha},
        "counts":{"admitted":records.len()}
    });
    fs::write(root.join("manifest.json"), manifest.to_string()).unwrap();
    fs::write(root.join("features.geojsonseq"), bytes).unwrap();
}

fn snapshot(dir: &Path) -> (String, Vec<u8>, Vec<Value>) {
    let index = consumer::inspect(dir).unwrap();
    let payload = index.payload().unwrap().to_owned();
    let (declaration, fields) = declare().unwrap();
    let snapshot = index.snapshot(&declaration).unwrap();
    let rows = REPLAY.lines().count();
    let limits = Limits {
        limit: rows,
        max_candidates: rows,
        max_results: rows,
    };
    let mut docs: Vec<_> = snapshot
        .search("*", None, limits)
        .unwrap()
        .map(|hit| search::render(&hit.unwrap(), &fields).unwrap())
        .collect();
    docs.sort_by_key(|doc| doc["source_line"].as_u64().unwrap());
    (payload, fs::read(dir.join("batches.jsonl")).unwrap(), docs)
}

#[test]
fn interrupted_publication() {
    if let Some(root) = std::env::var_os("RIFFLE_TEST_CHILD") {
        let root = Path::new(&root);
        ingest::build(root, &root.join("interrupted"), 10, BYTES, false).unwrap();
        panic!("fault point not reached");
    }
    let reference = TempDir::new().unwrap();
    let records: Vec<_> = REPLAY.lines().collect();
    stage(reference.path(), &records);
    let baseline = reference.path().join("baseline");
    ingest::build(reference.path(), &baseline, 10, BYTES, false).unwrap();
    let expected = snapshot(&baseline);
    for (stop, lines) in [
        ("prepared:0", None),
        ("published:0", Some(0)),
        ("document:2", Some(0)),
        ("prepared:2", Some(2)),
        ("published:2", Some(3)),
        ("document:5", Some(3)),
        ("published:3", Some(5)),
        ("ledger:0", Some(5)),
        ("receipt:0", Some(5)),
    ] {
        let root = TempDir::new().unwrap();
        let dir = root.path().join("interrupted");
        stage(root.path(), &records);
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "recovery_tests::interrupted_publication",
                "--nocapture",
            ])
            .env("RIFFLE_TEST_CHILD", root.path())
            .env("RIFFLE_TEST_STOP", stop)
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(86), "{stop}: {child:?}");
        let payload = consumer::inspect(&dir)
            .unwrap()
            .payload()
            .map(str::to_owned);
        assert!(!dir.join(protocol::RECEIPT).exists());
        let Some(lines) = lines else {
            assert!(payload.is_none());
            assert!(ingest::build(root.path(), &dir, 10, BYTES, true).is_err());
            continue;
        };
        let state: Value =
            serde_json::from_str(payload.unwrap().strip_prefix(protocol::PREFIX).unwrap()).unwrap();
        assert_eq!(state["cursor"]["line"], lines, "{stop}");
        let through = records[..lines].iter().map(|s| s.len() + 2).sum::<usize>();
        assert_eq!(state["byte_end"], through, "{stop}");
        fs::write(
            dir.join("batches.jsonl"),
            b"{\"through_line\":999}\n{\"torn",
        )
        .unwrap();
        ingest::build(root.path(), &dir, 10, BYTES, true).unwrap();
        assert_eq!(snapshot(&dir), expected, "{stop}");
    }
}

#[test]
fn a_commit_may_include_multiple_memory_flushes() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    // Distinct postings exhaust the test writer's 15 MB arena before either batch limit.
    let rows: Vec<_> = (1..=30)
        .map(|id| {
            let name = (0..2000)
                .map(|n| format!("word{} ", id * 2000 + n))
                .collect::<String>();
            json!({
            "type":"Feature","id":format!("n{id}"),"properties":{"name":name},
            "source":{"entity":format!("n{id}"),"ordinal":id,"export_ordinal":id,"decision":"node"},
            "geometry":{"type":"Point","coordinates":[0,0]}
        }).to_string()
        })
        .collect();
    stage(
        root.path(),
        &rows.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    for resume in [false, true] {
        ingest::build(root.path(), &dir, 1000, 33_554_432, resume).unwrap();
        let (declaration, _) = declare().unwrap();
        let snapshot = consumer::inspect(&dir)
            .unwrap()
            .snapshot(&declaration)
            .unwrap();
        assert!(snapshot.segments().len() > 1);
        assert_eq!(
            fs::read_to_string(dir.join("batches.jsonl"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}
