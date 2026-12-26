use std::collections::BTreeSet;

use raddle::{Child, Group, GroupReader};
use riffle::query::{SpatialPredicate, SpatialQuery};
use tantivy::collector::DocSetCollector;
use tantivy::indexer::NoMergePolicy;
use tantivy::schema::{Field, Schema, FAST, INDEXED};
use tantivy::{Index, IndexWriter, TantivyDocument, Term};

mod common;

fn check_order(index: &Index, raddle_first: bool) {
    let plugins = index.custom_plugins();
    assert_eq!(plugins.len(), 2);
    let spatial_position = usize::from(raddle_first);
    assert_eq!(
        plugins[spatial_position].extensions(),
        riffle::spatial_plugin().extensions()
    );
}

fn answers(index: &Index, geometry: Field) -> tantivy::Result<(BTreeSet<u64>, BTreeSet<u64>)> {
    let searcher = index.reader()?.searcher();
    let group = Group::from_schema(&index.schema())?;
    let year = group.u64_field("year")?;
    let crop = group.string_field("crop")?;
    let mut nested = BTreeSet::new();
    for snapshot in searcher.segment_readers() {
        let reader = GroupReader::open(snapshot)?;
        let both = reader
            .range(year, 2020..=2020)?
            .intersect(&reader.equal(crop, "red")?)?;
        let ids = snapshot.fast_fields().u64("id")?;
        for parent in reader.project(&both)? {
            nested.insert(ids.first(parent).unwrap());
        }
    }
    let query = SpatialQuery::with_predicate(
        geometry,
        vec![[-1.0, -1.0], [3.0, -1.0], [3.0, 3.0], [-1.0, 3.0]],
        SpatialPredicate::Intersects,
    );
    let mut spatial = BTreeSet::new();
    for address in searcher.search(&query, &DocSetCollector)? {
        spatial.insert(
            searcher
                .segment_reader(address.segment_ord)
                .fast_fields()
                .u64("id")?
                .first(address.doc_id)
                .unwrap(),
        );
    }
    Ok((nested, spatial))
}

#[test]
fn sphere_and_raddle_coexist_through_reopen_deletes_merge_and_gc() -> tantivy::Result<()> {
    for raddle_first in [false, true] {
        let directory = tempfile::tempdir()?;
        let mut builder = Schema::builder();
        let id_field = builder.add_u64_field("id", FAST | INDEXED);
        let geometry =
            builder.add_custom_field("geometry", "spatial", serde_json::json!({"index":"sphere"}));
        Group::add_to_schema(
            &mut builder,
            "observations",
            [Child::u64(3, "year"), Child::string(9, "crop", true)],
        )?;
        let schema = builder.build();
        let group = Group::from_schema(&schema)?;
        let year = group.u64_field("year")?;
        let crop = group.string_field("crop")?;
        {
            let index = riffle::create_index_with_plugins(
                directory.path(),
                schema.clone(),
                common::combined(raddle_first),
            )?;
            check_order(&index, raddle_first);
            let mut writer: IndexWriter = index.writer_with_num_threads(1, 50_000_000)?;
            writer.set_merge_policy(Box::new(NoMergePolicy));
            for id in 0..4 {
                let mut doc = TantivyDocument::new();
                doc.add_u64(id_field, id);
                let x = if id % 2 == 0 { 0.0 } else { 20.0 };
                let polygon = serde_json::json!({"type":"Polygon","coordinates":[[[x,0.0],[x+2.0,0.0],[x+2.0,2.0],[x,2.0],[x,0.0]]]});
                doc.add_custom(geometry, &serde_json::to_vec(&polygon)?);
                let mut rows = Vec::new();
                if id == 0 {
                    let mut a = group.row();
                    a.set_u64(year, 2020)?;
                    let mut b = group.row();
                    b.set_str(crop, "red")?;
                    rows.extend([a, b]);
                } else if id < 3 {
                    let mut row = group.row();
                    row.set_u64(year, 2020)?;
                    row.set_str(crop, "red")?;
                    rows.push(row);
                }
                group.attach(&mut doc, rows)?;
                writer.add_document(doc)?;
                if id % 2 == 1 {
                    writer.commit()?;
                }
            }
            assert_eq!(index.searchable_segment_ids()?.len(), 2);
            assert_eq!(
                answers(&index, geometry)?,
                (BTreeSet::from([1, 2]), BTreeSet::from([0, 2]))
            );
        }
        // Reverse registration on reopen; the required set is unchanged.
        let reopened =
            riffle::open_index_with_plugins(directory.path(), common::combined(!raddle_first))?;
        check_order(&reopened, !raddle_first);
        assert_eq!(
            answers(&reopened, geometry)?,
            (BTreeSet::from([1, 2]), BTreeSet::from([0, 2]))
        );
        let mut writer: IndexWriter = reopened.writer_with_num_threads(1, 50_000_000)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        writer.delete_term(Term::from_field_u64(id_field, 2));
        writer.commit()?;
        assert_eq!(
            answers(&reopened, geometry)?,
            (BTreeSet::from([1]), BTreeSet::from([0]))
        );
        writer.merge(&reopened.searchable_segment_ids()?).wait()?;
        writer.garbage_collect_files().wait()?;
        drop(writer);
        assert_eq!(reopened.searchable_segment_ids()?.len(), 1);
        assert_eq!(
            answers(&reopened, geometry)?,
            (BTreeSet::from([1]), BTreeSet::from([0]))
        );
        drop(reopened);
        let final_index =
            riffle::open_index_with_plugins(directory.path(), common::combined(raddle_first))?;
        assert_eq!(
            answers(&final_index, geometry)?,
            (BTreeSet::from([1]), BTreeSet::from([0]))
        );
    }
    Ok(())
}
