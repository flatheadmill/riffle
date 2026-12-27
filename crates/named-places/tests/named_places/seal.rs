use clap::Parser;
use riffle::consumer::{inspect, Declaration, Maintenance};

use super::*;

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
fn historical_profiles_are_unchanged_and_v2_appends_a_same_row_probe() {
    for (source, admitted, lines, points, polygons, v1, v2) in [
        (
            "f108a6f65c5162016e58c10e494f990753a4e53ad00442facbeb86d9df5272e5",
            1_225_614,
            264_403,
            722_003,
            239_208,
            "60cd9f959a8edd15ce38dd26aa464e8072bda6f793b13521dc17ea523c3d1658",
            "7debae26655835853cabcdcd3150ce293d632323afb06986bfd4ec7bbb58f4fc",
        ),
        (
            "e87f626315abd5218113af495838480aeb74af03566c3d6969036506858686e8",
            191_930_881,
            58_818_225,
            42_212_969,
            90_899_687,
            "c5ebf7ad82f97b9dad0a177d15059699173e7c33b1bb9568e9dd663180db6c70",
            "eadbd942c5f27dda5d17256536d95d221cc71dd48093238484a05fbde2371368",
        ),
    ] {
        let manifest = json!({"source_sha256":source, "counts":{"admitted":admitted},
            "shapes":{"line":lines, "point":points, "polygon":polygons}});
        let mut profile = driver::profile::Profile::new(&manifest).unwrap();
        let mut expected = json!(profile);
        assert_eq!(format!("{:x}", Sha256::digest(expected.to_string())), v1);
        let schema = declaration::v2()
            .unwrap()
            .0
            .identity()
            .unwrap()
            .schema_sha256;
        profile.bind_names(&schema);
        expected["schema_sha256"] = json!(schema);
        let query = r#"names:$exists(language:lkt AND value:"Wazíbló")"#;
        expected["probes"].as_array_mut().unwrap().extend([
            json!({"args":["search","--dir",".","--query",query],"expect":"sample"}),
            json!({"args":["search","--dir",".","--query",query,"--count"],"expect":"sample_count"}),
        ]);
        assert_eq!(json!(profile), expected);
        assert_eq!(format!("{:x}", Sha256::digest(expected.to_string())), v2);
    }
}

#[test]
fn generic_noop_is_lock_free_and_groups_are_reported_in_submission_order() {
    let root = TempDir::new().unwrap();
    let dir = root.path();
    let mut b = Declaration::builder();
    b.labels("key", "title", "terms", "folded").unwrap();
    let declaration = b.build().unwrap();
    let mut writer = declaration.create_writer(dir, 15_000_000).unwrap();
    for id in ["a", "b", "c", "d", "e"] {
        writer.add(declaration.record(id).unwrap()).unwrap();
        writer.prepare("other payload").unwrap().publish().unwrap();
    }
    let before = fs::read(dir.join("meta.json")).unwrap();
    let noop = merge(dir, &["--target", "5"]);
    assert!(noop.status.success());
    assert!(noop.stdout.is_empty());
    assert_eq!(noop.stderr, b"5 segments\n");
    failure(merge(dir, &["--rounds", "0"]), "lock");
    assert_eq!(fs::read(dir.join("meta.json")).unwrap(), before);
    let input = writer.generation().unwrap().segments;
    writer.finish().unwrap();

    let out = merge(dir, &["--rounds", "1", "--threads", "2"]);
    assert!(out.status.success(), "{out:?}");
    let m = Maintenance::open(dir, 1).unwrap();
    let generation = m.generation().unwrap();
    let id = |size| {
        &generation
            .segments
            .iter()
            .find(|s| s.live_docs == size)
            .unwrap()
            .id
    };
    let expected = format!(
        "5 segments\nmerging 2 segments: {:?}\nmerging 3 segments: {:?}\n  -> {}\n  -> {}\n2 segments\n",
        &input[..2], &input[2..], id(2), id(3),
    );
    assert_eq!(out.stderr, expected.as_bytes());
    assert_eq!(generation.payload.as_deref(), Some("other payload"));
    m.finish().unwrap();
    records(merge(dir, &[]));
    let index = inspect(dir).unwrap();
    assert_eq!(index.payload(), Some("other payload"));
    assert_eq!(index.segment_count(), 1);
    assert_eq!(index.snapshot(&declaration).unwrap().num_docs(), 5);
    assert!(!dir.join("pre-merge.json").exists());
    assert!(!dir.join("merge-complete.json").exists());
}

#[test]
fn tagged_at_target_still_requires_the_lock_and_verification() {
    let root = TempDir::new().unwrap();
    let dir = fixture(root.path());
    let m = Maintenance::open(&dir, 1).unwrap();
    let before = fs::read(dir.join("meta.json")).unwrap();
    failure(merge(&dir, &["--target", "5"]), "lock");
    assert_eq!(fs::read(dir.join("meta.json")).unwrap(), before);
    assert!(!dir.join("pre-merge.json").exists());
    m.finish().unwrap();
    records(merge(&dir, &["--target", "5"]));
    let endpoint = read(&dir.join("merge-complete.json"));
    assert_eq!(endpoint["final_segments"], 5);
    assert_eq!(
        endpoint["answers"],
        read(&dir.join("pre-merge.json"))["answers"]
    );
    assert!(rounds(&dir).is_empty());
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
    // The engine may reorder equal-sized segments in the metadata-only commit.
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
        let mut writer = Maintenance::open(&dir, 1).unwrap();
        let inventory = writer.generation().unwrap();
        let result = writer
            .submit(&[&inventory.segments[..2]])
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert!(result.is_some());
        writer.finish().unwrap();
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
