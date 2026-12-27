use super::*;

const LIMITS: &[&str] = &["--batch-size", "2"];
const RESUME: &[&str] = &["--resume", "--batch-size", "2"];
const V1_SCHEMA: &str = "4ae36e4473c5c8c61c4db685ea4dc0ab56b6427539eca93a3ef9163afbab03cd";
const V2_SCHEMA: &str = "b6d085b9d2f34540fcca3d008688347dc30dffe7d0beb16726e18cc7040d75ed";
const V1_EXTENSIONS: [&str; 3] = ["cells", "edges", "docids"];
const V1_FIELDS: [&str; 19] = [
    "dataset",
    "representation_id",
    "source_type",
    "shape",
    "decision",
    "source_ordinal",
    "export_ordinal",
    "source_line",
    "tags",
    "name",
    "source_id",
    "label",
    "name_text",
    "name_folded",
    "route_ref",
    "population",
    "admin_level",
    "source_geometry",
    "geometry",
];

#[test]
fn exact_declarations_survive_metadata_round_trips() {
    for (schema, pin) in [
        (declaration::v1().unwrap().0, V1_SCHEMA),
        (declaration::v2().unwrap().0, V2_SCHEMA),
    ] {
        let dir = TempDir::new().unwrap();
        schema
            .create_writer(dir.path(), 15_000_000)
            .unwrap()
            .finish()
            .unwrap();
        let identity = schema.identity().unwrap();
        assert_eq!(identity.schema_sha256, pin);
        assert_eq!(
            identity.settings,
            json!({"docstore_blocksize":16384,"docstore_compression":"lz4"})
        );
        let mut fields = V1_FIELDS.to_vec();
        let mut extensions = V1_EXTENSIONS.to_vec();
        if pin == V2_SCHEMA {
            fields.push("names");
            extensions.extend(["rpar", "rowp", "rcol", "rterm", "rpost"]);
        }
        assert_eq!(identity.extensions, extensions);
        let metadata = read(&dir.path().join("meta.json"));
        let names = metadata["schema"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, fields);
        let inspection = riffle::consumer::inspect(dir.path()).unwrap();
        assert_eq!(inspection.identity().unwrap(), identity);
        let (selected, _) = inspection
            .select([declaration::v1().unwrap(), declaration::v2().unwrap()])
            .unwrap();
        assert_eq!(selected.identity().unwrap(), identity);
    }
}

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
        let (schema, _) = declaration::v2().unwrap();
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
fn resume_preserves_the_offending_extension_in_the_schema_diagnostic() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    partial(root.path(), &dir);
    let path = dir.join("meta.json");
    let mut meta = read(&path);
    meta["persisted_custom_extensions"]
        .as_array_mut()
        .unwrap()
        .push(json!("unknown_owner"));
    fs::write(&path, meta.to_string()).unwrap();
    let cause = riffle::consumer::inspect(&dir).err().unwrap();
    assert!(cause.to_string().contains("unknown_owner"));
    failure(
        build(&dir, RESUME),
        &format!("expected the v2 schema, settings and plugin extensions: {cause}"),
    );
    assert_eq!(read(&path), meta);
}

#[test]
fn cursor_is_not_transplantable() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    partial(root.path(), &dir);
    let path = dir.join("meta.json");
    let original = read(&path);
    let identity = &checkpoint(&original)["identity"];
    assert_eq!(identity["schema_sha256"], V2_SCHEMA);
    assert_eq!(
        identity["settings"],
        json!({"docstore_blocksize":16384,"docstore_compression":"lz4"})
    );
    assert_eq!(
        identity["spatial"],
        json!({"field_type":"spatial","index":"sphere","extensions":["cells","edges","docids"]})
    );
    let builder = &identity["builder"];
    assert_eq!(
        identity["rows"],
        json!({"group":"names","children":["key","language","value"],
        "extensions":["rpar","rowp","rcol","rterm","rpost"]})
    );
    let hash = |file: &str| format!("{:x}", Sha256::digest(fs::read(file).unwrap()));
    assert_eq!(builder["sha256"], hash(env!("CARGO_BIN_EXE_named-places")));
    let lock = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
    assert_eq!(builder["cargo_lock_sha256"], hash(lock));
    assert_eq!(builder["package_version"], env!("CARGO_PKG_VERSION"));
    let packages = builder["dependencies"].as_array().unwrap();
    assert_eq!(packages.len(), 4);
    assert_eq!(
        packages
            .iter()
            .filter(|p| p["source"] == "local (no source in lock)")
            .count(),
        1
    );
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
            "/identity/rows/children",
            json!(["value", "key", "language"]),
            "identity mismatch",
        ),
        ("/identity/rows/extensions", json!([]), "identity mismatch"),
        ("/identity/rows/group", json!("other"), "identity mismatch"),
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
    let (schema, _) = declaration::v2().unwrap();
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

    // Explicitly admit untagged v2 by committed identity. The receipt must
    // still exist for search, and no discarded checkpoint can be resumed.
    let mut legacy = read(&path);
    legacy.as_object_mut().unwrap().remove("payload");
    fs::write(&path, legacy.to_string()).unwrap();
    failure(build(&dir, RESUME), "missing or unsupported");
    let row = r#"names:$exists(language:lkt AND value:"Wazíbló")"#;
    assert_eq!(search(&dir, row, &[])[0]["source_id"], "osm:n30049581");
    let before = witnesses(&dir);
    compact(&dir);
    assert_eq!(witnesses(&dir), before);
    assert_eq!(search(&dir, row, &[])[0]["source_id"], "osm:n30049581");
}

#[test]
fn untagged_v1_stays_searchable_and_compactable_but_cannot_gain_rows() {
    let root = TempDir::new().unwrap();
    stage(root.path(), REPLAY);
    let dir = root.path().join("legacy");
    fs::create_dir(&dir).unwrap();
    let (schema, _) = declaration::v1().unwrap();
    let mut writer = schema.create_writer(&dir, 15_000_000).unwrap();
    for id in ["a", "b"] {
        let mut record = schema.record(id).unwrap();
        record.label("Pine Ridge").unwrap();
        writer.add(record).unwrap();
        writer.prepare(DETACHED).unwrap().publish().unwrap();
    }
    writer.finish().unwrap();
    fs::write(dir.join("corpus-ingest.json"), "{}").unwrap();
    let check = || {
        assert_eq!(
            records(run(
                &dir,
                "search",
                &["--query", r#"label:$fuzzy("Pine Rigde")"#, "--count"]
            )),
            [json!(2)]
        );
        failure(
            run(
                &dir,
                "search",
                &["--query", "names:$exists(language:lkt)", "--count"],
            ),
            "names:$exists",
        );
        failure(build(&dir, RESUME), "expected the v2 schema");
    };
    check();
    compact(&dir);
    check();
    assert!(!dir.join("pre-merge.json").exists());
}

// Keep the byte bindings valid on a disposable copy of each payload so
// that an inconsistent declaration, not a stale receipt, causes refusal.
fn replace_eof(dir: &Path, eof: &Value, sealed: bool) {
    let prefix = "riffle.named-places/1:";
    let text = format!("{prefix}{eof}");
    let sha = |s: &str| format!("{:x}", Sha256::digest(s));
    let receipt = json!({"eof_payload_sha256":sha(&text)}).to_string();
    fs::write(dir.join("corpus-ingest.json"), &receipt).unwrap();
    let payload = if sealed {
        let seal = json!({"phase":"sealed_for_merge", "eof_payload":text,
            "ingest_sha256":sha(&receipt)});
        format!("{prefix}{seal}")
    } else {
        text
    };
    let path = dir.join("meta.json");
    let mut meta = read(&path);
    meta["payload"] = json!(payload);
    fs::write(path, meta.to_string()).unwrap();
}

#[test]
fn receipt_bound_eof_must_match_committed_declaration_before_search_or_seal() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    stage(root.path(), REPLAY);
    records(build(&dir, LIMITS));
    let eof = checkpoint(&read(&dir.join("meta.json")));
    let refuse = |dir: &Path, changed: &Value, sealed: bool, reason: &str| {
        replace_eof(dir, changed, sealed);
        let before = read(&dir.join("meta.json"));
        failure(run(dir, "search", &["--count"]), reason);
        failure(merge(dir), reason);
        assert_eq!(read(&dir.join("meta.json")), before);
        assert!(!dir.join("pre-merge.json").exists());
    };
    let mismatch = "checkpoint declaration does not match";
    let mut old = eof.clone();
    old["identity"]["schema_sha256"] = json!(V1_SCHEMA);
    old["identity"].as_object_mut().unwrap().remove("rows");
    refuse(&dir, &old, false, mismatch);
    let mut changed = eof.clone();
    changed["identity"].as_object_mut().unwrap().remove("rows");
    refuse(&dir, &changed, true, mismatch);
    for (key, value) in [
        ("/identity/schema_sha256", json!(V1_SCHEMA)),
        ("/identity/settings/docstore_blocksize", json!(32768)),
        ("/identity/spatial/extensions", json!(["cells"])),
        ("/identity/rows/group", json!("other")),
        (
            "/identity/rows/children",
            json!(["value", "language", "key"]),
        ),
        ("/identity/rows/extensions", json!(["rpar"])),
    ] {
        let mut changed = eof.clone();
        *changed.pointer_mut(key).unwrap() = value;
        refuse(&dir, &changed, true, mismatch);
    }
    let mut incomplete = eof.clone();
    incomplete["phase"] = json!("ingesting");
    refuse(&dir, &incomplete, true, "not an EOF checkpoint");

    // A v1 schema must reject a v2 declaration, even when a payload
    // keeps the old digest but adds just the new block or an explicit null.
    let legacy = root.path().join("legacy");
    fs::create_dir(&legacy).unwrap();
    declaration::v1()
        .unwrap()
        .0
        .create_writer(&legacy, 15_000_000)
        .unwrap()
        .finish()
        .unwrap();
    refuse(&legacy, &eof, false, mismatch);
    for rows in [eof["identity"]["rows"].clone(), Value::Null] {
        old["identity"]["rows"] = rows;
        refuse(&legacy, &old, true, mismatch);
    }
}

#[test]
fn resume_and_merge_refuse_an_exact_delete_under_a_stale_eof_tag() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    stage(root.path(), REPLAY);
    records(build(&dir, LIMITS));
    let (schema, _) = declaration::v2().unwrap();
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
