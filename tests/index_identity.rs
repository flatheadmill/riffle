use std::fs;
use std::sync::Arc;

use raddle::{Child, Group, RaddlePlugin};
use riffle::{
    create_index_in_ram_with_plugins, create_index_with_plugins, open_index_with_plugins,
};
use tantivy::schema::{Schema, STRING};
use tantivy::{Index, IndexWriter, SegmentPlugin, TantivyDocument, TantivyError};

mod common;

#[test]
fn factory_sees_the_schema_and_can_refuse_without_publishing() -> tantivy::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let meta = path.join("meta.json");
    let mut builder = Schema::builder();
    builder.add_text_field("id", STRING);
    let schema = builder.build();
    let refuse = |actual: &Schema| {
        assert_eq!(actual, &schema);
        Err(TantivyError::SchemaError(
            "application refused this schema".into(),
        ))
    };
    let refused = |result: tantivy::Result<Index>| {
        assert!(
            matches!(result, Err(TantivyError::SchemaError(why)) if why == "application refused this schema")
        );
    };
    refused(create_index_with_plugins(path, schema.clone(), refuse));
    refused(create_index_in_ram_with_plugins(schema.clone(), refuse));
    assert!(!meta.exists());

    let spatial = riffle::create_opaque_index(path, schema.clone())?;
    let _writer: IndexWriter = spatial.writer_with_num_threads(1, 50_000_000)?;
    let before = fs::read(&meta)?;
    refused(open_index_with_plugins(path, refuse));
    // A real Raddle declaration also fails: the stored schema has no group.
    assert_eq!(
        open_index_with_plugins(path, common::combined(false))
            .unwrap_err()
            .to_string(),
        RaddlePlugin::new(&schema).err().unwrap().to_string()
    );
    // No second writer is needed even for a successful open.
    assert_eq!(riffle::open_index(path)?.schema(), schema);
    assert_eq!(fs::read(meta)?, before);
    Ok(())
}

#[test]
fn extension_set_is_fixed_even_before_the_first_segment() -> tantivy::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let mut builder = Schema::builder();
    Group::add_to_schema(&mut builder, "tags", [Child::string(1, "key", true)])?;
    let schema = builder.build();

    // A duplicate or a built-in claim must not leave an unwritable index.
    let duplicate = |_: &Schema| -> tantivy::Result<Vec<Arc<dyn SegmentPlugin>>> {
        Ok(vec![
            riffle::spatial_plugin(),
            riffle::opaque_spatial_plugin(),
        ])
    };
    for plugin in Index::create_in_ram(schema.clone()).all_plugins() {
        assert!(matches!(
            create_index_with_plugins(path, schema.clone(), |_| Ok(vec![plugin])),
            Err(TantivyError::ConflictingPlugins(_))
        ));
        assert!(!path.join("meta.json").exists());
    }
    assert!(matches!(
        create_index_with_plugins(path, schema.clone(), duplicate),
        Err(TantivyError::ConflictingPlugins(_))
    ));
    assert!(!path.join("meta.json").exists());
    let index = riffle::create_index(path, schema.clone())?;
    let before = index.load_metas()?.persisted_custom_extensions;
    assert_eq!(before, riffle::spatial_plugin().extensions());
    assert!(matches!(
        open_index_with_plugins(path, duplicate),
        Err(TantivyError::ConflictingPlugins(_))
    ));
    let mut required = before.clone();
    required.sort();
    assert!(matches!(
        open_index_with_plugins(path, |_| Ok(vec![])),
        Err(TantivyError::MissingPlugin(missing)) if missing == required.join(", ")
    ));
    // Even with a compatible schema the factory cannot retrofit a new plugin.
    assert!(matches!(
        open_index_with_plugins(path, common::combined(false)),
        Err(TantivyError::UnexpectedPlugin(_))
    ));
    let raw = Index::open_in_dir(path)?;
    assert!(matches!(
        raw.writer_with_num_threads::<TantivyDocument>(1, 50_000_000),
        Err(TantivyError::MissingPlugin(_))
    ));
    let correct = riffle::open_opaque_index(path)?;
    assert_eq!(correct.load_metas()?.persisted_custom_extensions, before);
    let _writer: IndexWriter = correct.writer_with_num_threads(1, 50_000_000)?;
    Ok(())
}

#[test]
fn ingest_never_retries_a_refused_open_as_create() -> tantivy::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    let mut builder = Schema::builder();
    Group::add_to_schema(&mut builder, "tags", [Child::string(1, "key", true)])?;
    create_index_with_plugins(path, builder.build(), common::combined(false))?;
    let before = fs::read(path.join("meta.json"))?;
    let input = tempfile::NamedTempFile::new()?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ingest"))
        .arg("--dir")
        .arg(path)
        .arg("--input")
        .arg(input.path())
        .output()?;
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("MissingPlugin"),
        "{error}"
    );
    assert_eq!(fs::read(path.join("meta.json"))?, before);
    Ok(())
}
