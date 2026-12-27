use std::collections::BTreeMap;
use std::sync::Arc;

use tantivy::indexer::NoMergePolicy;
use tantivy::schema::{Schema, FAST, INDEXED};
use tantivy::{Index, IndexSettings, IndexSortByField, IndexWriter, Order, TantivyDocument, Term};

use super::reader::Reader;
use super::schema::TYPE_NAME;
use super::writer::{InputRows, Plugin, Scalar};
use super::{Cell, RowSource};

fn schema() -> Schema {
    let mut builder = Schema::builder();
    builder.add_u64_field("id", FAST | INDEXED);
    builder.add_u64_field("sort", FAST);
    builder.add_custom_field(
        "observations",
        TYPE_NAME,
        serde_json::json!({
            "version": 0,
            "fields": [
                {"id": 3, "name": "year", "kind": "u64", "indexed": false},
                {"id": 9, "name": "crop", "kind": "str", "indexed": true}
            ]
        }),
    );
    builder.build()
}

#[test]
fn optional_group_distinguishes_absence_from_a_valid_declaration() -> tantivy::Result<()> {
    use tantivy::SegmentPlugin;

    use crate::{Group, RaddlePlugin};

    let mut builder = Schema::builder();
    builder.add_custom_field("observations", "other", serde_json::json!({}));
    for absent in [Schema::builder().build(), builder.build()] {
        assert!(Group::optional_from_schema(&absent)?.is_none());
        assert!(matches!(
            Group::from_schema(&absent),
            Err(tantivy::TantivyError::IoError(e)) if e.to_string() == "missing raddle schema"
        ));
        assert!(RaddlePlugin::new(&absent).is_err());
    }

    let schema = schema();
    let group = Group::optional_from_schema(&schema)?.unwrap();
    assert_eq!(group.field(), schema.get_field("observations")?);
    let mut row = group.row();
    row.set_str(
        Group::from_schema(&schema)?.indexed_string_field("crop")?,
        "red",
    )?;
    assert_eq!(
        RaddlePlugin::new(&schema)?.extensions(),
        RaddlePlugin::EXTENSIONS
    );
    Ok(())
}

#[test]
fn optional_group_rejects_malformed_and_duplicate_declarations() {
    use crate::{Child, Group};

    let rejects = |schema: Schema| {
        assert!(Group::optional_from_schema(&schema).is_err());
        assert!(Group::from_schema(&schema).is_err());
        assert!(Plugin::new(&schema).is_err());
    };
    for params in [
        serde_json::json!({}),
        serde_json::json!({"version": 1, "fields": []}),
        serde_json::json!({"version": 0, "fields": [
            {"id": 1, "name": "year", "kind": "u64", "indexed": true}
        ]}),
    ] {
        let mut builder = Schema::builder();
        builder.add_custom_field("observations", TYPE_NAME, params);
        rejects(builder.build());
    }
    let mut builder = Schema::builder();
    for name in ["first", "second"] {
        Group::add_to_schema(&mut builder, name, [Child::u64(1, "year")]).unwrap();
    }
    rejects(builder.build());
}

fn document(schema: &Schema, id: u64, sort: u64, rows: &InputRows) -> TantivyDocument {
    let mut doc = TantivyDocument::default();
    doc.add_u64(schema.get_field("id").unwrap(), id);
    doc.add_u64(schema.get_field("sort").unwrap(), sort);
    if !rows.is_empty() {
        doc.add_custom(
            schema.get_field("observations").unwrap(),
            &serde_json::to_vec(rows).unwrap(),
        );
    }
    doc
}

fn row(year: Option<u64>, crop: Option<&str>) -> Vec<(u32, Scalar)> {
    let mut result = Vec::new();
    if let Some(year) = year {
        result.push((3, Scalar::U64(year)));
    }
    if let Some(crop) = crop {
        result.push((9, Scalar::Str(crop.to_string())));
    }
    result
}

fn hostile() -> Vec<InputRows> {
    vec![
        vec![],
        vec![row(Some(2020), None), row(None, Some("red")), vec![]],
        vec![],
        vec![row(Some(2020), Some("red")), row(Some(0), Some("")), vec![]],
        vec![
            row(Some(2019), Some("red")),
            row(Some(2020), Some("blue")),
            row(None, Some("red")),
        ],
        vec![vec![]],
        vec![],
    ]
}

#[test]
fn real_segment_roundtrip() -> tantivy::Result<()> {
    let plugin = Arc::new(Plugin::new(&schema())?);
    let index = Index::builder()
        .schema(schema())
        .register_plugin(plugin)
        .create_in_ram()?;
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    for (id, rows) in hostile().iter().enumerate() {
        writer.add_document(document(&index.schema(), id as u64, id as u64, rows))?;
    }
    writer.commit()?;
    let segments = index.searchable_segments()?;
    assert_eq!(segments.len(), 1);
    let reader_snapshot = tantivy::SegmentReader::open(&segments[0])?;
    let reader = Reader::open(&reader_snapshot)?;
    let year = reader.range(3, 2020..=2020)?;
    let red = reader.equal(9, "red")?;
    assert_eq!(reader.project(&year.intersect(&red)?)?, vec![3]);
    assert_eq!(reader.project(&red)?, vec![1, 3, 4]);
    assert_eq!(reader.not_exists(&red)?, vec![0, 2, 5, 6]);
    assert_eq!(reader.project(&reader.all())?, vec![1, 3, 4, 5]);
    assert_eq!(reader.project(&reader.equal(9, "")?)?, vec![3]);
    Ok(())
}

fn make_index(sorted: bool) -> tantivy::Result<(Index, Arc<Plugin>)> {
    let plugin = Arc::new(Plugin::new(&schema())?);
    let settings = IndexSettings {
        sort_by_field: sorted.then(|| IndexSortByField {
            field: "sort".into(),
            order: Order::Asc,
        }),
        ..Default::default()
    };
    let index = Index::builder()
        .schema(schema())
        .settings(settings)
        .register_plugin(plugin.clone())
        .create_in_ram()?;
    Ok((index, plugin))
}

fn expected_cell(row: &[(u32, Scalar)], field: u32) -> Cell<'_> {
    match row
        .iter()
        .find(|(id, _)| *id == field)
        .map(|(_, value)| value)
    {
        None => Cell::Missing,
        Some(Scalar::U64(value)) => Cell::U64(*value),
        Some(Scalar::Str(text)) => Cell::Str(text),
    }
}

/// Oracle derives row ordinals by concatenating source tuples in the parent order supplied by
/// the independently merged built-in ID column. It never uses Raddle's owner/offset tables to
/// derive the expected rows or predicates.
fn check_model(reader: &Reader, model: &BTreeMap<u64, InputRows>) -> tantivy::Result<()> {
    let ids = reader.segment.fast_fields().u64("id")?;
    let mut next_row = 0;
    let mut live_rows = Vec::new();
    let mut existence = Vec::new();
    let mut red = Vec::new();
    let mut year = Vec::new();
    let mut together = Vec::new();
    let mut red_parents = Vec::new();
    let mut together_parents = Vec::new();
    let mut complement = Vec::new();
    for parent in 0..reader.segment.max_doc() {
        let id = ids.first(parent).unwrap();
        let rows = &model[&id];
        let end = next_row + rows.len() as u32;
        assert_eq!(reader.bundle.row_range(parent), next_row..end);
        let live = !reader.segment.is_deleted(parent);
        let mut has_red = false;
        let mut has_together = false;
        for (ordinal, row) in rows.iter().enumerate() {
            let row_id = next_row + ordinal as u32;
            assert_eq!(reader.bundle.owner(row_id), parent);
            assert_eq!(reader.bundle.cell(0, row_id), expected_cell(row, 3));
            assert_eq!(reader.bundle.cell(1, row_id), expected_cell(row, 9));
            let red_match = expected_cell(row, 9) == Cell::Str("red");
            let year_match = expected_cell(row, 3) == Cell::U64(2020);
            has_red |= red_match;
            has_together |= red_match && year_match;
            if live {
                live_rows.push(row_id);
                if red_match {
                    red.push(row_id);
                }
                if year_match {
                    year.push(row_id);
                }
                if red_match && year_match {
                    together.push(row_id);
                }
            }
        }
        if live {
            if !rows.is_empty() {
                existence.push(parent);
            }
            if has_red {
                red_parents.push(parent);
            } else {
                complement.push(parent);
            }
            if has_together {
                together_parents.push(parent);
            }
        }
        next_row = end;
    }
    assert_eq!(reader.bundle.num_rows(), next_row);
    let actual_red = reader.equal(9, "red")?;
    let actual_year = reader.range(3, 2020..=2020)?;
    let actual_together = actual_red.intersect(&actual_year)?;
    assert_eq!(actual_red.as_slice(), red);
    assert_eq!(actual_year.as_slice(), year);
    assert_eq!(actual_together.as_slice(), together);
    assert_eq!(reader.all().as_slice(), live_rows);
    assert_eq!(reader.project(&reader.all())?, existence);
    assert_eq!(reader.project(&actual_red)?, red_parents);
    assert_eq!(reader.project(&actual_together)?, together_parents);
    assert_eq!(reader.not_exists(&actual_red)?, complement);
    Ok(())
}

#[test]
fn liveness_snapshots_and_stacked_deletion_merge() -> tantivy::Result<()> {
    let (index, plugin) = make_index(false)?;
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    let mut model: BTreeMap<_, _> = hostile()
        .into_iter()
        .enumerate()
        .map(|(id, rows)| (id as u64, rows))
        .collect();
    for (&id, rows) in &model {
        writer.add_document(document(&index.schema(), id, id, rows))?;
    }
    writer.commit()?;
    let original = index.searchable_segments()?.remove(0);
    let old_snapshot = tantivy::SegmentReader::open(&original)?;
    let old = Reader::open(&old_snapshot)?;
    check_model(&old, &model)?;
    let second_snapshot = tantivy::SegmentReader::open(&original)?;
    let second = Reader::open(&second_snapshot)?;
    assert!(old
        .equal(9, "red")?
        .intersect(&second.equal(9, "red")?)
        .is_err());
    assert!(old.project(&second.all()).is_err());

    for id in [2, 3] {
        writer.delete_term(Term::from_field_u64(index.schema().get_field("id")?, id));
    }
    writer.commit()?;
    let updated = index.searchable_segments()?.remove(0);
    let current_snapshot = tantivy::SegmentReader::open(&updated)?;
    let current = Reader::open(&current_snapshot)?;
    check_model(&current, &model)?;
    check_model(&old, &model)?; // held old snapshot is still live
    assert_eq!(old.project(&old.equal(9, "red")?)?, vec![1, 3, 4]);
    assert_eq!(current.project(&current.equal(9, "red")?)?, vec![1, 4]);
    for (before, after) in old.bundle.files.iter().zip(&current.bundle.files) {
        assert_eq!(before.as_slice(), after.as_slice());
    }

    model.insert(7, vec![row(Some(2020), Some("red"))]);
    writer.add_document(document(&index.schema(), 7, 7, &model[&7]))?;
    writer.commit()?;
    writer.merge(&index.searchable_segment_ids()?).wait()?;
    let merged_snapshot = tantivy::SegmentReader::open(&index.searchable_segments()?.remove(0))?;
    let merged = Reader::open(&merged_snapshot)?;
    assert_eq!(merged.segment.max_doc(), 6);
    assert_eq!(merged.segment.num_docs(), 6);
    check_model(&merged, &model)?;
    assert_eq!(plugin.stats.lock().unwrap().merge_mappings[1], 1);
    Ok(())
}

#[test]
fn sorted_flush_and_interleaved_merge() -> tantivy::Result<()> {
    let (index, plugin) = make_index(true)?;
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    let model: BTreeMap<_, _> = hostile()
        .into_iter()
        .enumerate()
        .map(|(id, rows)| (id as u64, rows))
        .collect();
    for ids in [[4, 0, 2], [5, 3, 1]] {
        for id in ids {
            writer.add_document(document(&index.schema(), id, id, &model[&id]))?;
        }
        writer.commit()?;
    }
    for segment in index.searchable_segments()? {
        check_model(
            &Reader::open(&tantivy::SegmentReader::open(&segment)?)?,
            &model,
        )?;
    }
    writer.merge(&index.searchable_segment_ids()?).wait()?;
    let merged_snapshot = tantivy::SegmentReader::open(&index.searchable_segments()?.remove(0))?;
    let merged = Reader::open(&merged_snapshot)?;
    check_model(&merged, &model)?;
    let ids = merged.segment.fast_fields().u64("id")?;
    assert_eq!(
        (0..6)
            .map(|parent| ids.first(parent).unwrap())
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4, 5]
    );
    assert_eq!(plugin.stats.lock().unwrap().merge_mappings[2], 1);
    Ok(())
}

#[test]
fn randomized_lifecycle_matches_tuple_oracle() -> tantivy::Result<()> {
    use rand::{Rng, SeedableRng};
    let mut rng = rand::rngs::StdRng::seed_from_u64(0x524144444c45);
    let mut mappings = [0; 3];
    for trial in 0..18 {
        let (index, plugin) = make_index(trial % 3 == 2)?;
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        let mut model = BTreeMap::new();
        let mut deleted = 0;
        for batch in 0..3 {
            for ordinal in 0..6 {
                let id = ordinal * 3 + batch;
                let mut rows = Vec::new();
                for _ in 0..rng.random_range(0..6) {
                    let year = rng
                        .random_bool(0.65)
                        .then(|| [0, 2019, 2020, u64::MAX][rng.random_range(0..4)]);
                    let crop = rng
                        .random_bool(0.65)
                        .then(|| ["", "red", "blue", "🦀"][rng.random_range(0..4)]);
                    rows.push(row(year, crop));
                }
                writer.add_document(document(&index.schema(), id, id, &rows))?;
                model.insert(id, rows);
            }
            writer.commit()?;
        }
        if trial % 3 != 0 {
            for &id in model.keys() {
                if rng.random_bool(0.3) {
                    writer.delete_term(Term::from_field_u64(index.schema().get_field("id")?, id));
                    deleted += 1;
                }
            }
            writer.commit()?;
        }
        for segment in index.searchable_segments()? {
            check_model(
                &Reader::open(&tantivy::SegmentReader::open(&segment)?)?,
                &model,
            )?;
        }
        writer.merge(&index.searchable_segment_ids()?).wait()?;
        let merged_snapshot =
            tantivy::SegmentReader::open(&index.searchable_segments()?.remove(0))?;
        let merged = Reader::open(&merged_snapshot)?;
        assert_eq!(merged.segment.max_doc(), 18 - deleted);
        check_model(&merged, &model)?;
        for (total, &observed) in mappings
            .iter_mut()
            .zip(&plugin.stats.lock().unwrap().merge_mappings)
        {
            *total += observed;
        }
    }
    assert!(
        mappings.iter().all(|&count| count > 0),
        "all three merge mapping types must execute: {mappings:?}"
    );
    Ok(())
}

fn direct_segment(
    rows: &[InputRows],
    permutation: Option<Vec<u32>>,
) -> tantivy::Result<tantivy::Segment> {
    use tantivy::indexer::{AddOperation, DocIdMapping, SegmentWriter};
    let settings = IndexSettings {
        manual_doc_id_mapping: permutation.is_some(),
        ..Default::default()
    };
    let index = Index::builder()
        .schema(schema())
        .settings(settings)
        .register_plugin(Arc::new(Plugin::new(&schema())?))
        .create_in_ram()?;
    let segment = index.new_segment();
    let mut writer = SegmentWriter::for_segment(15_000_000, segment.clone())?;
    for (parent, rows) in rows.iter().enumerate() {
        writer.add_document(AddOperation {
            opstamp: parent as u64,
            document: document(&index.schema(), parent as u64, parent as u64, rows),
        })?;
    }
    match permutation {
        Some(permutation) => {
            writer.finalize_with_doc_id_mapping(&DocIdMapping::new_permutation(permutation)?)?;
        }
        None => {
            writer.finalize()?;
        }
    }
    Ok(segment.with_max_doc(rows.len() as u32))
}

#[test]
fn deterministic_bytes_manual_shuffle_and_empty_populations() -> tantivy::Result<()> {
    for rows in [vec![], vec![vec![], vec![], vec![]], hostile()] {
        let permutation: Vec<_> = (0..rows.len() as u32).rev().collect();
        let first_snapshot =
            tantivy::SegmentReader::open(&direct_segment(&rows, Some(permutation.clone()))?)?;
        let first = Reader::open(&first_snapshot)?;
        let second_snapshot =
            tantivy::SegmentReader::open(&direct_segment(&rows, Some(permutation))?)?;
        let second = Reader::open(&second_snapshot)?;
        for (left, right) in first.bundle.files.iter().zip(&second.bundle.files) {
            let mut left = left.to_vec();
            let mut right = right.to_vec();
            left[56..72].fill(0);
            right[56..72].fill(0);
            assert_eq!(left, right);
        }
        let model = rows
            .into_iter()
            .enumerate()
            .map(|(id, rows)| (id as u64, rows))
            .collect();
        check_model(&first, &model)?;
    }
    Ok(())
}

#[test]
fn malformed_and_mixed_bundles_are_rejected() -> tantivy::Result<()> {
    use tantivy::directory::OwnedBytes;

    use super::format::*;
    use super::reader::Bundle;
    let segment = direct_segment(&hostile(), None)?;
    let reader_snapshot = tantivy::SegmentReader::open(&segment)?;
    let reader = Reader::open(&reader_snapshot)?;
    let original: [Vec<u8>; 5] = std::array::from_fn(|file| reader.bundle.files[file].to_vec());
    let open = |files: [Vec<u8>; 5]| {
        Bundle::from_bytes(
            reader.bundle.schema.clone(),
            segment.id(),
            reader.segment.max_doc(),
            files.map(OwnedBytes::new),
        )
    };
    for file in 0..5 {
        for length in [0, 7, HEADER as usize - 1, original[file].len() - 1] {
            let mut changed = original.clone();
            changed[file].truncate(length);
            assert!(
                open(changed).is_err(),
                "truncated component {file} at {length}"
            );
        }
        for byte in [0, 8, 12, 16, 20, 24, 56, 72] {
            let mut changed = original.clone();
            changed[file][byte] ^= 1;
            assert!(open(changed).is_err(), "bad common header {file}:{byte}");
        }
    }
    let reject_u32 = |file: usize, offset: u64, value: u32| {
        let mut changed = original.clone();
        changed[file][offset as usize..offset as usize + 4].copy_from_slice(&value.to_le_bytes());
        assert!(open(changed).is_err(), "bad u32 component {file}:{offset}");
    };
    reject_u32(0, HEADER, 1);
    reject_u32(0, HEADER + 3 * 4, 2); // internal end decreases from three
    reject_u32(1, HEADER, 0); // first observation belongs to parent one, not the empty parent zero
    reject_u32(2, HEADER, u32::MAX);
    reject_u32(3, HEADER + 8, 41);
    reject_u32(4, POSTINGS, reader.bundle.num_rows());
    reject_u32(3, TERM_DIRECTORY + 32, 0);
    for (file, offset) in [
        (2, HEADER + 8),
        (2, HEADER + 16 + 16),
        (3, HEADER),
        (3, HEADER + 16),
        (4, HEADER),
    ] {
        let mut changed = original.clone();
        changed[file][offset as usize..offset as usize + 8]
            .copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(
            open(changed).is_err(),
            "overflowed byte extent {file}:{offset}"
        );
    }
    for (offset, value) in [
        (reader.bundle.columns[0].presence, 2),
        (reader.bundle.columns[0].values + 8, 1),
        (reader.bundle.columns[1].auxiliary, 0xff),
    ] {
        let mut changed = original.clone();
        changed[2][offset as usize] = value;
        assert!(open(changed).is_err(), "bad column payload at {offset}");
    }
    let other_snapshot = tantivy::SegmentReader::open(&direct_segment(&hostile(), None)?)?;
    let other = Reader::open(&other_snapshot)?;
    for file in 0..5 {
        let mut mixed = original.clone();
        mixed[file] = other.bundle.files[file].to_vec();
        assert!(
            open(mixed).is_err(),
            "same schema/counts but another bundle's component {file}"
        );
    }
    let mut wrong_schema = reader.bundle.schema.clone();
    wrong_schema.digest[0] ^= 1;
    assert!(Bundle::from_bytes(
        wrong_schema,
        segment.id(),
        reader.segment.max_doc(),
        original.clone().map(OwnedBytes::new)
    )
    .is_err());
    assert!(Bundle::from_bytes(
        reader.bundle.schema.clone(),
        segment.id(),
        reader.segment.max_doc() + 1,
        original.clone().map(OwnedBytes::new)
    )
    .is_err());
    // Deliberately unaligned borrowed byte views must also decode correctly.
    let unaligned = original.map(|bytes| {
        let mut padded = vec![0];
        padded.extend(bytes);
        let bytes = OwnedBytes::new(padded);
        bytes.slice(1..bytes.len())
    });
    Bundle::from_bytes(
        reader.bundle.schema.clone(),
        segment.id(),
        reader.segment.max_doc(),
        unaligned,
    )?;
    Ok(())
}

#[test]
fn count_and_offset_overflow_and_nonmonotone_merge_fail() -> tantivy::Result<()> {
    use super::format::{add, align64, count32, mul, span};
    use super::merge::Plan;
    struct Population(u32);
    impl RowSource for Population {
        fn num_parents(&self) -> u32 {
            1
        }
        fn row_range(&self, _: u32) -> std::ops::Range<u32> {
            0..self.0
        }
        fn cell(&self, _: usize, _: u32) -> Cell<'_> {
            unreachable!()
        }
    }
    assert!(add(u64::MAX, 1).is_err());
    assert!(mul(u64::MAX, 2).is_err());
    assert!(align64(u64::MAX).is_err());
    assert!(span(&[], u64::MAX, 1).is_err());
    assert!(count32(u64::from(u32::MAX) + 1).is_err());
    let parents = [
        tantivy::DocAddress::new(0, 0),
        tantivy::DocAddress::new(1, 0),
    ];
    assert!(Plan::new(vec![&Population(u32::MAX), &Population(1)], &parents, true).is_err());
    let full = Population(u32::MAX);
    let empty = Population(0);
    let plan = Plan::new(vec![&full, &empty], &parents, true)?;
    assert_eq!(plan.rows, u32::MAX);
    assert_eq!(plan.bases[1][0], Some(u32::MAX));
    let reader_snapshot = tantivy::SegmentReader::open(&direct_segment(&hostile(), None)?)?;
    let reader = Reader::open(&reader_snapshot)?;
    let backwards = [
        tantivy::DocAddress::new(0, 2),
        tantivy::DocAddress::new(0, 1),
    ];
    assert!(Plan::new(vec![&*reader.bundle], &backwards, true).is_err());
    let duplicate = [
        tantivy::DocAddress::new(0, 1),
        tantivy::DocAddress::new(0, 1),
    ];
    assert!(Plan::new(vec![&*reader.bundle], &duplicate, false).is_err());
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct Fault {
    extension: &'static str,
    terminate: bool,
}

#[derive(Clone, Debug)]
struct FaultDirectory {
    inner: tantivy::directory::RamDirectory,
    fault: Arc<std::sync::Mutex<Option<Fault>>>,
}

struct FaultWriter {
    inner: tantivy::directory::WritePtr,
    terminate: bool,
    written: usize,
}

impl std::io::Write for FaultWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if !self.terminate {
            if self.written == 16 {
                return Err(std::io::Error::other("injected component write failure"));
            }
            let len = bytes.len().min(16 - self.written);
            let written = self.inner.write(&bytes[..len])?;
            self.written += written;
            return Ok(written);
        }
        self.inner.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl tantivy::directory::TerminatingWrite for FaultWriter {
    fn terminate_ref(&mut self, token: tantivy::directory::AntiCallToken) -> std::io::Result<()> {
        if self.terminate {
            return Err(std::io::Error::other(
                "injected component termination failure",
            ));
        }
        self.inner.terminate_ref(token)
    }
}

impl tantivy::directory::Directory for FaultDirectory {
    fn get_file_handle(
        &self,
        path: &std::path::Path,
    ) -> Result<Arc<dyn tantivy::directory::FileHandle>, tantivy::directory::error::OpenReadError>
    {
        self.inner.get_file_handle(path)
    }
    fn open_write(
        &self,
        path: &std::path::Path,
    ) -> Result<tantivy::directory::WritePtr, tantivy::directory::error::OpenWriteError> {
        let writer = self.inner.open_write(path)?;
        if let Some(fault) = *self.fault.lock().unwrap() {
            if path
                .extension()
                .is_some_and(|extension| extension == fault.extension)
            {
                return Ok(std::io::BufWriter::new(Box::new(FaultWriter {
                    inner: writer,
                    terminate: fault.terminate,
                    written: 0,
                })));
            }
        }
        Ok(writer)
    }
    fn delete(&self, path: &std::path::Path) -> Result<(), tantivy::directory::error::DeleteError> {
        self.inner.delete(path)
    }
    fn exists(
        &self,
        path: &std::path::Path,
    ) -> Result<bool, tantivy::directory::error::OpenReadError> {
        self.inner.exists(path)
    }
    fn atomic_read(
        &self,
        path: &std::path::Path,
    ) -> Result<Vec<u8>, tantivy::directory::error::OpenReadError> {
        self.inner.atomic_read(path)
    }
    fn atomic_write(&self, path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
        self.inner.atomic_write(path, data)
    }
    fn sync_directory(&self) -> std::io::Result<()> {
        self.inner.sync_directory()
    }
    fn watch(
        &self,
        callback: tantivy::directory::WatchCallback,
    ) -> tantivy::Result<tantivy::directory::WatchHandle> {
        self.inner.watch(callback)
    }
}

#[test]
fn component_write_and_termination_failures_never_publish() -> tantivy::Result<()> {
    use super::format::EXTENSIONS;
    for extension in EXTENSIONS {
        for terminate in [false, true] {
            let directory = FaultDirectory {
                inner: tantivy::directory::RamDirectory::create(),
                fault: Arc::default(),
            };
            let index = Index::builder()
                .schema(schema())
                .register_plugin(Arc::new(Plugin::new(&schema())?))
                .open_or_create(directory.clone())?;
            let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
            writer.set_merge_policy(Box::new(NoMergePolicy));
            writer.add_document(document(
                &index.schema(),
                0,
                0,
                &vec![row(Some(2020), Some("red"))],
            ))?;
            writer.commit()?;
            let before = index.searchable_segment_ids()?;
            *directory.fault.lock().unwrap() = Some(Fault {
                extension,
                terminate,
            });
            writer.add_document(document(
                &index.schema(),
                1,
                1,
                &vec![row(Some(0), Some(""))],
            ))?;
            assert!(
                writer.commit().is_err(),
                "fault must abort {extension}, terminate={terminate}"
            );
            *directory.fault.lock().unwrap() = None;
            assert_eq!(index.searchable_segment_ids()?, before);
            assert_eq!(index.reader()?.searcher().num_docs(), 1);
            Reader::open(&tantivy::SegmentReader::open(
                &index.searchable_segments()?.remove(0),
            )?)?;
        }
    }
    Ok(())
}

#[test]
fn failed_merge_keeps_sources_visible() -> tantivy::Result<()> {
    let directory = FaultDirectory {
        inner: tantivy::directory::RamDirectory::create(),
        fault: Arc::default(),
    };
    let index = Index::builder()
        .schema(schema())
        .register_plugin(Arc::new(Plugin::new(&schema())?))
        .open_or_create(directory.clone())?;
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    for id in 0..2 {
        writer.add_document(document(
            &index.schema(),
            id,
            id,
            &vec![row(Some(2020), Some("red"))],
        ))?;
        writer.commit()?;
    }
    let before = index.searchable_segment_ids()?;
    *directory.fault.lock().unwrap() = Some(Fault {
        extension: "rpost",
        terminate: true,
    });
    assert!(writer.merge(&before).wait().is_err());
    *directory.fault.lock().unwrap() = None;
    assert_eq!(index.searchable_segment_ids()?, before);
    assert_eq!(index.reader()?.searcher().num_docs(), 2);
    for segment in index.searchable_segments()? {
        Reader::open(&tantivy::SegmentReader::open(&segment)?)?;
    }
    Ok(())
}

#[test]
fn malformed_ingestion_is_poisoned_and_unpublished() -> tantivy::Result<()> {
    let bad_rows = [
        vec![vec![(3, Scalar::U64(1)), (3, Scalar::U64(2))]],
        vec![vec![(9, Scalar::U64(1))]],
        vec![vec![(99, Scalar::Str("unknown".into()))]],
    ];
    let mut inputs: Vec<Vec<u8>> = bad_rows
        .iter()
        .map(|rows| serde_json::to_vec(rows).unwrap())
        .collect();
    inputs.extend([
        b"null".to_vec(),
        b"not json".to_vec(),
        b"[[[3,null]]]".to_vec(),
    ]);
    for payload in inputs {
        let (index, _) = make_index(false)?;
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
        let mut doc = document(&index.schema(), 0, 0, &vec![]);
        doc.add_custom(index.schema().get_field("observations")?, &payload);
        writer.add_document(doc)?;
        assert!(writer.commit().is_err());
        assert!(index.searchable_segments()?.is_empty());
    }
    // Direct adapter check also verifies a second call cannot revive a failed writer, and a
    // runtime budget is still a backstop after structural input validation.
    use tantivy::plugin::{PluginWriterContext, SegmentPlugin};
    let (index, plugin) = make_index(false)?;
    let segment = index.new_segment();
    let mut writer = plugin.create_writer(&PluginWriterContext {
        segment: &segment,
        memory_budget_in_bytes: 64,
    })?;
    let doc = document(
        &index.schema(),
        0,
        0,
        &vec![row(None, Some("a long enough input string"))],
    );
    assert!(writer.add_document(0, &doc, &index.schema()).is_err());
    assert!(writer
        .add_document(
            0,
            &document(&index.schema(), 0, 0, &vec![]),
            &index.schema()
        )
        .is_err());
    assert!(writer.serialize(&segment, None).is_err());
    // Empty parents still grow the ownership directory and must obey admission limits.
    let mut writer = plugin.create_writer(&PluginWriterContext {
        segment: &segment,
        memory_budget_in_bytes: 1,
    })?;
    assert!(writer
        .add_document(
            0,
            &document(&index.schema(), 0, 0, &vec![]),
            &index.schema()
        )
        .is_err());
    assert!(index.searchable_segments()?.is_empty());
    Ok(())
}

#[test]
fn reopened_group_preserves_component_data() -> tantivy::Result<()> {
    let directory = tantivy::directory::RamDirectory::create();
    let index = Index::builder()
        .schema(schema())
        .register_plugin(Arc::new(Plugin::new(&schema())?))
        .open_or_create(directory.clone())?;
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
    writer.add_document(document(
        &index.schema(),
        0,
        0,
        &vec![row(Some(0), Some(""))],
    ))?;
    writer.commit()?;
    drop(writer);
    let mut reopened = Index::open(directory.clone())?;
    let raw = reopened.reader()?.searcher();
    let a = Reader::open(raw.segment_reader(0))?;
    let b = Reader::open(raw.segment_reader(0))?;
    assert!(!std::ptr::eq(&*a.bundle, &*b.bundle));

    reopened.register_plugin(Arc::new(Plugin::new(&schema())?));
    let searcher = reopened.reader()?.searcher();
    let segment = searcher.segment_reader(0);
    let cloned = segment.clone();
    let first = Reader::open(segment)?;
    let second = Reader::open(&cloned)?;
    assert!(std::ptr::eq(&*first.bundle, &*second.bundle));
    for ext in super::format::EXTENSIONS {
        let retained = segment
            .plugin_reader::<super::reader::ValidatedGroup>(ext)?
            .unwrap();
        assert!(std::ptr::eq(&*first.bundle, &retained.0));
    }
    let other = Reader::open(segment)?;
    assert!(other.project(&first.all()).is_err());
    assert!(first.all().intersect(&other.all()).is_err());
    assert_eq!(first.project(&first.all())?, [0]);

    // A registered but incompatible owner must not silently use the decoder above.
    for wrong_type in [false, true] {
        let mut wrong = Index::open(directory.clone())?;
        wrong.register_plugin(Arc::new(IncompatibleOwner(wrong_type)));
        let searcher = wrong.reader()?.searcher();
        assert!(Reader::open(searcher.segment_reader(0)).is_err());
    }
    Ok(())
}

struct IncompatibleOwner(bool);

impl tantivy::SegmentPlugin for IncompatibleOwner {
    fn extensions(&self) -> &[&str] {
        &super::format::EXTENSIONS
    }

    fn capture_reader(
        &self,
        ctx: &mut tantivy::PluginReaderContext<'_>,
    ) -> tantivy::Result<Option<tantivy::PendingPluginReader>> {
        if !self.0 {
            return Ok(None);
        }
        for ext in self.extensions() {
            ctx.open_read(ext)?;
        }
        Ok(Some(Box::new(|| Ok(Arc::new(())))))
    }

    fn create_writer(
        &self,
        _: &tantivy::PluginWriterContext,
    ) -> tantivy::Result<Box<dyn tantivy::PluginWriter>> {
        unreachable!()
    }

    fn merge(&self, _: tantivy::PluginMergeContext) -> tantivy::Result<()> {
        unreachable!()
    }
}

/// Separate build and merge processes make the measured process RSS attributable to one phase.
/// This is also the inspection command for the retained five-file segments; it never overwrites
/// an existing build destination. The ordinary suite does not create filesystem artifacts.
#[cfg(feature = "mmap")]
#[test]
#[ignore = "requires RADDLE_LIFECYCLE_DIR and an explicit build, merge or inspect phase"]
fn inspect_segment_and_memory() -> tantivy::Result<()> {
    let path = std::env::var_os("RADDLE_LIFECYCLE_DIR")
        .ok_or_else(|| super::invalid("set RADDLE_LIFECYCLE_DIR"))?;
    let path = std::path::PathBuf::from(path);
    let phase = std::env::var("RADDLE_PHASE").unwrap_or_else(|_| "inspect".into());
    let plugin = Arc::new(Plugin::new(&schema())?);
    let index = match phase.as_str() {
        "build" => {
            std::fs::create_dir_all(&path)?;
            if std::fs::read_dir(&path)?.next().is_some() {
                return Err(super::invalid("build destination must be empty").into());
            }
            let settings = IndexSettings {
                sort_by_field: Some(IndexSortByField {
                    field: "sort".into(),
                    order: Order::Asc,
                }),
                ..Default::default()
            };
            let index = Index::builder()
                .schema(schema())
                .settings(settings)
                .register_plugin(plugin.clone())
                .create_in_dir(&path)?;
            let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
            writer.set_merge_policy(Box::new(NoMergePolicy));
            let group = crate::Group::from_schema(&index.schema())?;
            let year = group.u64_field("year")?;
            let crop = group.string_field("crop")?;
            for batch in 0..3 {
                for ordinal in (0..256).rev() {
                    let id = ordinal * 3 + batch;
                    let mut rows = Vec::new();
                    for row_id in 0..128 {
                        let mut row = group.row();
                        row.set_u64(year, 2019 + row_id % 3)?;
                        row.set_str(crop, ["red", "blue", "", "wheat"][row_id as usize % 4])?;
                        rows.push(row);
                    }
                    let mut doc = document(&index.schema(), id, id, &vec![]);
                    group.attach(&mut doc, rows)?;
                    writer.add_document(doc)?;
                }
                writer.commit()?;
            }
            drop(writer);
            index
        }
        "merge" | "inspect" => {
            let mut index = Index::open_in_dir(&path)?;
            index.register_plugin(plugin.clone());
            if phase == "merge" {
                let sources = index.searchable_segments()?;
                if sources.len() < 2
                    || sources
                        .iter()
                        .map(|source| source.meta().max_doc())
                        .sum::<u32>()
                        != 768
                {
                    return Err(super::invalid(
                        "merge phase expects the original 768-parent build across multiple \
                         segments",
                    )
                    .into());
                }
                println!("merge_source_segments={}", sources.len());
                let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
                writer.set_merge_policy(Box::new(NoMergePolicy));
                for id in (0..768).step_by(13) {
                    writer.delete_term(Term::from_field_u64(index.schema().get_field("id")?, id));
                }
                writer.commit()?;
                writer.merge(&index.searchable_segment_ids()?).wait()?;
                drop(writer);
            }
            index
        }
        _ => return Err(super::invalid("phase must be build, merge or inspect").into()),
    };
    for segment in index.searchable_segments()? {
        let reader_snapshot = tantivy::SegmentReader::open(&segment)?;
        let reader = Reader::open(&reader_snapshot)?;
        let digest = reader
            .bundle
            .schema
            .digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        println!(
            "segment={} parents={} live={} rows={} terms={} schema_sha256={digest}",
            segment.id().uuid_string(),
            reader.segment.max_doc(),
            reader.segment.num_docs(),
            reader.bundle.num_rows(),
            reader.bundle.num_terms
        );
        for (extension, file) in super::format::EXTENSIONS.iter().zip(&reader.bundle.files) {
            println!("  {extension} logical_bytes={}", file.len());
        }
        if phase != "inspect" {
            assert_eq!(reader.bundle.num_rows(), reader.segment.max_doc() * 128);
        }
        if phase == "merge" {
            assert_eq!(reader.segment.max_doc(), 708);
        }
    }
    println!(
        "phase={phase} accounted_memory={:?}",
        plugin.stats.lock().unwrap()
    );
    Ok(())
}

#[test]
fn old_executable_golden_bytes_match() -> tantivy::Result<()> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v0-old");
    for name in ["zero", "empty", "hostile"] {
        let fixture: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join(name).join("fixture.json"))?).unwrap();
        let rows: Vec<InputRows> = serde_json::from_value(fixture["tuples"].clone()).unwrap();
        let permutation = serde_json::from_value(fixture["permutation"].clone()).unwrap();
        let segment = direct_segment(&rows, Some(permutation))?;
        // Construction validates each actual UUID before normalization for the byte comparison.
        let reader_snapshot = tantivy::SegmentReader::open(&segment)?;
        let reader = Reader::open(&reader_snapshot)?;
        assert_eq!(
            serde_json::json!(reader.bundle.schema.digest),
            fixture["schema_sha256"]
        );
        for (ext, bytes) in super::format::EXTENSIONS.iter().zip(&reader.bundle.files) {
            let mut normalized = bytes.to_vec();
            normalized[56..72].fill(0);
            assert_eq!(
                normalized,
                std::fs::read(root.join(name).join(format!("normalized.{ext}")))?,
                "{name}.{ext}"
            );
        }
    }
    Ok(())
}
