//! Maintenance accepts the registered spatial plugin, not a specific
//! application schema. Use a bare, one-field index as a generic caller.
use std::path::Path;

use riffle::consumer::{inspect, ErrorKind, Maintenance};
use tantivy::indexer::NoMergePolicy;
use tantivy::schema::{Schema, STORED, STRING};
use tantivy::{IndexWriter, TantivyDocument};
use tempfile::TempDir;

fn append(path: &Path, count: usize, payload: &str) {
    let index = riffle::open_index(path).unwrap();
    let field = index.schema().get_field("key").unwrap();
    let mut w: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
    w.set_merge_policy(Box::new(NoMergePolicy));
    for i in 0..count {
        let mut doc = TantivyDocument::new();
        doc.add_text(field, format!("row-{i}"));
        w.add_document(doc).unwrap();
        let mut prepared = w.prepare_commit().unwrap();
        prepared.set_payload(payload);
        prepared.commit().unwrap();
    }
    w.wait_merging_threads().unwrap();
}

fn fixture() -> TempDir {
    let dir = TempDir::new().unwrap();
    let mut b = Schema::builder();
    b.add_text_field("key", STRING | STORED);
    riffle::create_index(dir.path(), b.build()).unwrap();
    append(dir.path(), 4, "original");
    dir
}

#[test]
fn lock_discards_the_preflight_and_inventory_does_not_pin_files() {
    let dir = fixture();
    let preflight = inspect(dir.path()).unwrap();
    assert_eq!(preflight.payload(), Some("original"));
    assert_eq!(preflight.segment_count(), 4);
    append(dir.path(), 1, "replacement");
    drop(preflight);
    let mut m = Maintenance::open(dir.path(), 2).unwrap();
    assert!(Maintenance::open(dir.path(), 1).is_err());
    let committed = m.generation().unwrap();
    assert_eq!(committed.payload.as_deref(), Some("replacement"));
    assert_eq!(committed.segments.len(), 5);
    let actual = riffle::open_index(dir.path())
        .unwrap()
        .load_metas()
        .unwrap();
    for (value, segment) in committed.segments.iter().zip(&actual.segments) {
        assert!(dir.path().join(format!("{}.store", value.id)).exists());
        assert_eq!(value.id, segment.id().uuid_string());
        assert_eq!(format!("{value:?}"), format!("{:?}", segment.id()));
    }
    drop(actual);
    assert!(m.prepare("").is_err());
    let prepared = m.prepare("sealed").unwrap();
    assert_eq!(inspect(dir.path()).unwrap().payload(), Some("replacement"));
    prepared.publish().unwrap();
    let mut group = m.generation().unwrap().segments;
    // Non-contiguous in metadata order, with the larger group last.
    group.swap(1, 3);
    let mut results = m.submit(&[&group[..2], &group[2..]]).unwrap();
    let first = results.next().unwrap().unwrap().unwrap();
    let second = results.next().unwrap().unwrap().unwrap();
    assert!(results.next().is_none());
    let merged = m.generation().unwrap();
    assert_eq!(merged.payload.as_deref(), Some("sealed"));
    assert_eq!(merged.segments.len(), 2);
    for (id, size) in [(first, 2), (second, 3)] {
        let s = merged.segments.iter().find(|s| s.id == id).unwrap();
        assert_eq!((s.max_doc, s.live_docs, s.deleted_docs), (size, size, 0));
    }
    assert!(m.submit(&[&group]).is_err());
    m.collect_garbage().unwrap();
    for s in &committed.segments {
        assert!(!dir.path().join(format!("{}.store", s.id)).exists());
    }
    m.finish().unwrap();
    assert_eq!(inspect(dir.path()).unwrap().payload(), Some("sealed"));
}

#[test]
fn a_bad_later_group_cannot_start_an_earlier_merge() {
    let dir = fixture();
    let other = fixture();
    let mut m = Maintenance::open(dir.path(), 1).unwrap();
    let foreign = Maintenance::open(other.path(), 1)
        .unwrap()
        .generation()
        .unwrap();
    let before = m.generation().unwrap();
    let s = &before.segments;
    let duplicate = [
        m.generation().unwrap().segments.remove(2),
        m.generation().unwrap().segments.remove(2),
    ];
    let mut changed = m.generation().unwrap().segments;
    changed[2].id = s[0].id.clone();
    for bad in [
        &duplicate[..],
        &changed[2..],
        &s[..0],
        &s[2..3],
        &s[1..],
        &s[..2],
        &foreign.segments[..2],
    ] {
        let err = m.submit(&[&s[..2], bad]).err().unwrap();
        assert_eq!(err.kind(), ErrorKind::InvalidArgument);
    }
    m.finish().unwrap();
    let after = Maintenance::open(dir.path(), 1)
        .unwrap()
        .generation()
        .unwrap();
    assert_eq!(before.segments, after.segments);
    assert_eq!(before.opstamp, after.opstamp);
    assert_eq!(before.payload, after.payload);
}

#[test]
fn abandoned_merges_preclude_publication_until_reopen() {
    let dir = fixture();
    let mut m = Maintenance::open(dir.path(), 1).unwrap();
    let generation = m.generation().unwrap();
    drop(m.submit(&[&generation.segments]).unwrap());
    assert_eq!(
        m.prepare("late").err().unwrap().to_string(),
        "unfinished merge; reopen the writer"
    );
    assert!(m.generation().is_err());
    assert!(m.collect_garbage().is_err());
    m.finish().unwrap();
    assert_eq!(inspect(dir.path()).unwrap().payload(), Some("original"));
}

#[test]
fn a_fully_deleted_group_yields_no_output_and_preserves_the_payload() {
    let dir = fixture();
    let index = riffle::open_index(dir.path()).unwrap();
    let key = index.schema().get_field("key").unwrap();
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
    writer.set_merge_policy(Box::new(NoMergePolicy));
    for i in 0..2 {
        writer.delete_term(tantivy::Term::from_field_text(key, &format!("row-{i}")));
    }
    let mut prepared = writer.prepare_commit().unwrap();
    prepared.set_payload("with deletes");
    // A normal commit prunes empty segments immediately. Pin the actual
    // deletion files through that commit, then retain the two empty entries
    // in this disposable manifest to exercise the no-output merge path.
    let mut original = index.load_metas().unwrap();
    let stamp = prepared.opstamp();
    for segment in &mut original.segments {
        *segment = segment.clone().with_delete_meta(1, stamp);
    }
    prepared.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    let mut current = index.load_metas().unwrap();
    assert_eq!(current.segments.len(), 2);
    original
        .segments
        .retain(|s| !current.segments.iter().any(|c| s.id() == c.id()));
    current.segments.extend(original.segments);
    std::fs::write(
        dir.path().join("meta.json"),
        serde_json::to_vec(&current).unwrap(),
    )
    .unwrap();
    drop(index);
    let reopened = riffle::open_index(dir.path()).unwrap();
    let searcher = reopened.reader().unwrap().searcher();
    assert_eq!(searcher.num_docs(), 2);
    assert_eq!(searcher.segment_readers().len(), 4);
    drop(searcher);

    let mut writer = Maintenance::open(dir.path(), 1).unwrap();
    assert!(writer.damaged_files().unwrap().is_empty());
    let before = writer.generation().unwrap();
    assert_eq!(before.segments.len(), 4);
    let dead = &before.segments[2..];
    assert!(dead.iter().all(|s| s.live_docs == 0 && s.deleted_docs == 1));
    let mut results = writer.submit(&[dead]).unwrap();
    assert_eq!(results.next().unwrap().unwrap(), None);
    assert!(results.next().is_none());
    let after = writer.generation().unwrap();
    assert_eq!(after.segments.len(), 2);
    assert!(after.segments.iter().all(|s| s.live_docs == 1));
    assert_eq!(after.payload.as_deref(), Some("with deletes"));
    writer.finish().unwrap();
    assert_eq!(inspect(dir.path()).unwrap().payload(), Some("with deletes"));
}
