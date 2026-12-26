use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use raddle::{Child, Group, GroupReader, RaddlePlugin};
use tantivy::indexer::NoMergePolicy;
use tantivy::schema::{Schema, FAST, INDEXED};
use tantivy::{
    Index, IndexSettings, IndexSortByField, IndexWriter, Order, SegmentReader, TantivyDocument,
    Term,
};

type Tuple = (Option<u64>, Option<&'static str>);
type Model = BTreeMap<u64, Vec<Tuple>>;

fn schema() -> tantivy::Result<Schema> {
    let mut builder = Schema::builder();
    builder.add_u64_field("id", FAST | INDEXED);
    builder.add_u64_field("sort", FAST);
    Group::add_to_schema(
        &mut builder,
        "observations",
        [Child::u64(3, "year"), Child::string(9, "crop", true)],
    )?;
    Ok(builder.build())
}

fn tuples(id: u64) -> Vec<Tuple> {
    match id % 7 {
        0 | 6 => vec![],
        1 => vec![(Some(2020), None), (None, Some("red")), (None, None)],
        2 => vec![(Some(0), Some("")), (None, None)],
        3 => vec![(Some(2020), Some("red")), (Some(u64::MAX), Some("🦀"))],
        4 => vec![
            (Some(2019), Some("red")),
            (Some(2020), Some("blue")),
            (None, Some("red")),
        ],
        _ => vec![(None, None)],
    }
}

fn document(
    schema: &Schema,
    group: &Group,
    id: u64,
    tuples: &[Tuple],
) -> tantivy::Result<TantivyDocument> {
    let year = group.u64_field("year")?;
    let crop = group.string_field("crop")?;
    let mut rows = Vec::new();
    for &(number, text) in tuples {
        let mut row = group.row();
        if let Some(number) = number {
            row.set_u64(year, number)?;
        }
        if let Some(text) = text {
            row.set_str(crop, text)?;
        }
        rows.push(row);
    }
    let mut doc = TantivyDocument::new();
    doc.add_u64(schema.get_field("id")?, id);
    doc.add_u64(schema.get_field("sort")?, id);
    group.attach(&mut doc, rows)?;
    Ok(doc)
}

// Derive row IDs from independent tuples and Tantivy's ordinary parent identity column.
fn check(snapshot: &SegmentReader, model: &Model) -> tantivy::Result<()> {
    let group = Group::from_schema(snapshot.schema())?;
    let reader = GroupReader::open(snapshot)?;
    let identities = snapshot.fast_fields().u64("id")?;
    let (mut all, mut red, mut year, mut together) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut projected, mut complement) = (Vec::new(), Vec::new());
    let mut row_id = 0;
    for parent in 0..snapshot.max_doc() {
        let live = !snapshot.is_deleted(parent);
        let mut has_red = false;
        let mut has_both = false;
        for &(number, text) in &model[&identities.first(parent).unwrap()] {
            let r = text == Some("red");
            let y = number == Some(2020);
            has_red |= r;
            has_both |= r && y;
            if live {
                all.push(row_id);
                if r {
                    red.push(row_id);
                }
                if y {
                    year.push(row_id);
                }
                if r && y {
                    together.push(row_id);
                }
            }
            row_id += 1;
        }
        if live && has_both {
            projected.push(parent);
        }
        if live && !has_red {
            complement.push(parent);
        }
    }
    let actual_red = reader.equal(group.string_field("crop")?, "red")?;
    let actual_year = reader.range(group.u64_field("year")?, 2020..=2020)?;
    let both = actual_red.intersect(&actual_year)?;
    assert_eq!(reader.num_rows(), row_id);
    assert_eq!(reader.all().as_slice(), all);
    assert_eq!(actual_red.as_slice(), red);
    assert_eq!(actual_year.as_slice(), year);
    assert_eq!(both.as_slice(), together);
    assert_eq!(reader.project(&both)?, projected);
    assert_eq!(reader.not_exists(&actual_red)?, complement);
    Ok(())
}

#[test]
fn public_lifecycle_preserves_tuples_snapshots_and_merge_order() -> tantivy::Result<()> {
    for (sorted, deletes) in [(false, false), (false, true), (true, true)] {
        let directory = tempfile::tempdir()?;
        let schema = schema()?;
        let group = Group::from_schema(&schema)?;
        let settings = IndexSettings {
            sort_by_field: sorted.then(|| IndexSortByField {
                field: "sort".into(),
                order: Order::Asc,
            }),
            ..Default::default()
        };
        let model: Model = (0..18).map(|id| (id, tuples(id))).collect();
        {
            let index = Index::builder()
                .schema(schema.clone())
                .settings(settings)
                .register_plugin(Arc::new(RaddlePlugin::new(&schema)?))
                .create_in_dir(directory.path())?;
            let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
            writer.set_merge_policy(Box::new(NoMergePolicy));
            for batch in 0..3 {
                for ordinal in (0..6).rev() {
                    let id = ordinal * 3 + batch;
                    writer.add_document(document(&schema, &group, id, &model[&id])?)?;
                }
                writer.commit()?;
            }
            assert_eq!(index.searchable_segment_ids()?.len(), 3);
        }
        let mut index = Index::open_in_dir(directory.path())?;
        index.register_plugin(Arc::new(RaddlePlugin::new(&index.schema())?));
        let index_reader = index.reader()?;
        let old = index_reader.searcher();
        for snapshot in old.segment_readers() {
            check(snapshot, &model)?;
            let ids = snapshot.fast_fields().u64("id")?;
            let order: Vec<_> = (0..snapshot.max_doc())
                .map(|p| ids.first(p).unwrap())
                .collect();
            if sorted {
                assert!(order.windows(2).all(|ids| ids[0] < ids[1]));
            } else {
                assert!(order.windows(2).all(|ids| ids[0] > ids[1]));
            }
        }
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        let removed = if deletes { vec![2, 3, 5] } else { vec![] };
        for &id in &removed {
            writer.delete_term(Term::from_field_u64(schema.get_field("id")?, id));
        }
        writer.commit()?;
        index_reader.reload()?;
        let current = index_reader.searcher();
        for snapshot in old.segment_readers() {
            check(snapshot, &model)?;
        }
        for snapshot in current.segment_readers() {
            check(snapshot, &model)?;
        }
        assert_eq!(old.num_docs(), 18);
        assert_eq!(current.num_docs(), 18 - removed.len() as u64);
        assert_eq!(
            current
                .segment_readers()
                .iter()
                .any(|s| s.num_deleted_docs() > 0),
            deletes
        );
        let new_snapshot = current
            .segment_readers()
            .iter()
            .find(|s| !deletes || s.num_deleted_docs() > 0)
            .unwrap();
        let old_snapshot = old
            .segment_readers()
            .iter()
            .find(|s| s.segment_id() == new_snapshot.segment_id())
            .unwrap();
        if deletes {
            assert!(old_snapshot.num_docs() > new_snapshot.num_docs());
        }
        let old_group = GroupReader::open(old_snapshot)?;
        let new_group = GroupReader::open(new_snapshot)?;
        let old_matches = old_group.all();
        assert!(new_group.project(&old_matches).is_err());
        assert!(new_group.all().intersect(&old_matches).is_err());
        writer.merge(&index.searchable_segment_ids()?).wait()?;
        drop(writer);
        let merged = SegmentReader::open(&index.searchable_segments()?.remove(0))?;
        check(&merged, &model)?;
        assert_eq!(merged.num_deleted_docs(), 0);
        let ids = merged.fast_fields().u64("id")?;
        let order: Vec<_> = (0..merged.max_doc())
            .map(|p| ids.first(p).unwrap())
            .collect();
        if sorted {
            assert_eq!(
                order,
                (0..18)
                    .filter(|id| !removed.contains(id))
                    .collect::<Vec<_>>()
            );
            // Each source owns one residue class. Reappearing classes prove interleaving.
            assert!(
                order
                    .windows(2)
                    .filter(|ids| ids[0] % 3 != ids[1] % 3)
                    .count()
                    > 3
            );
        } else {
            let mut seen = BTreeSet::new();
            let mut previous = None;
            for id in order {
                let source = id % 3;
                if previous != Some(source) {
                    assert!(seen.insert(source));
                }
                previous = Some(source);
            }
            assert_eq!(seen.len(), 3);
        }
    }
    Ok(())
}

#[test]
fn unindexed_strings_are_writable_but_not_searchable() -> tantivy::Result<()> {
    let mut builder = Schema::builder();
    builder.add_u64_field("id", INDEXED);
    let field = Group::add_to_schema(
        &mut builder,
        "observations",
        [
            Child::u64(3, "year"),
            Child::string(9, "crop", true),
            Child::string(10, "note", false),
        ],
    )?;
    let schema = builder.build();
    let group = Group::from_schema(&schema)?;
    assert_eq!(group.field(), field);
    for name in ["missing", "year", "note"] {
        assert!(group.indexed_string_field(name).is_err());
    }
    let crop = group.indexed_string_field("crop")?;
    let note = group.string_field("note")?;
    let mut row = group.row();
    row.set_str(crop, "red")?;
    row.set_str(note, "for ingestion only")?;
    let mut doc = TantivyDocument::new();
    group.attach(&mut doc, [row])?;

    let plugin = RaddlePlugin::new(&schema)?;
    let index = Index::builder()
        .schema(schema)
        .register_plugin(Arc::new(plugin))
        .create_in_ram()?;
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.add_document(doc)?;
    writer.commit()?;
    let searcher = index.reader()?.searcher();
    let reader = GroupReader::open(searcher.segment_reader(0))?;
    assert_eq!(reader.project(&reader.equal(crop, "red")?)?, [0]);
    assert!(reader.equal(note, "for ingestion only").is_err());
    Ok(())
}

#[test]
fn typed_admission_is_atomic_and_schema_bound() -> tantivy::Result<()> {
    let schema = schema()?;
    let group = Group::from_schema(&schema)?;
    let field = schema.get_field("observations")?;
    let mut row = group.row();
    row.set_u64(group.u64_field("year")?, 0)?;
    assert!(row.set_u64(group.u64_field("year")?, 1).is_err());
    let mut doc = TantivyDocument::new();
    group.attach(&mut doc, [row])?;
    assert!(group.attach(&mut doc, []).is_err());
    assert_eq!(doc.get_all(field).count(), 1);
    let mut builder = Schema::builder();
    Group::add_to_schema(
        &mut builder,
        "other",
        [Child::u64(3, "year"), Child::string(9, "crop", true)],
    )?;
    let other = Group::from_schema(&builder.build())?;
    assert!(group.row().set_u64(other.u64_field("year")?, 0).is_err());
    let mut empty = TantivyDocument::new();
    assert!(group.attach(&mut empty, [other.row()]).is_err());
    assert!(empty.get_all(field).next().is_none());
    assert!(RaddlePlugin::new(&Schema::builder().build()).is_err());
    let mut builder = Schema::builder();
    assert!(Group::add_to_schema(
        &mut builder,
        "invalid",
        [Child::u64(4, "a"), Child::u64(4, "b")]
    )
    .is_err());
    assert_eq!(builder.build().num_fields(), 0);
    // Three wide empty observations fit; a fourth exceeds the dense schema-width allowance.
    let mut builder = Schema::builder();
    let wide_field = Group::add_to_schema(
        &mut builder,
        "wide",
        (0..4096).map(|id| Child::u64(id, format!("f{id}"))),
    )?;
    let wide = Group::from_schema(&builder.build())?;
    wide.attach(&mut TantivyDocument::new(), (0..3).map(|_| wide.row()))?;
    let mut rejected = TantivyDocument::new();
    assert!(wide
        .attach(&mut rejected, (0..4).map(|_| wide.row()))
        .is_err());
    assert!(rejected.get_all(wide_field).next().is_none());
    // Escaping expands this small decoded string beyond the separate encoded-byte limit.
    let mut escaped = group.row();
    escaped.set_str(
        group.string_field("crop")?,
        "\0".repeat(raddle::MAX_ENCODED_PARENT_BYTES / 6 + 1),
    )?;
    assert!(group.attach(&mut empty, [escaped]).is_err());
    assert!(empty.get_all(field).next().is_none());
    Ok(())
}

#[test]
fn hostile_raw_producer_preserves_commit_and_allows_a_fresh_writer() -> tantivy::Result<()> {
    let mut payloads = vec![
        b"null".to_vec(),
        b"[[[3,{\"Str\":\"wrong type\"}]]]".to_vec(),
        b"[[[99,{\"U64\":1}]]]".to_vec(),
        b"[[[3,{\"U64\":1}],[3,{\"U64\":2}]]]".to_vec(),
    ];
    payloads.push(vec![b' '; raddle::MAX_ENCODED_PARENT_BYTES + 1]);
    payloads.push(serde_json::to_vec(&vec![Vec::<u32>::new(); 4096])?);
    for payload in payloads {
        let schema = schema()?;
        let group = Group::from_schema(&schema)?;
        let index = Index::builder()
            .schema(schema.clone())
            .register_plugin(Arc::new(RaddlePlugin::new(&schema)?))
            .create_in_ram()?;
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        writer.add_document(document(&schema, &group, 0, &tuples(3))?)?;
        writer.commit()?;
        let before = index.searchable_segment_ids()?;
        let mut bad = TantivyDocument::new();
        bad.add_custom(schema.get_field("observations")?, &payload);
        writer.add_document(bad)?;
        assert!(writer.commit().is_err());
        drop(writer);
        assert_eq!(index.searchable_segment_ids()?, before);
        assert_eq!(index.reader()?.searcher().num_docs(), 1);
        let mut fresh: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
        fresh.add_document(document(&schema, &group, 1, &tuples(2))?)?;
        fresh.commit()?;
        assert_eq!(index.reader()?.searcher().num_docs(), 2);
    }
    Ok(())
}

#[test]
fn admitted_input_still_obeys_worker_budget_and_reader_handles() -> tantivy::Result<()> {
    use tantivy::{PluginWriterContext, SegmentPlugin};
    let schema = schema()?;
    let group = Group::from_schema(&schema)?;
    let index = Index::builder()
        .schema(schema.clone())
        .register_plugin(Arc::new(RaddlePlugin::new(&schema)?))
        .create_in_ram()?;
    let plugin = RaddlePlugin::new(&schema)?;
    let segment = index.new_segment();
    let mut tiny = plugin.create_writer(&PluginWriterContext {
        segment: &segment,
        memory_budget_in_bytes: 1,
    })?;
    let admitted = document(&schema, &group, 0, &tuples(3))?;
    assert!(tiny.add_document(0, &admitted, &schema).is_err());
    assert!(tiny.serialize(&segment, None).is_err());
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.add_document(admitted)?;
    writer.commit()?;
    let snapshot = SegmentReader::open(&index.searchable_segments()?.remove(0))?;
    let reader = GroupReader::open(&snapshot)?;
    let mut other = Schema::builder();
    Group::add_to_schema(
        &mut other,
        "different",
        [Child::u64(3, "year"), Child::string(9, "crop", true)],
    )?;
    let other = Group::from_schema(&other.build())?;
    assert!(reader
        .range(other.u64_field("year")?, 0..=u64::MAX)
        .is_err());
    assert!(reader.equal(other.string_field("crop")?, "red").is_err());
    Ok(())
}

fn answers(snapshot: &SegmentReader) -> tantivy::Result<serde_json::Value> {
    let group = Group::from_schema(snapshot.schema())?;
    let reader = GroupReader::open(snapshot)?;
    let red = reader.equal(group.string_field("crop")?, "red")?;
    let year = reader.range(group.u64_field("year")?, 2020..=2020)?;
    let both = red.intersect(&year)?;
    let ids = snapshot.fast_fields().u64("id")?;
    Ok(serde_json::json!({
        "segment": snapshot.segment_id().uuid_string(), "parents": snapshot.max_doc(),
        "live": snapshot.num_docs(), "rows": reader.num_rows(),
        "ids": (0..snapshot.max_doc()).map(|p| ids.first(p).unwrap()).collect::<Vec<_>>(),
        "all": reader.all().as_slice(), "red": red.as_slice(), "year": year.as_slice(),
        "both": both.as_slice(), "projected": reader.project(&both)?, "not_exists": reader.not_exists(&red)?
    }))
}

#[test]
fn caller_custom_alive_scope_is_preserved() -> tantivy::Result<()> {
    let schema = schema()?;
    let group = Group::from_schema(&schema)?;
    let index = Index::builder()
        .schema(schema.clone())
        .register_plugin(Arc::new(RaddlePlugin::new(&schema)?))
        .create_in_ram()?;
    let model = BTreeMap::from([(0, tuples(3)), (1, vec![]), (2, tuples(4))]);
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    for (&id, rows) in &model {
        writer.add_document(document(&schema, &group, id, rows)?)?;
    }
    writer.commit()?;
    let segment = index.searchable_segments()?.remove(0);
    let mut bits = tantivy::BitSet::with_max_value(3);
    bits.insert(1);
    bits.insert(2);
    let mut bytes = Vec::new();
    tantivy::fastfield::write_alive_bitset(&bits, &mut bytes)?;
    let alive = tantivy::fastfield::AliveBitSet::open(tantivy::directory::OwnedBytes::new(bytes));
    let restricted = SegmentReader::open_with_custom_alive_set(&segment, Some(alive))?;
    check(&restricted, &model)?;
    let reader = GroupReader::open(&restricted)?;
    let red = reader.equal(group.string_field("crop")?, "red")?;
    assert_eq!(reader.project(&red)?, [2]);
    assert_eq!(reader.not_exists(&red)?, [1]);
    Ok(())
}

#[test]
#[ignore = "requires RADDLE_RETAINED_ROOT and RADDLE_OLD_GOLDENS; reads disposable copies"]
fn retained_old_indexes_match_old_executable_answers() -> tantivy::Result<()> {
    let source = std::path::PathBuf::from(std::env::var_os("RADDLE_RETAINED_ROOT").unwrap());
    let goldens = std::path::PathBuf::from(std::env::var_os("RADDLE_OLD_GOLDENS").unwrap());
    for name in ["index-v2", "index-merged"] {
        let copy = tempfile::tempdir()?;
        for entry in std::fs::read_dir(source.join(name))? {
            let entry = entry?;
            assert!(entry.file_type()?.is_file());
            std::fs::copy(entry.path(), copy.path().join(entry.file_name()))?;
        }
        let mut index = Index::open_in_dir(copy.path())?;
        index.register_plugin(Arc::new(RaddlePlugin::new(&index.schema())?));
        let mut actual = Vec::new();
        for segment in index.searchable_segments()? {
            actual.push(answers(&SegmentReader::open(&segment)?)?);
        }
        actual.sort_by(|a, b| a["segment"].as_str().cmp(&b["segment"].as_str()));
        let expected: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(
            goldens.join(format!("{name}-answers.json")),
        )?)?;
        assert_eq!(actual, expected, "{name}");
    }
    Ok(())
}
