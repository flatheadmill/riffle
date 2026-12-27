use super::*;

const LIMITS: &[&str] = &["--batch-size", "2"];
const RESUME: &[&str] = &["--resume", "--batch-size", "2"];

fn merge(dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_merge"))
        .arg("--dir")
        .arg(dir)
        .output()
        .unwrap()
}

// A bad last record prevents the third commit without invalidating the first four rows.
fn partial(root: &Path, dir: &Path) {
    stage(root, REPLAY);
    let stream = root.join("features.geojsonseq");
    let bytes = fs::read(&stream).unwrap();
    let mut changed = bytes.clone();
    changed.insert(bytes.len() - 1, b' ');
    fs::write(&stream, changed).unwrap();
    failure(build(dir, LIMITS), "digest or count mismatch");
    fs::write(stream, bytes).unwrap();
    let saved = checkpoint(&read(&dir.join("meta.json")));
    assert_eq!(saved["phase"], "ingesting");
    assert_eq!(saved["cursor"]["line"], 4);
}

#[test]
fn resume_replays_only_the_committed_prefix_then_recreates_eof_evidence() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let dir = root.join("resumed");
    let clean = root.join("clean");
    partial(root, &dir);
    let meta = dir.join("meta.json");
    let old = fs::read(&meta).unwrap();
    failure(merge(&dir), "ingest is incomplete");
    failure(build(&dir, &["--resume"]), "identity mismatch");
    failure(
        build(
            &dir,
            &["--resume", "--batch-size", "2", "--batch-bytes", "25000"],
        ),
        "identity mismatch",
    );
    let stream = root.join("features.geojsonseq");
    let bytes = fs::read(&stream).unwrap();
    let changed = String::from_utf8(bytes.clone())
        .unwrap()
        .replacen("Pine Ridge", "Pine Rigde", 1);
    fs::write(&stream, changed).unwrap();
    failure(build(&dir, RESUME), "prefix");
    fs::write(stream, bytes).unwrap();
    let log = dir.join("batches.jsonl");
    fs::write(&log, "garbage").unwrap();
    {
        let (schema, _) = declaration::declare().unwrap();
        let _writer = schema.open_writer(&dir, 15_000_000).unwrap();
        failure(build(&dir, RESUME), "lock");
    }
    assert_eq!(fs::read(&meta).unwrap(), old);
    assert_eq!(fs::read(&log).unwrap(), b"garbage");

    records(build(&dir, RESUME));
    records(build(&clean, LIMITS));
    assert_eq!(
        checkpoint(&read(&meta)),
        checkpoint(&read(&clean.join("meta.json")))
    );
    assert_eq!(witnesses(&dir), witnesses(&clean));
    let ledger = fs::read(&log).unwrap();
    assert_eq!(ledger, fs::read(clean.join("batches.jsonl")).unwrap());
    let receipt = dir.join("corpus-ingest.json");
    let complete = fs::read(&receipt).unwrap();
    let eof = fs::read(&meta).unwrap();
    fs::remove_file(&receipt).unwrap();
    fs::write(dir.join("corpus-ingest.json.partial"), b"old temp").unwrap();
    fs::remove_file(&log).unwrap();
    assert!(!merge(&dir).status.success());
    records(build(&dir, RESUME));
    assert_eq!(fs::read(&log).unwrap(), ledger);
    assert_eq!(fs::read(&receipt).unwrap(), complete);
    fs::write(&log, b"torn ledger").unwrap();
    records(build(&dir, RESUME));
    assert_eq!(fs::read(&log).unwrap(), ledger);
    assert_eq!(fs::read(&meta).unwrap(), eof);
    fs::write(&receipt, b"{}").unwrap();
    failure(build(&dir, RESUME), "conflicting");
    assert_eq!(fs::read(&receipt).unwrap(), b"{}");
}

#[test]
fn cursor_is_not_transplantable() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    partial(root.path(), &dir);
    let path = dir.join("meta.json");
    let original = read(&path);
    let identity = &checkpoint(&original)["identity"];
    assert_eq!(
        identity["schema_sha256"],
        "4ae36e4473c5c8c61c4db685ea4dc0ab56b6427539eca93a3ef9163afbab03cd"
    );
    assert_eq!(
        identity["settings"],
        json!({"docstore_blocksize":16384,"docstore_compression":"lz4"})
    );
    assert_eq!(
        identity["spatial"],
        json!({"field_type":"spatial","index":"sphere","extensions":["cells","edges","docids"]})
    );
    let builder = &identity["builder"];
    let hash = |file: &str| format!("{:x}", Sha256::digest(fs::read(file).unwrap()));
    assert_eq!(builder["sha256"], hash(env!("CARGO_BIN_EXE_named-places")));
    let lock = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
    assert_eq!(builder["cargo_lock_sha256"], hash(lock));
    assert_eq!(builder["package_version"], env!("CARGO_PKG_VERSION"));
    assert!(!builder["dependencies"].as_array().unwrap().is_empty());
    assert_eq!(builder["unused_patches"], json!([]));
    for (field, replacement, reason) in [
        (
            "/identity/builder/cargo_lock_sha256",
            json!("different workspace lock"),
            "identity mismatch",
        ),
        (
            "/identity/builder/sha256",
            json!("different executable"),
            "identity mismatch",
        ),
        (
            "/identity/schema_sha256",
            json!("different schema"),
            "identity mismatch",
        ),
        (
            "/identity/spatial/extensions",
            json!(["cells"]),
            "identity mismatch",
        ),
        (
            "/identity/manifest_sha256",
            json!("different manifest"),
            "identity mismatch",
        ),
        ("/cursor/ordinal", json!(99), "stored source boundary"),
        ("/cursor/line", json!(5), "document count mismatch"),
        ("/cursor/labeled", json!(0), "prefix"),
        ("/byte_end", json!(17), "prefix"),
        ("/batches_sha256", json!("damaged ledger"), "prefix"),
    ] {
        let mut meta = original.clone();
        let mut saved = checkpoint(&meta);
        *saved.pointer_mut(field).unwrap() = replacement;
        meta["payload"] = json!(format!("riffle.named-places/1:{saved}"));
        fs::write(&path, meta.to_string()).unwrap();
        failure(build(&dir, RESUME), reason);
        assert_eq!(read(&path), meta);
    }
    let mut meta = original.clone();
    meta["payload"] = json!("riffle.named-places/2:{}");
    fs::write(&path, meta.to_string()).unwrap();
    failure(build(&dir, RESUME), "unsupported");
    failure(merge(&dir), "unknown");
    fs::write(&path, original.to_string()).unwrap();
    // Mutate a live spatial file, not just its claimed identity in the payload.
    let (schema, _) = declaration::declare().unwrap();
    let segments = riffle::consumer::inspect(&dir)
        .unwrap()
        .snapshot(&schema)
        .unwrap()
        .segments();
    let component = dir.join(format!("{}.cells", segments[0].id));
    let good = fs::read(&component).unwrap();
    let mut damaged = good.clone();
    damaged[0] ^= 1;
    fs::write(&component, damaged).unwrap();
    failure(build(&dir, RESUME), "damaged committed index files");
    fs::write(component, good).unwrap();
    records(build(&dir, RESUME));

    // An untagged completed index can be queried and merged, not adopted.
    let mut legacy = read(&path);
    legacy.as_object_mut().unwrap().remove("payload");
    fs::write(&path, legacy.to_string()).unwrap();
    failure(build(&dir, RESUME), "missing or unsupported");
    let before = witnesses(&dir);
    compact(&dir);
    assert_eq!(witnesses(&dir), before);
}

#[test]
fn resume_and_merge_refuse_an_exact_delete_under_a_stale_eof_tag() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    stage(root.path(), REPLAY);
    records(build(&dir, LIMITS));
    let (schema, _) = declaration::declare().unwrap();
    let mut writer = schema.open_writer(&dir, 15_000_000).unwrap();
    let eof = writer.generation().unwrap().payload.unwrap();
    writer.delete("osm:w219666055").unwrap();
    // Deliberately retain the stale application tag on this disposable
    // index. Neither resume nor merge may certify the changed population.
    writer.prepare(&eof).unwrap().publish().unwrap();
    let view = writer.snapshot().unwrap();
    assert_eq!(view.num_docs(), 4);
    assert_eq!(
        view.segments().iter().map(|s| s.deleted_docs).sum::<u32>(),
        1
    );
    writer.finish().unwrap();
    failure(build(&dir, RESUME), "committed document count mismatch");
    failure(merge(&dir), "cannot compact a tagged build with deletes");
    assert!(!dir.join("pre-merge.json").exists());
    assert_eq!(
        riffle::consumer::inspect(&dir).unwrap().payload(),
        Some(eof.as_str())
    );
}
