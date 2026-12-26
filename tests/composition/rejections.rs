use std::collections::BTreeSet;

use serde_json::Value;
use tantivy::directory::error::OpenReadError;
use tantivy::directory::{Directory, MmapDirectory, INDEX_WRITER_LOCK};
use tantivy::schema::Schema;
use tantivy::TantivyError;

use super::*;

// The same snapshot retains Raddle but still opens spatial files by name.
#[test]
fn unqueried_searcher_keeps_only_opted_in_components_after_merge() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path().join("direct");
    compose(
        &candidates(root.path(), true)?,
        &dir,
        &schema()?,
        &settings(),
        combined(true),
        Layout::Direct,
    )?;
    let index = open_index_with_plugins(&dir, combined(false))?;
    fuzzy::register_tokenizers(&index);
    let old = index.reader()?.searcher();
    let retired = components(&dir);
    let mut writer = writer(&index)?;
    writer.merge(&index.searchable_segment_ids()?).wait()?;
    // Deliberately no explicit collection: merge does it before returning.
    writer.wait_merging_threads()?;
    for path in retired.keys() {
        assert!(!dir.join(path).exists());
    }
    assert_eq!(hits(&old, "*", 2)?.len(), 4);
    let parks = hits(&old, PARK, 2)?;
    assert_eq!(parks.len(), PARKS.len());
    assert!(PARKS.iter().all(|id| parks.contains_key(*id)));
    let plugin = index
        .custom_plugins()
        .iter()
        .find(|p| p.extensions().contains(&"rpar"))
        .unwrap();
    for segment in old.segment_readers() {
        assert_eq!(plugin.space_usage(segment)?.len(), 5);
        for ext in plugin.extensions() {
            let file =
                segment.open_read(tantivy::index::SegmentComponent::Custom((*ext).to_owned()))?;
            assert!(!file.read_bytes()?.is_empty());
        }
    }
    match hits(&old, CROSS_QUERY, 2).unwrap_err() {
        TantivyError::OpenReadError(OpenReadError::FileDoesNotExist(path)) => {
            assert_eq!(path.extension().unwrap(), "cells");
            assert!(!path.exists());
        }
        other => panic!("unexpected old snapshot error: {other:?}"),
    }
    let fresh = index.reader()?.searcher();
    assert_eq!(fresh.segment_readers().len(), 1);
    answers(&fresh, false)
}

fn rejected(
    sources: &[PathBuf],
    target: &Path,
    schema: &Schema,
    settings: &IndexSettings,
    reason: &str,
) {
    let count = || fs::read_dir(target.parent().unwrap()).unwrap().count();
    let before = count();
    for layout in [Layout::Direct, Layout::Rewrite] {
        let err = compose(sources, target, schema, settings, combined(false), layout).unwrap_err();
        assert!(err.to_string().contains(reason), "{layout:?}: {err}");
        assert!(!target.join("meta.json").exists());
        assert_eq!(count(), before, "preflight allocated output");
    }
}

fn meta(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path.join("meta.json")).unwrap()).unwrap()
}

fn file(dir: &Path, ext: &str) -> PathBuf {
    dir.join(format!(
        "{}.{}",
        Index::open_in_dir(dir)
            .unwrap()
            .searchable_segment_ids()
            .unwrap()[0]
            .uuid_string(),
        ext
    ))
}

#[test]
fn preflight_checks_the_contract_even_when_all_inputs_agree() -> Result<()> {
    let root = tempfile::tempdir()?;
    let target = root.path().join("target");
    let sources = candidates(root.path(), true)?;
    let [parks, rivers] = &sources;
    let schema = schema()?;
    let refuse = |inputs: &[PathBuf], message: &str| {
        rejected(inputs, &target, &schema, &settings(), message)
    };
    refuse(&[], "no source");
    let blank = compose(
        &sources,
        "",
        &schema,
        &settings(),
        combined(true),
        Layout::Direct,
    );
    assert!(blank.unwrap_err().to_string().contains("destination name"));
    rejected(
        &sources,
        &target,
        &Schema::builder().build(),
        &settings(),
        "schema",
    );
    rejected(
        &sources,
        &target,
        &schema,
        &IndexSettings::default(),
        "settings",
    );
    let lock = MmapDirectory::open(rivers)?.acquire_lock(&INDEX_WRITER_LOCK)?;
    refuse(&sources, "LockBusy");
    assert!(matches!(
        validate(rivers, combined(true)),
        Err(TantivyError::LockFailure(..))
    ));
    drop(lock);
    refuse(&[parks.clone(), parks.join(".")], "duplicate");
    let copy = root.path().join("copy");
    fs::create_dir(&copy)?;
    for (file, bytes) in snapshot(parks) {
        fs::write(copy.join(file), bytes)?;
    }
    refuse(&[parks.clone(), copy], "duplicate segment");
    rejected(
        &sources,
        &parks.join("nested"),
        &schema,
        &settings(),
        "nested",
    );
    fs::create_dir(&target)?;
    refuse(&sources, "already exists");
    assert!(target.is_dir());
    Ok(())
}

#[test]
fn bad_second_declaration_fails_before_allocation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let target = root.path().join("target");
    let sources = candidates(root.path(), true)?;
    let second = &sources[1];
    let original = meta(second);
    // Keep the group and spatial declarations valid while changing the
    // ordinary schema. This must fail even though the factory still succeeds.
    let mut renamed = original["schema"].clone();
    renamed[0]["name"] = json!("other_id");
    let mut duplicate = original["persisted_custom_extensions"].clone();
    duplicate.as_array_mut().unwrap().push(json!("cells"));
    for (key, change, reason) in [
        ("schema", renamed, "schema"),
        (
            "persisted_custom_extensions",
            duplicate,
            "invalid persisted",
        ),
        ("index_settings", json!({}), "settings"),
        (
            "persisted_custom_extensions",
            json!(["cells"]),
            "plugin set is fixed",
        ),
    ] {
        let mut value = original.clone();
        value[key] = change;
        fs::write(second.join("meta.json"), serde_json::to_vec(&value)?)?;
        rejected(&sources, &target, &schema()?, &settings(), reason);
    }
    Ok(())
}

#[test]
fn missing_unmanaged_damaged_and_unexpected_are_distinct() -> Result<()> {
    let root = tempfile::tempdir()?;
    let sources = candidates(root.path(), true)?;
    let [parks, rivers] = &sources;
    let target = root.path().join("target");
    let registry = rivers.join(".managed.json");
    let mut managed: BTreeSet<PathBuf> = serde_json::from_slice(&fs::read(&registry)?)?;
    let cells = file(rivers, "cells");
    assert!(managed.remove(Path::new(cells.file_name().unwrap())));
    fs::write(&registry, serde_json::to_vec(&managed)?)?;
    assert!(Index::open_in_dir(rivers)?.validate_checksum()?.is_empty());
    let error = validate(rivers, combined(false)).unwrap_err().to_string();
    assert!(
        error.contains("unmanaged=[\"") && error.contains(".cells"),
        "{error}"
    );
    rejected(&sources, &target, &schema()?, &settings(), "unmanaged=[\"");

    // A stray file alone also disqualifies a closed candidate.
    let unmanaged = managed.clone();
    managed.insert(cells.file_name().unwrap().into());
    fs::write(&registry, serde_json::to_vec(&managed)?)?;
    fs::write(file(rivers, "0.del"), b"stray")?;
    rejected(&sources, &target, &schema()?, &settings(), ".0.del");

    // Report all four categories on one pass.
    fs::rename(file(rivers, "pos"), root.path().join("missing"))?;
    let terms = file(rivers, "term");
    let mut bad = fs::read(&terms)?;
    bad[0] ^= 1;
    fs::write(terms, bad)?;
    fs::write(file(rivers, "edges"), b"short")?;
    managed = unmanaged;
    managed.insert(PathBuf::from("retired.store"));
    fs::write(&registry, serde_json::to_vec(&managed)?)?;
    let error = validate(rivers, combined(false)).unwrap_err().to_string();
    for detail in [
        "missing=[\"",
        ".pos",
        "unmanaged=[\"",
        ".cells",
        "damaged=[\"",
        ".term",
        ".edges",
        "unexpected={\"",
        ".0.del",
        "retired.store",
    ] {
        assert!(error.contains(detail), "{error}");
    }
    rejected(&sources, &target, &schema()?, &settings(), "damaged=[\"");

    // Intact footer, wrong UUID. The unregistered host still opens built-ins;
    // registered Raddle must reject the segment before publishing a reader.
    fs::copy(file(rivers, "rpar"), file(parks, "rpar"))?;
    let index = Index::open_in_dir(parks)?;
    assert!(index.validate_checksum()?.is_empty());
    index.reader()?;
    let registered = open_index_with_plugins(parks, combined(true))?;
    let error = registered
        .reader()
        .err()
        .expect("wrong Raddle identity")
        .to_string();
    assert!(error.contains("segment identity mismatch"), "{error}");
    let error = validate(parks, combined(true)).unwrap_err().to_string();
    assert!(error.contains("segment identity mismatch"), "{error}");
    rejected(
        &sources[..1],
        &target,
        &schema()?,
        &settings(),
        "segment identity mismatch",
    );
    Ok(())
}

#[test]
fn rewrite_first_when_any_delete_opstamp_is_present() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("parks");
    let out = root.path().join("direct");
    let rewrite = root.path().join("rewrite");
    build(&path, PARKS, true)?;
    let schema = schema()?;
    let direct = |source: &Path| {
        compose(
            &[source],
            &out,
            &schema,
            &settings(),
            combined(true),
            Layout::Direct,
        )
    };
    let mut value = meta(&path);
    value["segments"][0]["deletes"] = json!({"num_deleted_docs":0,"opstamp":1});
    let original = fs::read(path.join("meta.json"))?;
    fs::write(path.join("meta.json"), serde_json::to_vec(&value)?)?;
    assert!(direct(&path)
        .unwrap_err()
        .to_string()
        .contains("delete metadata"));
    assert!(!out.exists());
    fs::write(path.join("meta.json"), original)?;

    {
        let index = open_index_with_plugins(&path, combined(false))?;
        fuzzy::register_tokenizers(&index);
        let mut writer = writer(&index)?;
        writer.delete_term(Term::from_field_text(schema.get_field("source_id")?, FAR));
        writer.commit()?;
        writer.wait_merging_threads()?;
    }
    validate(&path, combined(true))?;
    assert!(direct(&path)
        .unwrap_err()
        .to_string()
        .contains("delete metadata"));
    assert!(!out.exists());
    compose(
        &[&path],
        &rewrite,
        &schema,
        &settings(),
        combined(true),
        Layout::Rewrite,
    )?;
    compose(
        &[&rewrite],
        out.join(""),
        &schema,
        &settings(),
        combined(true),
        Layout::Direct,
    )?;
    let index = open_index_with_plugins(&out, combined(false))?;
    fuzzy::register_tokenizers(&index);
    assert_eq!(
        hits(&index.reader()?.searcher(), PARK, 2)?,
        BTreeMap::from([(NEAR.to_owned(), records()[NEAR].geometry.clone())])
    );
    Ok(())
}

#[test]
fn failed_destination_reopen_keeps_private_evidence_and_releases_locks() -> Result<()> {
    for layout in [Layout::Direct, Layout::Rewrite] {
        let root = tempfile::tempdir()?;
        let sources = candidates(root.path(), false)?;
        let target = root.path().join("target");
        let staged = || {
            fs::read_dir(root.path())
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .find(|p| {
                    p.file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .starts_with(".riffle-compose-")
                })
        };
        let fail = |schema: &Schema| {
            if staged().is_some_and(|p| p.join("meta.json").exists()) {
                for source in &sources {
                    assert!(MmapDirectory::open(source)?
                        .acquire_lock(&INDEX_WRITER_LOCK)
                        .is_err());
                }
                return Err(TantivyError::InvalidArgument(
                    "injected reopen failure".into(),
                ));
            }
            combined(false)(schema)
        };
        let err = compose(&sources, &target, &schema()?, &settings(), fail, layout)
            .unwrap_err()
            .to_string();
        let stage = staged().unwrap();
        assert!(
            err.contains("injected reopen failure")
                && err.contains(stage.file_name().unwrap().to_str().unwrap()),
            "{err}"
        );
        assert!(!target.exists());
        assert!(stage.join("meta.json").is_file());
        for path in sources {
            validate(path, combined(true))?;
        }
    }
    Ok(())
}
