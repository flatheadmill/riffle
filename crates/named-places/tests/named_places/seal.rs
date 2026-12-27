use clap::Parser;
use tantivy::indexer::NoMergePolicy;
use tantivy::IndexWriter;

use super::*;

// Run the same driver in a subprocess with test-only process-exit hooks. The
// production CLI has no fault controls. Both use the real search executable.
#[allow(dead_code)]
#[path = "../../src/merge.rs"]
mod driver;

fn rounds(dir: &Path) -> Vec<Value> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("merge-round-")
        })
        .map(|p| read(&p))
        .collect();
    entries.sort_by_key(|row| std::cmp::Reverse(row["input_segments"].as_u64().unwrap()));
    entries
}

fn fixture(root: &Path) -> std::path::PathBuf {
    let dir = root.join("index");
    stage(root, REPLAY);
    assert_eq!(
        records(build(&dir, &["--batch-size", "1"]))[0]["segments"],
        5
    );
    dir
}

fn merge(dir: &Path, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_merge"))
        .arg("--dir")
        .arg(dir)
        .args(options)
        .output()
        .unwrap()
}

#[test]
fn interrupted_publication() {
    if let Some(dir) = std::env::var_os("RIFFLE_TEST_MERGE_DIR") {
        let args = driver::Args::parse_from(["merge", "--dir", dir.to_str().unwrap()]);
        driver::run(args, Path::new(env!("CARGO_BIN_EXE_named-places"))).unwrap();
        return;
    }
    let root = TempDir::new().unwrap();
    let dir = fixture(root.path());
    let meta = dir.join("meta.json");
    let before = dir.join("pre-merge.json");
    let end = dir.join("merge-complete.json");
    let original = read(&meta);
    let hits = witnesses(&dir);
    let stop = |at: &str| {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "seal::interrupted_publication", "--nocapture"])
            .env("RIFFLE_TEST_MERGE_DIR", &dir)
            .env("RIFFLE_TEST_MERGE_STOP", at)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(86), "{out:?}");
        assert!(rounds(&dir).is_empty());
        assert!(!end.exists());
        read(&meta)
    };

    assert_eq!(stop("before-seal"), original);
    let evidence = fs::read(&before).unwrap();
    let sealed = stop("after-seal");
    let state = checkpoint(&sealed);
    assert_eq!(state["phase"], "sealed_for_merge");
    assert_eq!(
        state["before_sha256"],
        format!("{:x}", Sha256::digest(&evidence))
    );
    assert_eq!(state["eof_payload"], original["payload"]);
    // Tantivy may reorder equal-sized segments in the metadata-only commit.
    let inventory = |meta: &Value| {
        let mut rows = meta["segments"].as_array().unwrap().clone();
        rows.sort_by_key(|row| row["segment_id"].to_string());
        rows
    };
    assert_eq!(inventory(&sealed), inventory(&original));
    assert_eq!(fs::read(&before).unwrap(), evidence);
    // Even the real merge CLI cannot continue a generation sealed by
    // our differently compiled test driver.
    failure(merge(&dir, &[]), "seal mismatch");
    assert_eq!(read(&meta), sealed);
    let partial = stop("after-group");
    assert_eq!(partial["segments"].as_array().unwrap().len(), 4);
    assert_eq!(partial["payload"], sealed["payload"]);
    assert_eq!(witnesses(&dir), hits);

    let args = driver::Args::parse_from(["merge", "--dir", dir.to_str().unwrap()]);
    driver::run(args, Path::new(env!("CARGO_BIN_EXE_named-places"))).unwrap();
    let observations = rounds(&dir);
    assert_eq!(observations.len(), 2);
    // No invented 5 -> 4 record for the interrupted round.
    assert_eq!(observations[0]["input_segments"], 4);
    assert_eq!(observations[0]["output_segments"], 2);
    assert_eq!(
        observations[0]["output_sha256"],
        observations[1]["input_sha256"]
    );
    assert_eq!(observations[1]["output_segments"], 1);
    let endpoint = read(&end);
    assert_eq!(
        observations[1]["output_sha256"],
        endpoint["final_segments_sha256"]
    );
    assert_eq!(observations[0]["seal_sha256"], endpoint["seal_sha256"]);
    assert_eq!(read(&meta)["payload"], sealed["payload"]);
    assert_eq!(fs::read(&before).unwrap(), evidence);
    assert_eq!(endpoint["answers"], read(&before)["answers"]);
    assert_eq!(witnesses(&dir), hits);
}

#[test]
fn evidence_is_not_rebaselined_or_overwritten() {
    let root = TempDir::new().unwrap();
    let dir = fixture(root.path());
    let meta = dir.join("meta.json");
    let before = dir.join("pre-merge.json");
    let end = dir.join("merge-complete.json");
    let original = read(&meta);
    fs::write(&before, b"{").unwrap();
    failure(merge(&dir, &[]), "conflicting evidence");
    assert_eq!(fs::read(&before).unwrap(), b"{");
    assert_eq!(read(&meta), original);
    fs::remove_file(&before).unwrap();
    records(merge(&dir, &["--rounds", "0"]));
    let sealed = read(&meta);
    failure(merge(&dir, &["--segments", "3"]), "seal mismatch");
    assert!(!build(&dir, &["--resume", "--batch-size", "1"])
        .status
        .success());
    assert_eq!(read(&meta), sealed);
    records(merge(&dir, &["--rounds", "1"]));
    assert_eq!(rounds(&dir).len(), 1);
    let current = read(&meta);
    assert_eq!(current["segments"].as_array().unwrap().len(), 2);
    assert_eq!(current["payload"], sealed["payload"]);
    for path in [
        &before,
        &dir.join("corpus-ingest.json"),
        &dir.join("batches.jsonl"),
    ] {
        let good = fs::read(path).unwrap();
        fs::remove_file(path).unwrap();
        assert!(!merge(&dir, &[]).status.success());
        assert!(!path.exists());
        for contents in ["{", "{}"] {
            fs::write(path, contents).unwrap();
            assert!(!merge(&dir, &[]).status.success());
            assert_eq!(fs::read_to_string(path).unwrap(), contents);
        }
        assert_eq!(read(&meta), current);
        assert!(!end.exists());
        fs::write(path, good).unwrap();
    }
    records(merge(&dir, &[]));
    assert_eq!(read(&meta)["payload"], sealed["payload"]);
    let complete = fs::read(&end).unwrap();
    fs::remove_file(&end).unwrap();
    records(merge(&dir, &[]));
    assert_eq!(fs::read(&end).unwrap(), complete);
    fs::write(&end, b"{}").unwrap();
    failure(merge(&dir, &[]), "conflicting evidence");
    assert_eq!(fs::read(&end).unwrap(), b"{}");
}

#[test]
fn eof_cannot_adopt_an_already_compacted_layout() {
    let root = TempDir::new().unwrap();
    let dir = fixture(root.path());
    let old = read(&dir.join("meta.json"));
    {
        let index = riffle::open_index(&dir).unwrap();
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        writer.set_merge_policy(Box::new(NoMergePolicy));
        let ids = index.searchable_segment_ids().unwrap();
        writer.merge(&ids[..2]).wait().unwrap();
        writer.wait_merging_threads().unwrap();
    }
    let current = read(&dir.join("meta.json"));
    assert_eq!(current["payload"], old["payload"]);
    assert_ne!(current["segments"], old["segments"]);
    failure(merge(&dir, &[]), "original segment set changed");
    assert!(!dir.join("pre-merge.json").exists());
    assert_eq!(read(&dir.join("meta.json")), current);
}

#[test]
fn different_reopened_reply_never_gets_an_endpoint() {
    let root = TempDir::new().unwrap();
    let dir = fixture(root.path());
    records(merge(&dir, &["--rounds", "0"]));
    let before = dir.join("pre-merge.json");
    let meta = dir.join("meta.json");
    let mut generation = read(&meta);
    // Model a generation with a different *sealed* reply. Updating its digest
    // deliberately gets past the integrity guard to exercise the actual comparison.
    let mut evidence = read(&before);
    evidence["answers"][0]["stdout"] = json!("4\n");
    let bytes = serde_json::to_vec_pretty(&evidence).unwrap();
    let mut seal = checkpoint(&generation);
    seal["before_sha256"] = json!(format!("{:x}", Sha256::digest(&bytes)));
    generation["payload"] = json!(format!("riffle.named-places/1:{seal}"));
    fs::write(&meta, generation.to_string()).unwrap();
    fs::write(&before, &bytes).unwrap();
    for _ in 0..2 {
        failure(merge(&dir, &[]), "reopened answers differ");
        assert_eq!(read(&meta)["segments"].as_array().unwrap().len(), 1);
        assert!(!dir.join("merge-complete.json").exists());
        assert_eq!(fs::read(&before).unwrap(), bytes);
    }
}

#[test]
#[ignore = "requires RIFFLE_MI_INDEX pointing at a compacted Michigan build with merge evidence"]
fn michigan_profile() {
    let dir = std::path::PathBuf::from(std::env::var_os("RIFFLE_MI_INDEX").unwrap());
    let receipt = read(&dir.join("corpus-ingest.json"));
    let manifest = &receipt["conversion"];
    let profile = driver::profile::Profile::new(manifest).unwrap();
    let spec = serde_json::to_value(&profile).unwrap();
    assert_eq!(spec["name"], "michigan-251010");
    let before = read(&dir.join("pre-merge.json"));
    for (i, probe) in spec["probes"].as_array().unwrap().iter().enumerate() {
        assert_eq!(probe["args"], before["profile"]["probes"][i]["args"]);
    }
    let replies = profile
        .run(
            Path::new(env!("CARGO_BIN_EXE_named-places")),
            &dir,
            manifest["dataset"].as_str().unwrap(),
        )
        .unwrap();
    assert_eq!(replies.as_array().unwrap().len(), 8);
    assert_eq!(replies, before["answers"]);
    assert_eq!(replies, read(&dir.join("merge-complete.json"))["answers"]);
}
