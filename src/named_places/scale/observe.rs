//! Separate phase processes. Evidence is published only after the checks pass.
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

use raddle::{Group, GroupReader};
use riffle::composition::validate;
use riffle::query::{PlanNode, QueryParser, SpatialExecutor, SpatialRelation};
use riffle::spatial::measure::Counts as SpatialCounts;
use serde_json::{json, Value};
use tantivy::collector::{Count, DocSetCollector};
use tantivy::directory::Directory;
use tantivy::query::Query;
use tantivy::schema::Value as _;
use tantivy::{Index, ReloadPolicy, Searcher, TantivyDocument};

use super::{
    ns, open, plugins, population, profile, source, support, writer, Fields, Ids, Receipt, Result,
};

const SAME: &str = "tags:$exists(key:amenity AND value:school)";
const SEPARATE: &str = "tags:$exists(key:amenity) AND tags:$exists(value:school)";
const MIXED: &str = r#"tags:$exists(key:leisure AND value:park) AND label:$fuzzy("Riversdie Park") AND geometry:$within(200ft, $query(label:$fuzzy("Jmaes River")))"#;
const I90: &str =
    r#"shape:line AND tags:$exists(key:highway AND value:motorway) AND route_ref:"I 90""#;
const FUZZY: &str = r#"label:$fuzzy("Elementray")"#;
const POWER: &str = "tags:$exists(key:power AND value:pole)";
const REPEATS: usize = 3;
const CAP: usize = 10_000;

#[derive(Default)]
pub(super) struct Usage {
    user_us: u64,
    sys_us: u64,
    peak_bytes: u64,
}

#[cfg(unix)]
pub(super) fn usage() -> Result<Usage> {
    let mut raw = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage initializes the pointed-to rusage on success only.
    let r = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, raw.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        raw.assume_init()
    };
    let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
    Ok(Usage {
        user_us: micros(r.ru_utime),
        sys_us: micros(r.ru_stime),
        peak_bytes: r.ru_maxrss as u64 * if cfg!(target_os = "macos") { 1 } else { 1024 },
    })
}

#[cfg(not(unix))]
pub(super) fn usage() -> Result<Usage> {
    Ok(Usage::default())
}

pub(super) fn process() -> Result<Value> {
    let u = usage()?;
    Ok(if cfg!(unix) {
        json!({"user_us":u.user_us,"sys_us":u.sys_us,"peak_rss_bytes":u.peak_bytes})
    } else {
        Value::Null
    })
}

fn inventory(dir: &Path, index: &Index) -> Result<Value> {
    let mut components: BTreeMap<String, u64> = BTreeMap::new();
    let mut total = 0;
    let mut files = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let bytes = entry.metadata()?.len();
        total += bytes;
        if let Some(ext) = entry.path().extension().and_then(|ext| ext.to_str()) {
            if !matches!(ext, "json" | "lock") {
                *components.entry(ext.to_owned()).or_default() += bytes;
                files += 1;
            }
        }
    }
    Ok(
        json!({"meta_sha256":support::file_sha256(&dir.join("meta.json"))?,
        "segments":population(index)?,"index_bytes":total,"component_files":files,
        "component_bytes":components}),
    )
}

// Count every distinct key on every segment with a single open per segment,
// not one full bundle validation per key. Not part of a timed query.
fn check_keys(searcher: &Searcher, source: &source::Source) -> Result<usize> {
    let key = Group::from_schema(searcher.schema())?.indexed_string_field("key")?;
    let mut counts = source.keys.clone();
    for n in counts.values_mut() {
        *n = 0;
    }
    for segment in searcher.segment_readers() {
        let reader = GroupReader::open(segment)?;
        for (k, n) in &mut counts {
            *n += reader.project(&reader.equal(key, k)?)?.len() as u64;
        }
    }
    if counts != source.keys {
        return Err("source key census mismatch".into());
    }
    Ok(counts.len())
}

// Time only reader construction, then operate on the already-open reader.
// Do not retain any reader across a later end-to-end query or merge.
fn groups(searcher: &Searcher, receipt: &Receipt) -> Result<Value> {
    let group = Group::from_schema(searcher.schema())?;
    let key = group.indexed_string_field("key")?;
    let value = group.indexed_string_field("value")?;
    let (mut open_ns, mut algebra_ns, mut total, mut same) = (0u64, 0u64, 0u64, 0usize);
    let (mut power_ns, mut poles) = (0u64, 0usize);
    let mut segments = BTreeMap::new();
    let mut counts = BTreeMap::new();
    for segment in searcher.segment_readers() {
        let start = Instant::now();
        let reader = GroupReader::open(segment)?;
        let elapsed = ns(start);
        let start = Instant::now();
        let keys = reader.equal(key, "amenity")?;
        let values = reader.equal(value, "school")?;
        let matches = reader.project(&keys.intersect(&values)?)?;
        let lookup = ns(start);
        let start = Instant::now();
        let power = reader.equal(key, "power")?;
        let pole = reader.equal(value, "pole")?;
        let heavy = reader.project(&power.intersect(&pole)?)?;
        let heavy_ns = ns(start);
        power_ns += heavy_ns;
        poles += heavy.len();
        let id = segment.segment_id().uuid_string();
        let rows = u64::from(reader.num_rows());
        segments.insert(
            id.clone(),
            json!({"parents":segment.num_docs(),"rows":rows,
            "open_ns":elapsed,"algebra_ns":lookup,"school":matches.len(),"power_ns":heavy_ns,"poles":heavy.len()}),
        );
        counts.insert(id, rows);
        total += rows;
        open_ns += elapsed;
        algebra_ns += lookup;
        same += matches.len();
    }
    if total != receipt.source.rows
        || same != receipt.source.same.len()
        || poles != receipt.source.poles
    {
        return Err("structural rows or typed same-row population disagree with scan".into());
    }
    if segments.len() > 1 {
        for (batch, parts) in receipt.source.batches.iter().zip(&receipt.segments) {
            if parts.keys().map(|id| counts[id]).sum::<u64>() != batch.rows {
                return Err("batch row count mismatch".into());
            }
        }
    }
    Ok(
        json!({"open_ns":open_ns,"algebra_ns":algebra_ns,"power_ns":power_ns,"rows":total,"segments":segments}),
    )
}

fn verify_ids(
    searcher: &Searcher,
    query: &dyn Query,
    fields: Fields,
    source: &source::Source,
    name: &str,
    expected: &Ids,
) -> Result<()> {
    let mut ids = Ids::new();
    for hit in searcher.search(query, &DocSetCollector)? {
        let doc: TantivyDocument = searcher.doc(hit)?;
        let id = doc
            .get_first(fields.names.identity)
            .and_then(|v| v.as_str())
            .ok_or("missing source ID")?;
        if !ids.insert(id.to_owned()) {
            return Err("duplicate source ID".into());
        }
        if name == "mixed"
            && doc
                .get_first(fields.stored_geometry)
                .and_then(|v| v.as_bytes())
                != Some(source.park_geometry.as_bytes())
        {
            return Err(format!("wrong mixed geometry for {id}").into());
        }
    }
    if &ids != expected {
        return Err(format!(
            "{name}: unexpected IDs {:?}, missing {:?}",
            &ids - expected,
            expected - &ids
        )
        .into());
    }

    Ok(())
}

fn sample(
    searcher: &Searcher,
    query: &dyn Query,
    expected: usize,
    repeats: usize,
) -> Result<Vec<Value>> {
    let mut samples = vec![];
    for _ in 0..repeats {
        let before = usage()?;
        let spatial = SpatialCounts::now();
        let opens = GroupReader::open_count();
        let validations = GroupReader::validation_count();
        let start = Instant::now();
        let count = searcher.search(query, &Count)?;
        let elapsed = ns(start);
        let opens = GroupReader::open_count() - opens;
        let after = usage()?;
        if count != expected {
            return Err("warm query changed count".into());
        }
        samples.push(
            json!({"search_ns":elapsed,"opens":opens,"spatial":spatial.elapsed(),
                "validations":GroupReader::validation_count() - validations,
                "user_us":after.user_us-before.user_us,
                "sys_us":after.sys_us-before.sys_us}),
        );
    }

    Ok(samples)
}

fn queries(
    searcher: &Searcher,
    fields: Fields,
    source: &source::Source,
    repeats: usize,
) -> Result<Value> {
    let mut parser = QueryParser::for_index(searcher.index(), vec![fields.names.canonical]);
    parser.register_fuzzy(fields.names, CAP)?;
    let mut results = BTreeMap::new();
    let road = |distance| format!("geometry:$within({distance}m, $query({I90}))");
    let schools = &source.i90;
    let building = "tags:$exists(key:building AND value:school)";
    let negative = format!("{FUZZY} AND -{SAME}");
    let amenity = format!("{FUZZY} AND {SAME}");
    for (name, text, expected) in [
        ("same", SAME.into(), source.same.clone()),
        ("separate", SEPARATE.into(), source.separate.clone()),
        (
            "exclusion",
            format!("{SEPARATE} AND -{SAME}"),
            &source.separate - &source.same,
        ),
        ("mixed", MIXED.into(), Ids::from([source::PARK.to_owned()])),
        ("i90", I90.into(), schools.ways.clone()),
        ("elementray", FUZZY.into(), schools.fuzzy.clone()),
        (
            "same_450",
            format!("{SAME} AND {}", road(450)),
            schools.same.ids(),
        ),
        (
            "separate_450",
            format!("{SEPARATE} AND {}", road(450)),
            schools.separate.ids(),
        ),
        ("amenity_640", amenity, schools.amenity.ids()),
        (
            "building_640",
            format!("{FUZZY} AND {building}"),
            schools.building.ids(),
        ),
        ("excluded_640", negative, schools.excluded.ids()),
        ("all_640", FUZZY.into(), schools.all.ids()),
    ] {
        // The planner extracts root fuzzy before pushing down spatial
        // filters. Give all four partition controls the same typed join;
        // the two without a positive row scope would otherwise probe every
        // geometry. The entire statewide fuzzy population is checked above.
        let typed = name.ends_with("_640");
        let query = if typed {
            Box::new(SpatialExecutor::new(PlanNode::Join {
                field: fields.geometry,
                outer: Box::new(PlanNode::Query(parser.parse_query(&text)?)),
                inner: Box::new(PlanNode::Query(parser.parse_query(I90)?)),
                relation: SpatialRelation::Near(640. / 6_371_000.),
            })) as Box<dyn Query>
        } else {
            parser.parse_query(&text)?
        };
        let text = if typed {
            format!("typed near(640m, outer={text}, inner={I90})")
        } else {
            text
        };
        verify_ids(searcher, &*query, fields, source, name, &expected)?;
        let samples = sample(searcher, &*query, expected.len(), repeats)?;
        eprintln!("{name} {} hits, {}", expected.len(), json!(samples));
        results.insert(
            name,
            json!({"query":text,"typed_outer":typed,"count":expected.len(),"ids":expected,"samples":samples}),
        );
    }
    let power = parser.parse_query(POWER)?;
    if searcher.search(&*power, &Count)? != source.poles {
        return Err("power pair count mismatch".into());
    }
    let samples = sample(searcher, &*power, source.poles, repeats)?;
    // Fetch in document order, outside query timers. Don't put hundreds of
    // thousands of strings in each of the three receipts.
    let mut hits: Vec<_> = searcher
        .search(&*power, &DocSetCollector)?
        .into_iter()
        .collect();
    hits.sort_unstable();
    let mut ids = Vec::with_capacity(hits.len());
    for hit in hits {
        let doc: TantivyDocument = searcher.doc(hit)?;
        ids.push(
            doc.get_first(fields.names.identity)
                .and_then(|v| v.as_str())
                .ok_or("missing source ID")?
                .to_owned(),
        );
    }
    let digest = source::ids_digest(ids);
    if digest != source.pole_ids_sha256 {
        return Err("power=pole IDs disagree with source".into());
    }
    results.insert(
        "power",
        json!({"query":POWER,"count":source.poles,"ids_sha256":digest,"samples":samples}),
    );
    Ok(json!(results))
}

fn load(root: &Path, file: &str) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(root.join(file))?)?)
}

fn check_previous(root: &Path, file: &str, previous: &str) -> Result<Value> {
    let record = load(root, file)?;
    if record["previous_sha256"] != support::file_sha256(&root.join(previous))? {
        return Err(format!("{file} does not match {previous}").into());
    }
    Ok(record)
}

fn publish(root: &Path, file: &str, previous: &str, mut record: Value) -> Result<()> {
    record["previous_sha256"] = json!(support::file_sha256(&root.join(previous))?);
    record["process"] = process()?;
    support::write_json(&root.join(file), &record)?;
    println!("{}", json!({"evidence":file,"process":record["process"]}));
    Ok(())
}

pub(super) fn measure(root: &Path, receipt: &Receipt, after: bool) -> Result<()> {
    let (name, previous) = if after {
        ("after.json", "merge.json")
    } else {
        ("before.json", "receipt.json")
    };
    publish(root, name, previous, probe(root, receipt, after)?)
}

fn probe(root: &Path, receipt: &Receipt, after: bool) -> Result<Value> {
    let dir = root.join("index");
    let legacy = GroupReader::legacy_open_count();
    let spatial = SpatialCounts::now();
    // Prime all files, then time full closed-directory validation and a
    // separate checksum pass on the proven active/managed intersection.
    validate(&dir, plugins(false))?;
    let start = Instant::now();
    validate(&dir, plugins(true))?;
    let validation_ns = ns(start);
    let start = Instant::now();
    let index = open(&dir, receipt, true, after)?;
    let validations = GroupReader::validation_count();
    let initial = SpatialCounts::now();
    let construction = Instant::now();
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    let searcher = reader.searcher();
    let reader_ns = ns(construction);
    let open_ns = ns(start);
    let reader_validations = GroupReader::validation_count() - validations;
    let reader_spatial = initial.elapsed();
    let search = SpatialCounts::now();
    let validations = GroupReader::validation_count();
    let files = inventory(&dir, &index)?;
    if after && files != check_previous(root, "merge.json", "before.json")?["after"] {
        return Err("compacted inventory mismatch".into());
    }
    let start = Instant::now();
    if !index.validate_checksum()?.is_empty() {
        return Err("failed checksum pass".into());
    }
    let checksum_ns = ns(start);
    let checked_keys = check_keys(&searcher, &receipt.source)?;
    groups(&searcher, receipt)?;
    let samples = (0..REPEATS)
        .map(|_| groups(&searcher, receipt))
        .collect::<Result<Vec<_>>>()?;
    let warm = queries(&searcher, profile()?.1, &receipt.source, REPEATS)?;
    let search_validations = GroupReader::validation_count() - validations;
    let search_spatial = search.elapsed();
    // Reload even an unchanged index: it constructs a new set of segment readers.
    let validations = GroupReader::validation_count();
    let before_reload = process()?;
    let reload = SpatialCounts::now();
    let start = Instant::now();
    reader.reload()?;
    let reload_ns = ns(start);
    let reload_validations = GroupReader::validation_count() - validations;
    let reload_spatial = reload.elapsed();
    groups(&reader.searcher(), receipt)?;
    // Cumulative high-water mark while both generations are live, not a
    // measurement of bytes attributable to either plugin or to reload alone.
    let overlap = process()?;
    drop(searcher);
    drop(reader);
    drop(index);
    // Both layouts time the same declaration. Cross-check the full sets
    // under reversed registration outside the timed passes.
    let reverse = open(&dir, receipt, false, after)?;
    queries(
        &reverse.reader()?.searcher(),
        profile()?.1,
        &receipt.source,
        0,
    )?;
    Ok(
        json!({"raddle_first":true,"checked_keys":checked_keys,"inventory":files,
        "index_open_ns":open_ns,"validation_ns":validation_ns,"checksum_ns":checksum_ns,
        "reader_ns":reader_ns,"reload_ns":reload_ns,
        "before_reload":before_reload,"overlap":overlap,
        "spatial":{"reader":reader_spatial,"search":search_spatial,"reload":reload_spatial,
                   "legacy_total":spatial.elapsed().legacy},
        "reader_validations":reader_validations,"reload_validations":reload_validations,
        "search_validations":search_validations,"legacy_opens":GroupReader::legacy_open_count()-legacy,
        "warm_groups":samples,"warm_queries":warm,"reverse_verified":true,"max_candidates":CAP}),
    )
}

// Compare in a dedicated process. Do not use publish(): the original measurements
// and their chain of predecessor digests belong to the baseline executable.
pub(super) fn compare(root: &Path, receipt: &Receipt) -> Result<()> {
    let mut record = probe(root, receipt, true)?;
    let digest = verify_saved(root, receipt, &record["inventory"], &record["warm_queries"])?;
    if record["reader_validations"] != 1
        || record["reload_validations"] != 1
        || record["search_validations"] != 0
        || record["legacy_opens"] != 0
    {
        return Err("expected one validation per compacted reader and none during search".into());
    }
    let per_reader = json!(SpatialCounts {
        readers: 1,
        captures: 3,
        legacy: 0,
        decodes: 3
    });
    let spatial = &record["spatial"];
    if spatial["reader"] != per_reader
        || spatial["reload"] != per_reader
        || spatial["legacy_total"] != 0
        || spatial["search"] != json!(SpatialCounts::default())
    {
        return Err("expected one spatial decode per component at construction only".into());
    }
    record["after_sha256"] = json!(digest);
    record["executable"] = support::executable_record()?;
    record["process"] = process()?;
    record["verified"] = json!(true);
    println!("{record}");
    Ok(())
}

pub(super) fn merge(root: &Path, receipt: &Receipt) -> Result<()> {
    let dir = root.join("index");
    if root.join("merge.json").try_exists()? || root.join("after.json").try_exists()? {
        return Err("output evidence already exists".into());
    }
    let before = check_previous(root, "before.json", "receipt.json")?;
    validate(&dir, plugins(true))?;
    let index = open(&dir, receipt, false, false)?;
    let mut writer = writer(&index)?;
    if inventory(&dir, &index)? != before["inventory"] {
        return Err("stale pre-merge evidence".into());
    }
    let mut retired = index.directory().list_managed_files();
    retired.remove(Path::new("meta.json"));
    let ids = index.searchable_segment_ids()?;
    let before_merge = process()?;
    let spatial = SpatialCounts::now();
    let start = Instant::now();
    writer.merge(&ids).wait()?;
    let merge_ns = ns(start);
    let merge_spatial = spatial.elapsed();
    if merge_spatial.legacy != 0
        || merge_spatial.captures != 3 * merge_spatial.readers
        || merge_spatial.decodes != merge_spatial.captures
    {
        return Err("spatial merge expected one composite decode per captured component".into());
    }
    let start = Instant::now();
    let gc = writer.garbage_collect_files().wait()?;
    let collect_ns = ns(start);
    if !gc.failed_to_delete_files.is_empty() {
        return Err("failed to collect files".into());
    }
    // A trailing commit would clear the source binding in the payload.
    writer.wait_merging_threads()?;
    index.directory().sync_directory()?;
    let before_validation = process()?;
    drop(index);
    validate(&dir, plugins(false))?;
    let merged = open(&dir, receipt, true, true)?;
    let managed = merged.directory().list_managed_files();
    if retired
        .iter()
        .any(|p| managed.contains(p) || dir.join(p).exists())
    {
        return Err("a retired component survived collection".into());
    }
    publish(
        root,
        "merge.json",
        "before.json",
        json!({"merge_ns":merge_ns,"spatial":merge_spatial,"collect_ns":collect_ns,"before_merge":before_merge,"before_final_validation":before_validation,
        "retired":retired.len(),"explicit_gc_deleted":gc.deleted_files.len(),"gc_failures":0,
        "after":inventory(&dir,&merged)?}),
    )
}

pub(super) fn replay(root: &Path, receipt: &Receipt) -> Result<()> {
    let dir = root.join("index");
    validate(&dir, plugins(true))?;
    let index = open(&dir, receipt, true, true)?;
    let actual = inventory(&dir, &index)?;
    let searcher = index.reader()?.searcher();
    check_keys(&searcher, &receipt.source)?;
    groups(&searcher, receipt)?;
    let current = queries(&searcher, profile()?.1, &receipt.source, 0)?;
    let digest = verify_saved(root, receipt, &actual, &current)?;
    println!("{}", json!({"verified":true,"after_sha256":digest}));
    Ok(())
}

fn verify_saved(root: &Path, receipt: &Receipt, actual: &Value, current: &Value) -> Result<String> {
    let before = check_previous(root, "before.json", "receipt.json")?;
    let merge = check_previous(root, "merge.json", "before.json")?;
    let after = check_previous(root, "after.json", "merge.json")?;
    let initial: super::Population = receipt
        .segments
        .iter()
        .flat_map(|batch| batch.clone())
        .collect();
    if before["inventory"]["segments"] != json!(initial)
        || merge["retired"] != before["inventory"]["component_files"]
        || merge["gc_failures"] != 0
        || actual != &after["inventory"]
        || actual != &merge["after"]
        || before["inventory"]["meta_sha256"] != receipt.meta_sha256
    {
        return Err("receipt replay inventory mismatch".into());
    }
    let current = current.as_object().ok_or("missing replay queries")?;
    for phase in [&before, &after] {
        let queries = phase["warm_queries"]
            .as_object()
            .ok_or("missing saved queries")?;
        if queries.len() != current.len() || !current.keys().all(|key| queries.contains_key(key)) {
            return Err("receipt replay query set mismatch".into());
        }
        if phase["checked_keys"] != receipt.source.keys.len()
            || phase["reverse_verified"] != true
            || phase["max_candidates"] != CAP
        {
            return Err("receipt replay query controls mismatch".into());
        }
        for (key, result) in current {
            let saved = &queries[key];
            if saved["query"] != result["query"]
                || saved["ids"] != result["ids"]
                || saved["count"] != result["count"]
                || saved["ids_sha256"] != result["ids_sha256"]
                || saved["samples"]
                    .as_array()
                    .is_none_or(|s| s.len() != REPEATS)
            {
                return Err("receipt replay query mismatch".into());
            }
        }
    }
    support::file_sha256(&root.join("after.json"))
}
