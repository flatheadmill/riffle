//! Independent, disposable combined profile. Never opens a named-places index.
//! OSM fixtures © OpenStreetMap contributors (ODbL), via Geofabrik; see docs/exists.md.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::time::Instant;

use raddle::{Child, Group, GroupReader};
use riffle::query::{ExistsPlan, QueryParser, RowPredicate as Row, SpatialPredicate, SpatialQuery};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tantivy::collector::DocSetCollector;
use tantivy::index::SegmentComponent;
use tantivy::indexer::NoMergePolicy;
use tantivy::query::{AllQuery, BooleanQuery, Occur, Query};
use tantivy::schema::{Field, Schema, Value as _, STORED, STRING};
use tantivy::{Index, IndexWriter, Searcher, TantivyDocument, TantivyError, Term};

mod common;

type Ids = BTreeSet<String>;
const DELETE: [&str; 2] = ["osm:n357080717", "fixture:true"];
const APPEND: &str = "fixture:appended";
const CROSS: &str = "osm:w172454823";
const SAME: &str = "tags:$exists(key:amenity AND value:school)";
const SEPARATE: &str = "tags:$exists(key:amenity) AND tags:$exists(value:school)";

#[derive(Deserialize)]
struct Feature {
    geometry: Value,
    properties: BTreeMap<String, String>,
    source: Source,
}

#[derive(Deserialize)]
struct Source {
    entity: String,
}

impl Feature {
    fn id(&self) -> String {
        format!("osm:{}", self.source.entity)
    }
}

// Direct map lookups on the input, not queries, stored documents or Raddle rows.
#[derive(Default)]
struct Oracle {
    all: Ids,
    same: Ids,
    separate: Ids,
}

impl Oracle {
    fn scan(features: &[Feature]) -> Self {
        let mut expected = Self::default();
        for feature in features {
            let tags = &feature.properties;
            assert!(expected.all.insert(feature.id()));
            if tags.get("amenity").is_some_and(|v| v == "school") {
                expected.same.insert(feature.id());
            }
            if tags.contains_key("amenity") && tags.values().any(|v| v == "school") {
                expected.separate.insert(feature.id());
            }
        }
        assert!(!expected.same.contains(CROSS) && expected.separate.contains(CROSS));
        expected.all.extend(
            [
                "fixture:true",
                "fixture:split",
                "fixture:empty-group",
                "fixture:empty-row",
                "fixture:duplicate",
            ]
            .map(str::to_owned),
        );
        expected
            .same
            .extend(["fixture:true", "fixture:duplicate"].map(str::to_owned));
        expected
            .separate
            .extend(["fixture:true", "fixture:split", "fixture:duplicate"].map(str::to_owned));
        expected
    }

    fn delete(&mut self) {
        for id in DELETE {
            assert!(self.all.remove(id));
            assert!(self.same.remove(id));
            assert!(self.separate.remove(id));
        }
    }
}

fn populate(index: &Index, features: &[Feature]) -> tantivy::Result<TantivyDocument> {
    let schema = index.schema();
    let source_id = schema.get_field("source_id")?;
    let geometry = schema.get_field("geometry")?;
    let group = Group::from_schema(&schema)?;
    let key = group.string_field("key")?;
    let value = group.string_field("value")?;
    let pair = |k: &str, v: &str| -> tantivy::Result<_> {
        let mut row = group.row();
        row.set_str(key, k)?;
        row.set_str(value, v)?;
        Ok(row)
    };
    let document = |id: &str, shape: &Value, rows: Vec<raddle::Row>| -> tantivy::Result<_> {
        let mut doc = TantivyDocument::new();
        doc.add_text(source_id, id);
        doc.add_custom(geometry, &serde_json::to_vec(shape)?);
        group.attach(&mut doc, rows)?;
        Ok(doc)
    };
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 50_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    for batch in features.chunks(256) {
        for feature in batch {
            let rows = feature
                .properties
                .iter()
                .map(|(k, v)| pair(k, v))
                .collect::<tantivy::Result<_>>()?;
            writer.add_document(document(&feature.id(), &feature.geometry, rows)?)?;
        }
        writer.commit()?;
    }
    // These parents cannot all be represented by OSM maps. Keep them distinct
    // even where the two scoped queries observe the same absence.
    let school = || pair("amenity", "school");
    let point = json!({"type":"Point","coordinates":[0.0,0.0]});
    for (id, rows) in [
        ("fixture:true", vec![school()?]),
        (
            "fixture:split",
            vec![pair("amenity", "cafe")?, pair("name", "school")?],
        ),
        ("fixture:empty-group", vec![]),
        ("fixture:empty-row", vec![group.row()]),
        ("fixture:duplicate", vec![school()?, school()?]),
    ] {
        writer.add_document(document(id, &point, rows)?)?;
    }
    writer.commit()?;
    writer.wait_merging_threads()?;
    // Commit this additional matching control only after reopening.
    document(APPEND, &point, vec![school()?])
}

fn hits(searcher: &Searcher, id: Field, query: &dyn Query) -> tantivy::Result<Ids> {
    let mut ids = Ids::new();
    for address in searcher.search(query, &DocSetCollector)? {
        let doc: TantivyDocument = searcher.doc(address)?;
        assert!(ids.insert(doc.get_first(id).unwrap().as_str().unwrap().to_owned()));
    }
    Ok(ids)
}

fn check(index: &Index, expected: &Oracle, raddle_first: bool, stage: &str) -> tantivy::Result<()> {
    let searcher = index.reader()?.searcher();
    let segments = searcher.segment_readers();
    if matches!(stage, "merged" | "collected" | "final") {
        assert_eq!(segments.len(), 1);
    } else {
        assert!(segments.len() >= 2);
    }

    // A standalone validation pass. The adapter's actual scorers still open
    // their own group readers. These are not timings for predicates or ranking.
    let mut samples = vec![];
    for segment in segments {
        let start = Instant::now();
        let reader = GroupReader::open(segment)?;
        let elapsed = start.elapsed().as_nanos();
        samples
            .push(json!({"open_ns":elapsed, "rows":reader.num_rows(), "live":segment.num_docs()}));
    }
    let schema = index.schema();
    let id = schema.get_field("source_id")?;
    let key = Row::equal("key", "amenity");
    let value = Row::equal("value", "school");
    let same = ExistsPlan::resolve(&schema, "tags", [key.clone(), value.clone()])?;
    let separate = BooleanQuery::intersection(vec![
        Box::new(ExistsPlan::resolve(&schema, "tags", [key])?),
        Box::new(ExistsPlan::resolve(&schema, "tags", [value])?),
    ]);
    let actual = hits(&searcher, id, &same)?;
    assert_eq!(hits(&searcher, id, &AllQuery)?, expected.all);
    assert_eq!(actual, expected.same);
    assert_eq!(hits(&searcher, id, &separate)?, expected.separate);
    // Parent exclusion, not row negation: both kinds of empty parent survive.
    let without = BooleanQuery::new(vec![
        (Occur::Must, Box::new(AllQuery)),
        (Occur::MustNot, Box::new(same.clone())),
    ]);
    assert_eq!(
        hits(&searcher, id, &without)?,
        &expected.all - &expected.same
    );

    // The real point from the first source batch is near Jane Addams School.
    // Check it before and after deletion, including after compaction.
    let near_school = SpatialQuery::with_predicate(
        schema.get_field("geometry")?,
        vec![
            [-96.761, 43.559],
            [-96.759, 43.559],
            [-96.759, 43.561],
            [-96.761, 43.561],
        ],
        SpatialPredicate::Intersects,
    );
    let nearby = BooleanQuery::intersection(vec![Box::new(near_school), Box::new(same.clone())]);
    assert_eq!(
        hits(&searcher, id, &nearby)?.contains(DELETE[0]),
        expected.same.contains(DELETE[0])
    );

    // Only the synthetic controls are near (0,0). Intersect S2 and the
    // projected parent membership, not S2 parent IDs and raw observation IDs.
    let spatial = SpatialQuery::with_predicate(
        schema.get_field("geometry")?,
        vec![[-1., -1.], [1., -1.], [1., 1.], [-1., 1.]],
        SpatialPredicate::Intersects,
    );
    let both = BooleanQuery::intersection(vec![Box::new(spatial), Box::new(same)]);
    let controls: Ids = expected
        .same
        .iter()
        .filter(|id| id.starts_with("fixture:"))
        .cloned()
        .collect();
    assert_eq!(hits(&searcher, id, &both)?, controls);

    // The same stable-ID oracle and lifecycle apply to the language surface.
    let parser = QueryParser::for_index(index, vec![]);
    let search = |text: &str| hits(&searcher, id, &*parser.parse_query(text).unwrap());
    assert_eq!(search(SAME)?, expected.same);
    assert_eq!(search(SEPARATE)?, expected.separate);
    assert_eq!(
        search(&format!("* AND -{SAME}"))?,
        &expected.all - &expected.same
    );
    let split = r#"source_id:"fixture:split""#;
    let split_id = Ids::from(["fixture:split".into()]);
    assert_eq!(
        search(&format!("{SAME} OR {split}"))?,
        &expected.same | &split_id
    );
    assert_eq!(search(&format!("{split} AND {SEPARATE}"))?, split_id);
    assert_eq!(
        search(&format!(
            "{SAME} AND geometry:$intersects(-1 -1, 1 -1, 1 1, -1 1)"
        ))?,
        controls
    );

    // The split parent and the true controls are colocated, but disjoint.
    // Copying an outer condition into the inner population would empty the join.
    let join = |outer: &str, inner: &str| {
        search(&format!(
            "{outer} AND geometry:$within(1km, $query({inner}))"
        ))
    };
    assert_eq!(join(SAME, split)?, controls);
    assert_eq!(join(split, SAME)?, split_id);
    assert!(join(split, &format!("{split} AND {SAME}"))?.is_empty());

    println!(
        "exists-stage {}",
        json!({"stage":stage,"created_raddle_first":raddle_first,
        "segments":samples,"same":actual.len(),"separate":expected.separate.len()})
    );
    Ok(())
}

fn component_paths(index: &Index) -> tantivy::Result<Vec<PathBuf>> {
    let meta = index.load_metas()?;
    let mut paths = Vec::new();
    for segment in &meta.segments {
        for ext in &meta.persisted_custom_extensions {
            paths.push(segment.relative_path(SegmentComponent::Custom(ext.clone())));
        }
    }
    Ok(paths)
}

fn lifecycle(features: &[Feature]) -> tantivy::Result<()> {
    let mut builder = Schema::builder();
    let id = builder.add_text_field("source_id", STRING | STORED);
    builder.add_custom_field("geometry", "spatial", json!({"index":"sphere"}));
    Group::add_to_schema(
        &mut builder,
        "tags",
        [
            Child::string(1, "key", true),
            Child::string(2, "value", true),
        ],
    )?;
    let schema = builder.build();
    for first in [true, false] {
        let directory = tempfile::tempdir()?;
        let mut expected = Oracle::scan(features);
        if first {
            println!(
                "exists-oracle {}",
                json!({"same":expected.same, "split_only":&expected.separate - &expected.same})
            );
        }
        let path = directory.path();
        let create_order = common::combined(first);
        let reverse = common::combined(!first);
        let append = {
            let index = riffle::create_index_with_plugins(path, schema.clone(), &create_order)?;
            let append = populate(&index, features)?;
            check(&index, &expected, first, "created")?;
            append
        };
        // The spatial-only wrappers must refuse before either component
        // can be read. A subsequent correct reopen still sees every row.
        assert!(matches!(
            riffle::open_index(path),
            Err(TantivyError::MissingPlugin(_))
        ));
        assert!(matches!(
            riffle::open_opaque_index(path),
            Err(TantivyError::MissingPlugin(_))
        ));
        {
            let index = riffle::open_index_with_plugins(path, &reverse)?;
            check(&index, &expected, first, "reopened")?;
            let mut writer: IndexWriter = index.writer_with_num_threads(1, 50_000_000)?;
            writer.set_merge_policy(Box::new(NoMergePolicy));
            writer.add_document(append)?;
            writer.commit()?;
            for ids in [
                &mut expected.all,
                &mut expected.same,
                &mut expected.separate,
            ] {
                assert!(ids.insert(APPEND.to_owned()));
            }
            check(&index, &expected, first, "appended")?;
            for source in DELETE {
                writer.delete_term(Term::from_field_text(id, source));
            }
            writer.commit()?;
            expected.delete();
            check(&index, &expected, first, "deleted")?;
        }
        {
            let index = riffle::open_index_with_plugins(path, create_order)?;
            check(&index, &expected, first, "deleted-reopened")?;
            let mut writer: IndexWriter = index.writer_with_num_threads(1, 50_000_000)?;
            writer.set_merge_policy(Box::new(NoMergePolicy));
            let old = component_paths(&index)?;
            assert!(!old.is_empty() && old.iter().all(|p| path.join(p).is_file()));
            writer.merge(&index.searchable_segment_ids()?).wait()?;
            check(&index, &expected, first, "merged")?;
            writer.garbage_collect_files().wait()?;
            writer.wait_merging_threads()?;
            assert!(old.iter().all(|p| !path.join(p).exists()));
            assert!(component_paths(&index)?
                .iter()
                .all(|p| path.join(p).is_file()));
            check(&index, &expected, first, "collected")?;
        }
        check(
            &riffle::open_index_with_plugins(path, reverse)?,
            &expected,
            first,
            "final",
        )?;
    }
    Ok(())
}

#[test]
fn school_tag_fixture() -> tantivy::Result<()> {
    let features = include_str!("fixtures/school-tags.jsonl")
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;
    lifecycle(&features)
}

#[test]
#[ignore = "requires RIFFLE_SD_CORPUS pointing at the historical South Dakota conversion"]
fn school_tag_profile() -> tantivy::Result<()> {
    let corpus = std::path::PathBuf::from(std::env::var_os("RIFFLE_SD_CORPUS").unwrap());
    let mut file = BufReader::new(std::fs::File::open(corpus.join("features.geojsonseq"))?);
    let mut hash = Sha256::new();
    let mut line = Vec::new();
    let mut features = vec![];
    // Complete scan, bounded output: any property equal to "school", not just
    // the amenity key. No named-places fields or search results are inputs.
    while file.read_until(b'\n', &mut line)? != 0 {
        hash.update(&line);
        let feature: Feature = serde_json::from_slice(line.strip_prefix(b"\x1e").unwrap())?;
        if feature.properties.values().any(|v| v == "school") {
            features.push(feature);
        }
        line.clear();
    }
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "fa99b9ea46bd10bd4e6ca8d544b6175c194a176ecee57dc626467ed3f2242df9"
    );
    assert_eq!(features.len(), 1339);
    lifecycle(&features)
}
