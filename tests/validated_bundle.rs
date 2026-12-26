//! A separate test executable isolates the process-wide measurement counters.
#![cfg(feature = "raddle-scale")]

use std::sync::Arc;

use raddle::{Child, Group, GroupReader, RaddlePlugin};
use riffle::query::QueryParser;
use tantivy::collector::DocSetCollector;
use tantivy::directory::{Directory, RamDirectory};
use tantivy::indexer::NoMergePolicy;
use tantivy::schema::{Schema, Value, STORED, STRING};
use tantivy::{Index, IndexWriter, ReloadPolicy, Result, Searcher, TantivyDocument, Term};

const SAME: &str = "tags:$exists(key:amenity AND value:school)";
const SEPARATE: &str = "tags:$exists(key:amenity) AND tags:$exists(value:school)";

fn check(searcher: &Searcher, school: &str) -> Result<()> {
    let parser = QueryParser::for_index(searcher.index(), vec![]);
    let id = searcher.schema().get_field("id")?;
    for (query, mut expected) in [
        (SAME.to_owned(), vec![school]),
        (SEPARATE.to_owned(), vec![school, "split"]),
        (format!("{SEPARATE} AND -{SAME}"), vec!["split"]),
    ] {
        let query = parser.parse_query(&query).unwrap();
        let mut ids = Vec::new();
        for hit in searcher.search(&*query, &DocSetCollector)? {
            let doc: TantivyDocument = searcher.doc(hit)?;
            ids.push(doc.get_first(id).unwrap().as_str().unwrap().to_owned());
        }
        ids.sort();
        expected.sort();
        assert_eq!(ids, expected);
    }
    Ok(())
}

#[test]
fn validate_once_per_reader_not_per_scorer_or_uuid() -> Result<()> {
    let mut schema = Schema::builder();
    let id = schema.add_text_field("id", STRING | STORED);
    Group::add_to_schema(
        &mut schema,
        "tags",
        [
            Child::string(1, "key", true),
            Child::string(2, "value", true),
        ],
    )?;
    let schema = schema.build();
    let group = Group::from_schema(&schema)?;
    let key = group.string_field("key")?;
    let value = group.string_field("value")?;
    let doc = |name: &str, properties: &[(&str, &str)]| -> Result<TantivyDocument> {
        let mut doc = TantivyDocument::new();
        doc.add_text(id, name);
        let mut rows = Vec::new();
        for &(k, v) in properties {
            let mut row = group.row();
            row.set_str(key, k)?;
            row.set_str(value, v)?;
            rows.push(row);
        }
        group.attach(&mut doc, rows)?;
        Ok(doc)
    };
    let directory = RamDirectory::create();
    let index = Index::builder()
        .schema(schema.clone())
        .register_plugin(Arc::new(RaddlePlugin::new(&schema)?))
        .open_or_create(directory.clone())?;
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    let school = [("amenity", "school")];
    writer.add_document(doc("old", &school)?)?;
    writer.add_document(doc(
        "split",
        &[("amenity", "library"), ("building", "school")],
    )?)?;
    writer.add_document(doc("neither", &[])?)?;
    writer.commit()?;

    let before = GroupReader::validation_count();
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    let old = reader.searcher();
    assert_eq!(GroupReader::validation_count() - before, 1);
    let clone = old.segment_reader(0).clone();
    let a = GroupReader::open(old.segment_reader(0))?;
    let b = GroupReader::open(&clone)?;
    assert!(a.project(&b.all()).is_err());
    assert!(a.all().intersect(&b.all()).is_err());
    std::thread::scope(|scope| {
        let other = scope.spawn(|| check(&old, "old"));
        check(&old, "old")?;
        other.join().unwrap()
    })?;
    assert!(GroupReader::open_count() > 2);
    assert_eq!(GroupReader::validation_count() - before, 1);

    writer.delete_term(Term::from_field_text(id, "old"));
    writer.add_document(doc("new", &school)?)?;
    writer.commit()?;
    writer.wait_merging_threads()?;
    // Delete work has its own temporary readers. Measure reload separately.
    let before = GroupReader::validation_count();
    reader.reload()?;
    let updated = reader.searcher();
    assert_eq!(updated.segment_readers().len(), 2);
    check(&old, "old")?;
    check(&updated, "new")?;
    assert_eq!(GroupReader::validation_count() - before, 2);

    // Independent directory, identical segment UUIDs. Even a failed reload of
    // the copy must leave its last published generation and the source usable.
    let copied = RamDirectory::create();
    directory.persist(&copied)?;
    let mut copy = Index::open(copied.clone())?;
    copy.register_plugin(Arc::new(RaddlePlugin::new(&schema)?));
    let before = GroupReader::validation_count();
    let copy_reader = copy
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    assert_eq!(GroupReader::validation_count() - before, 2);
    let paths: Vec<_> = copy
        .searchable_segment_ids()?
        .into_iter()
        .map(|id| std::path::PathBuf::from(format!("{}.rpar", id.uuid_string())))
        .collect();
    copied.atomic_write(&paths[0], &copied.atomic_read(&paths[1])?)?;
    assert!(copy.validate_checksum()?.is_empty());
    let err = copy_reader.reload().unwrap_err().to_string();
    assert!(err.contains("segment identity mismatch"), "{err}");
    check(&copy_reader.searcher(), "new")?;
    check(&updated, "new")?;

    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    let before = GroupReader::validation_count();
    writer.merge(&index.searchable_segment_ids()?).wait()?;
    writer.wait_merging_threads()?;
    assert_eq!(GroupReader::validation_count() - before, 2);
    reader.reload()?;
    check(&old, "old")?;
    check(&updated, "new")?;
    check(&reader.searcher(), "new")?;
    assert_eq!(GroupReader::validation_count() - before, 3);
    assert_eq!(GroupReader::legacy_open_count(), 0);

    let raw = Index::open(directory)?.reader()?.searcher();
    let before = GroupReader::validation_count();
    GroupReader::open(raw.segment_reader(0))?;
    GroupReader::open(raw.segment_reader(0))?;
    assert_eq!(GroupReader::validation_count() - before, 2);
    assert_eq!(GroupReader::legacy_open_count(), 2);
    Ok(())
}
