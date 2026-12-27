//! Isolate the process-wide counters from other reader tests.
#![cfg(feature = "raddle-scale")]

use std::sync::Arc;

use common::{BitSet, OwnedBytes};
use riffle::query::QueryParser;
use riffle::spatial::measure::Counts;
use riffle::spatial::SpatialFieldReader;
use serde_json::json;
use tantivy::collector::DocSetCollector;
use tantivy::directory::{Directory, RamDirectory};
use tantivy::fastfield::{write_alive_bitset, AliveBitSet};
use tantivy::indexer::{merge_filtered_segments, NoMergePolicy};
use tantivy::schema::{Schema, Value, STORED, STRING};
use tantivy::{
    Index, IndexWriter, PendingPluginReader, PluginMergeContext, PluginReaderContext, PluginWriter,
    PluginWriterContext, ReloadPolicy, Result, Searcher, SegmentPlugin, TantivyDocument, Term,
};

const WORLD: &str = "world:$intersects(-1 -1, 1 -1, 1 1, -1 1)";
const LOCAL: &str = "local:$intersects(-1 -1, 1 -1, 1 1, -1 1)";
const JOIN: &str = "world:$intersects($query(id:left))";

fn check(searcher: &Searcher, text: &str, expected: &[&str]) -> Result<()> {
    let query = QueryParser::for_index(searcher.index(), vec![]).parse_query(text)?;
    let id = searcher.schema().get_field("id")?;
    let mut ids = Vec::new();
    for address in searcher.search(query.as_ref(), &DocSetCollector)? {
        let document: TantivyDocument = searcher.doc(address)?;
        ids.push(document.get_first(id).unwrap().as_str().unwrap().to_owned());
    }
    ids.sort();
    assert_eq!(ids, expected, "{text}");
    Ok(())
}

struct WrongOwner(bool);

impl SegmentPlugin for WrongOwner {
    fn extensions(&self) -> &[&str] {
        &["cells", "edges", "docids"]
    }

    fn capture_reader(
        &self,
        _: &mut PluginReaderContext<'_>,
    ) -> Result<Option<PendingPluginReader>> {
        if self.0 {
            Ok(Some(Box::new(|| Ok(Arc::new(())))))
        } else {
            Ok(None)
        }
    }

    fn create_writer(&self, _: &PluginWriterContext) -> Result<Box<dyn PluginWriter>> {
        unreachable!()
    }

    fn merge(&self, _: PluginMergeContext) -> Result<()> {
        unreachable!()
    }
}

fn wrong_owners_cannot_fall_back(directory: &RamDirectory) -> Result<()> {
    let before = Counts::now();
    for (capture, message) in [
        (false, "missing retained spatial reader"),
        (true, "Wrong plugin reader type"),
    ] {
        let mut index = Index::open(directory.clone())?;
        index.register_plugin(Arc::new(WrongOwner(capture)));
        let searcher = index.reader()?.searcher();
        let field = index.schema().get_field("world")?;
        let error = SpatialFieldReader::open(searcher.segment_reader(0), field)
            .err()
            .expect("incompatible owner");
        assert!(error.to_string().contains(message), "{error}");
        for query in [WORLD, JOIN] {
            let error = check(&searcher, query, &[]).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }
    assert_eq!(before.elapsed(), Counts::default());
    Ok(())
}

fn failed_reload_of_copy(directory: &RamDirectory, source: &Searcher) -> Result<()> {
    let copied = RamDirectory::create();
    directory.persist(&copied)?;
    let mut index = Index::open(copied.clone())?;
    index.register_plugin(riffle::spatial_plugin());
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    // Same segment ID and valid CRC, but a cell directory is not an edge layout.
    let id = source.segment_reader(0).segment_id().uuid_string();
    let cells = copied.atomic_read(format!("{id}.cells").as_ref())?;
    copied.atomic_write(format!("{id}.edges").as_ref(), &cells)?;
    assert!(index.validate_checksum()?.is_empty());
    let err = reader.reload().unwrap_err();
    assert!(err.to_string().contains("spatial edge format"), "{err}");
    check(&reader.searcher(), JOIN, &["drop", "left"])?;
    check(source, JOIN, &["drop", "left"])
}

#[test]
fn spatial_ownership_across_queries_and_merge() -> Result<()> {
    let mut schema = Schema::builder();
    let id = schema.add_text_field("id", STRING | STORED);
    let world = schema.add_custom_field("world", "spatial", json!({"index":"sphere"}));
    let local = schema.add_custom_field("local", "spatial", json!({"index":"plane"}));
    schema.add_custom_field("empty", "spatial", json!({"index":"sphere"}));
    let directory = RamDirectory::create();
    let index = Index::builder()
        .schema(schema.build())
        .register_plugin(riffle::spatial_plugin())
        .open_or_create(directory.clone())?;
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    let doc = |label: &str, x: i32| -> Result<TantivyDocument> {
        let mut doc = TantivyDocument::new();
        doc.add_text(id, label);
        for (field, coord) in [(world, x), (local, 10 - x)] {
            let point = json!({"type":"Point", "coordinates":[coord,0]});
            doc.add_custom(field, &serde_json::to_vec(&point)?);
        }
        Ok(doc)
    };
    writer.add_document(doc("left", 0)?)?;
    writer.add_document(doc("right", 10)?)?;
    writer.commit()?;
    writer.add_document(doc("drop", 0)?)?;
    writer.commit()?;

    let before = Counts::now();
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    let old = reader.searcher();
    let two = Counts {
        readers: 2,
        captures: 6,
        legacy: 0,
        decodes: 6,
    };
    assert_eq!(before.elapsed(), two);
    let before = Counts::now();
    std::thread::scope(|scope| {
        let other = scope.spawn(|| check(&old, WORLD, &["drop", "left"]));
        check(&old, LOCAL, &["right"])?;
        other.join().unwrap()
    })?;
    check(&old, JOIN, &["drop", "left"])?;
    check(&old, "empty:$intersects(-1 -1, 1 -1, 1 1, -1 1)", &[])?;
    assert_eq!(before.elapsed(), Counts::default());

    wrong_owners_cannot_fall_back(&directory)?;
    failed_reload_of_copy(&directory, &old)?;

    // An ordinary commit can remove a fully deleted segment before merge.
    // Apply a custom empty alive set so this source actually reaches the plugin.
    let segments = index.searchable_segments()?;
    let mut bytes = Vec::new();
    write_alive_bitset(&BitSet::with_max_value(1), &mut bytes)?;
    let none = AliveBitSet::open(OwnedBytes::new(bytes));
    let filters = segments
        .iter()
        .map(|s| (s.meta().max_doc() == 1).then(|| none.clone()))
        .collect();
    let before = Counts::now();
    let merged = merge_filtered_segments(
        &segments,
        index.settings().clone(),
        filters,
        RamDirectory::create(),
    )?;
    assert_eq!(before.elapsed(), two);
    let fresh = merged.reader()?.searcher();
    assert_eq!(fresh.num_docs(), 2);
    check(&fresh, WORLD, &["left"])?;
    check(&fresh, LOCAL, &["right"])?;
    check(&fresh, JOIN, &["left"])?;

    let before = Counts::now();
    writer.delete_term(Term::from_field_text(id, "left"));
    writer.commit()?;
    writer.wait_merging_threads()?;
    let deletes = before.elapsed();
    assert!(deletes.readers > 0);
    assert_eq!(deletes.legacy, 0);
    assert_eq!(deletes.captures, 3 * deletes.readers);
    assert_eq!(deletes.decodes, deletes.captures);
    let before = Counts::now();
    reader.reload()?;
    assert_eq!(before.elapsed(), two);
    check(&old, WORLD, &["drop", "left"])?;
    check(&reader.searcher(), WORLD, &["drop"])?;
    check(&reader.searcher(), JOIN, &[])?;

    let raw = Index::open(directory)?.reader()?.searcher();
    let before = Counts::now();
    check(&raw, WORLD, &["drop"])?;
    assert_eq!(
        before.elapsed(),
        Counts {
            legacy: 6,
            decodes: 6,
            ..Counts::default()
        }
    );
    Ok(())
}
