//! Isolate the process-wide counters from other reader tests.
#![cfg(feature = "raddle-scale")]

use common::{BitSet, OwnedBytes};
use riffle::query::QueryParser;
use riffle::spatial::measure::Counts;
use serde_json::json;
use tantivy::collector::DocSetCollector;
use tantivy::directory::RamDirectory;
use tantivy::fastfield::{write_alive_bitset, AliveBitSet};
use tantivy::indexer::{merge_filtered_segments, NoMergePolicy};
use tantivy::schema::{Schema, Value, STORED, STRING};
use tantivy::{Index, IndexWriter, ReloadPolicy, Result, Searcher, TantivyDocument, Term};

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
    let queries = before.elapsed();
    assert!(queries.decodes > 0);
    assert_eq!(
        queries,
        Counts {
            decodes: queries.decodes,
            ..Counts::default()
        }
    );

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
    assert_eq!(before.elapsed(), Counts { decodes: 10, ..two });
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
