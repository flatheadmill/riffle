use serde_json::json;
use tantivy::schema::STRING;
use tantivy::{Index, IndexWriter, TantivyDocument};

use super::*;

fn with_document(schema: Schema, doc: TantivyDocument) -> tantivy::Result<Index> {
    let index = crate::create_index_in_ram(schema)?;
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.add_document(doc)?;
    writer.commit()?;
    writer.wait_merging_threads()?;
    Ok(index)
}

#[test]
fn extensions_and_reader_clones_share_one_field_map() -> tantivy::Result<()> {
    let mut schema = Schema::builder();
    let text = schema.add_text_field("text", STRING);
    let world = schema.add_custom_field("world", "spatial", json!({"index":"sphere"}));
    let local = schema.add_custom_field("local", "spatial", json!({"index":"plane"}));
    let mut doc = TantivyDocument::new();
    doc.add_custom(world, br#"{"type":"Point","coordinates":[0,0]}"#);
    let index = with_document(schema.build(), doc)?;
    let searcher = index.reader()?.searcher();
    let segment = searcher.segment_reader(0);
    let clone = segment.clone();
    let state = SpatialReaders::get(segment)?;
    assert_eq!(state.fields.len(), 2);
    for ext in EXTENSIONS {
        for source in [segment, &clone] {
            let other = source.plugin_reader::<SpatialReaders>(ext)?.unwrap();
            assert!(std::ptr::eq(state, other));
        }
    }
    let field = SpatialFieldReader::retained(&clone, world)?;
    let original = &state.fields[&world];
    for (a, b) in [
        (field.cells_bytes(), original.cells_bytes()),
        (field.edges_bytes(), original.edges_bytes()),
        (field.doc_ids_bytes(), original.doc_ids_bytes()),
    ] {
        assert!(!a.is_empty());
        assert!(std::ptr::eq(a, b));
    }
    assert_eq!(field.edges::<Sphere>()?.geometry_count(), 1);
    assert!(field.edges::<Plane>().is_err());
    let empty = SpatialFieldReader::open(segment, local)?.unwrap();
    assert_eq!(empty.edges::<Plane>()?.geometry_count(), 0);
    assert!(empty.edges::<Sphere>().is_err());
    assert!(stats::sphere_stats_for_reader(&empty).is_err());
    assert!(SpatialFieldReader::open(segment, text)?.is_none());
    assert!(SpatialFieldReader::retained(segment, text).is_err());
    Ok(())
}

#[test]
fn no_spatial_fields_still_retains_an_empty_map() -> tantivy::Result<()> {
    let mut schema = Schema::builder();
    schema.add_text_field("text", STRING);
    let index = with_document(schema.build(), TantivyDocument::new())?;
    let searcher = index.reader()?.searcher();
    assert!(SpatialReaders::get(searcher.segment_reader(0))?
        .fields
        .is_empty());
    Ok(())
}

#[test]
fn unknown_surface_is_not_inferred_from_member_bytes() -> tantivy::Result<()> {
    let schema = |surface| {
        let mut schema = Schema::builder();
        schema.add_custom_field("shape", "spatial", json!({"index":surface}));
        schema.build()
    };
    let index = with_document(schema("sphere"), TantivyDocument::new())?;
    let segment = index.searchable_segments()?.pop().unwrap();
    let [cells, edges, doc_ids] = ["cells", "edges", "docids"]
        .map(|ext| segment.open_read(SegmentComponent::Custom(ext.into())));
    let err = SpatialReaders::new(&schema("unknown"), &cells?, &edges?, &doc_ids?)
        .err()
        .expect("unknown spatial index");
    assert!(err.to_string().contains("spatial index 'unknown'"), "{err}");
    Ok(())
}
