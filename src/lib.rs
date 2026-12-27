use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use tantivy::index::SegmentComponent;
use tantivy::schema::Schema;
use tantivy::{Index, IndexBuilder, SegmentPlugin, TantivyError};

pub mod composition;
pub mod consumer;
pub mod fuzzy;
pub mod query;
pub mod spatial;
mod spatial_input;
mod spatial_plugin;

pub use spatial_input::{geometry_set_from_geojson, OpaqueGeoJson};
use spatial_plugin::RiffleSpatialPlugin;

// These bytes frame JSON paths in the term dictionary. They are not
// reserved in values, and an empty key needs neither of them.
fn reserved_json_char(path: &str) -> Option<&'static str> {
    use common::json_path_writer::{JSON_END_OF_PATH, JSON_PATH_SEGMENT_SEP};
    path.bytes().find_map(|byte| match byte {
        JSON_END_OF_PATH => Some("U+0000 (NUL)"),
        JSON_PATH_SEGMENT_SEP => Some("U+0001 (path separator)"),
        _ => None,
    })
}

/// Create the spatial segment plugin used by Riffle indexes.
pub fn spatial_plugin() -> Arc<dyn SegmentPlugin> {
    Arc::new(RiffleSpatialPlugin)
}

/// Create the spatial segment plugin for opaque GeoJSON fields.
pub fn opaque_spatial_plugin() -> Arc<dyn SegmentPlugin> {
    spatial_plugin()
}

// Tantivy validates on writer creation, but readers can open custom
// components directly. Check ownership before returning a readable handle.
fn check_plugins(
    plugins: &[Arc<dyn SegmentPlugin>],
    persisted: Option<&[String]>,
) -> tantivy::Result<()> {
    let mut declared = BTreeSet::new();
    for plugin in plugins {
        for &ext in plugin.extensions() {
            // Tantivy also reserves the on-disk spelling of TempStore.
            if ext == "store.temp"
                || !matches!(
                    SegmentComponent::try_from(ext),
                    Ok(SegmentComponent::Custom(_))
                )
                || !declared.insert(ext)
            {
                return Err(TantivyError::ConflictingPlugins(ext.into()));
            }
        }
    }
    if let Some(required) = persisted {
        let required: BTreeSet<_> = required.iter().map(String::as_str).collect();
        check_extensions(&declared, &required)?;
    }
    Ok(())
}

fn check_extensions(declared: &BTreeSet<&str>, required: &BTreeSet<&str>) -> tantivy::Result<()> {
    let missing: Vec<_> = required.difference(declared).copied().collect();
    if !missing.is_empty() {
        return Err(TantivyError::MissingPlugin(missing.join(", ")));
    }
    let extra: Vec<_> = declared.difference(required).copied().collect();
    if !extra.is_empty() {
        return Err(TantivyError::UnexpectedPlugin(extra.join(", ")));
    }
    Ok(())
}

fn index_builder(
    schema: Schema,
    factory: impl FnOnce(&Schema) -> tantivy::Result<Vec<Arc<dyn SegmentPlugin>>>,
) -> tantivy::Result<IndexBuilder> {
    let plugins = factory(&schema)?;
    check_plugins(&plugins, None)?;
    Ok(plugins.into_iter().fold(
        Index::builder().schema(schema),
        IndexBuilder::register_plugin,
    ))
}

/// Create a disk index with the application's complete custom plugin declaration.
/// The factory runs once on the requested schema, before creating any files.
/// Registration follows the returned order. Use the same declaration with
/// [`open_index_with_plugins`] for reads, writes, merges and garbage collection.
pub fn create_index_with_plugins(
    path: impl AsRef<Path>,
    schema: Schema,
    factory: impl FnOnce(&Schema) -> tantivy::Result<Vec<Arc<dyn SegmentPlugin>>>,
) -> tantivy::Result<Index> {
    index_builder(schema, factory)?.create_in_dir(path)
}

/// In-memory counterpart of [`create_index_with_plugins`].
pub fn create_index_in_ram_with_plugins(
    schema: Schema,
    factory: impl FnOnce(&Schema) -> tantivy::Result<Vec<Arc<dyn SegmentPlugin>>>,
) -> tantivy::Result<Index> {
    index_builder(schema, factory)?.create_in_ram()
}

/// Construct the application's plugins from the stored schema. Their custom
/// extension set must match creation, even if registration order differs.
/// This neither discovers plugins nor opens a writer.
pub fn open_index_with_plugins(
    path: impl AsRef<Path>,
    factory: impl FnOnce(&Schema) -> tantivy::Result<Vec<Arc<dyn SegmentPlugin>>>,
) -> tantivy::Result<Index> {
    let mut index = Index::open_in_dir(path)?;
    let plugins = factory(&index.schema())?;
    check_plugins(
        &plugins,
        Some(&index.load_metas()?.persisted_custom_extensions),
    )?;
    for plugin in plugins {
        index.register_plugin(plugin);
    }
    Ok(index)
}

fn spatial_only(_: &Schema) -> tantivy::Result<Vec<Arc<dyn SegmentPlugin>>> {
    Ok(vec![spatial_plugin()])
}

/// Create an index with Riffle's spatial component attached.
pub fn create_index<P: AsRef<Path>>(path: P, schema: Schema) -> tantivy::Result<Index> {
    create_index_with_plugins(path, schema, spatial_only)
}

/// Create an in-memory index with Riffle's spatial component attached.
pub fn create_index_in_ram(schema: Schema) -> tantivy::Result<Index> {
    create_index_in_ram_with_plugins(schema, spatial_only)
}

/// Create an index whose spatial fields contain opaque GeoJSON.
pub fn create_opaque_index<P: AsRef<Path>>(path: P, schema: Schema) -> tantivy::Result<Index> {
    create_index(path, schema)
}

/// Open an index and attach Riffle's spatial component.
pub fn open_index<P: AsRef<Path>>(path: P) -> tantivy::Result<Index> {
    open_index_with_plugins(path, spatial_only)
}

/// Open an index whose spatial fields contain opaque GeoJSON.
pub fn open_opaque_index<P: AsRef<Path>>(path: P) -> tantivy::Result<Index> {
    open_index(path)
}

pub use query_grammar;

#[cfg(test)]
mod query_grammar_tests;

#[cfg(test)]
mod test_support;
