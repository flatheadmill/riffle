//! One-shot, historical scale experiment. This is neither a named-places
//! checkpoint nor a merge seal. All evidence lives outside the index.
mod adapter;
mod observe;
mod oracle;
mod source;
#[allow(dead_code)]
#[path = "../distance_bench/support.rs"]
mod support;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use adapter::{add_fields, Cursor, Feature, Fields, Tags};
use clap::Parser;
use raddle::{Child, Group, RaddlePlugin};
use riffle::fuzzy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::Result;
use tantivy::directory::Directory;
use tantivy::indexer::NoMergePolicy;
use tantivy::schema::Schema;
use tantivy::{Index, IndexSettings, IndexWriter, SegmentPlugin};

type Ids = BTreeSet<String>;
type Population = BTreeMap<String, u32>;
const WRITER_MEMORY: usize = 128_000_000;

/// Replay the historical South Dakota Sphere/Raddle experiment in a separate directory.
#[derive(Parser)]
struct Args {
    #[arg(value_enum)]
    phase: Phase,
    /// The retained conversion directory, containing manifest.json.
    #[arg(long)]
    input: PathBuf,
    /// New experiment directory for build; the same directory thereafter.
    #[arg(long)]
    dir: PathBuf,
}

#[derive(clap::ValueEnum, Clone)]
enum Phase {
    Build,
    Before,
    Merge,
    After,
    Replay,
    /// Replay and time the compacted profile, writing comparison JSON only to stdout.
    Compare,
}

fn plugins(first: bool) -> impl Fn(&Schema) -> tantivy::Result<Vec<Arc<dyn SegmentPlugin>>> {
    move |schema| {
        let mut plugins = vec![
            riffle::spatial_plugin(),
            Arc::new(RaddlePlugin::new(schema)?),
        ];
        if first {
            plugins.reverse();
        }
        Ok(plugins)
    }
}

fn profile() -> Result<(Schema, Fields)> {
    let mut builder = Schema::builder();
    let fields = add_fields(&mut builder, "properties", tantivy::schema::STORED);
    Group::add_to_schema(
        &mut builder,
        "tags",
        [
            Child::string(1, "key", true),
            Child::string(2, "value", true),
        ],
    )?;
    Ok((builder.build(), fields))
}

fn tags(group: &Group, properties: &Tags) -> Result<Vec<raddle::Row>> {
    let key = group.string_field("key")?;
    let value = group.string_field("value")?;
    let mut tags = Vec::with_capacity(properties.len());
    for (k, v) in properties {
        let mut row = group.row();
        row.set_str(key, k)?;
        row.set_str(value, v)?;
        tags.push(row);
    }
    Ok(tags)
}

fn declaration(schema: &Schema) -> Result<Value> {
    let mut extensions = Ids::new();
    for plugin in plugins(false)(schema)? {
        extensions.extend(plugin.extensions().iter().map(|ext| ext.to_string()));
    }
    Ok(
        json!({"schema":schema,"settings":IndexSettings::default(),"extensions":extensions,
        "writer_threads":1,"writer_memory":WRITER_MEMORY,"merge_policy":"none"}),
    )
}

fn writer(index: &Index) -> Result<IndexWriter> {
    let writer = index.writer_with_num_threads(1, WRITER_MEMORY)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    Ok(writer)
}

fn population(index: &Index) -> Result<Population> {
    let mut population = Population::new();
    for meta in index.searchable_segment_metas()? {
        if meta.delete_opstamp().is_some()
            || population
                .insert(meta.id().uuid_string(), meta.max_doc())
                .is_some()
        {
            return Err("unexpected deletes or duplicate segment".into());
        }
    }
    Ok(population)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    source: source::Source,
    declaration: Value,
    // A batch may produce several physical segments under memory pressure.
    segments: Vec<Population>,
    meta_sha256: String,
    builder: Value,
    process: Value,
    scan_ns: u64,
    ingest_ns: u64,
    validation_ns: u64,
    before_ingest: Value,
    before_validation: Value,
}

fn binding(source: &source::Source, declaration: &Value) -> Result<String> {
    Ok(format!(
        "riffle.raddle-scale/2:{}",
        support::sha256(&serde_json::to_vec(&(source, declaration))?)
    ))
}

fn ns(start: Instant) -> u64 {
    start.elapsed().as_nanos() as u64
}

fn build(input: &Path, root: &Path, source: source::Source, scan_ns: u64) -> Result<()> {
    let (schema, fields) = profile()?;
    let declaration = declaration(&schema)?;
    let payload = binding(&source, &declaration)?;
    let group = Group::from_schema(&schema)?;
    let dataset = source.manifest["dataset"]
        .as_str()
        .ok_or("missing dataset")?;
    let mut file = source::reader(input)?;
    let builder = support::executable_record()?;
    let dir = root.join("index");
    fs::create_dir(root)?;
    fs::create_dir(&dir)?;
    let before_ingest = observe::process()?;
    let start = Instant::now();
    let index = riffle::create_index_with_plugins(&dir, schema, plugins(false))?;
    fuzzy::register_tokenizers(&index);
    let mut writer = writer(&index)?;
    let mut cursor = Cursor::default();
    let mut buffer = Vec::new();
    let mut bytes = 0;
    let mut previous = Population::new();
    let mut segments = Vec::new();
    for batch in &source.batches {
        let mut hash = Sha256::new();
        let mut rows = 0;
        while cursor.line < batch.through_line {
            if !source::next(&mut file, &mut buffer)? {
                return Err("short input".into());
            }
            hash.update(&buffer);
            bytes += buffer.len() as u64;
            let feature = source::parse(&buffer)?;
            let tags = tags(&group, &feature.properties)?;
            rows += tags.len() as u64;
            let mut doc = cursor.document(feature, fields, dataset)?;
            group.attach(&mut doc, tags)?;
            writer.add_document(doc)?;
        }
        if bytes != batch.through_byte
            || rows != batch.rows
            || format!("{:x}", hash.finalize()) != batch.sha256
        {
            return Err("input changed since preflight".into());
        }
        let mut commit = writer.prepare_commit()?;
        if cursor.line == source.parents {
            commit.set_payload(&payload);
        }
        commit.commit()?;
        let current = population(&index)?;
        let added: Population = current
            .iter()
            .filter(|(id, _)| !previous.contains_key(*id))
            .map(|(id, n)| (id.clone(), *n))
            .collect();
        eprintln!(
            "committed {} parents, {} segments",
            cursor.line,
            current.len()
        );
        segments.push(added);
        previous = current;
    }
    if source::next(&mut file, &mut buffer)? || previous.len() < 2 {
        return Err("expected EOF and a multi-segment build".into());
    }
    writer.wait_merging_threads()?;
    index.directory().sync_directory()?;
    drop(index);
    let ingest_ns = ns(start);
    let before_validation = observe::process()?;
    let start = Instant::now();
    riffle::composition::validate(&dir, plugins(true))?;
    let validation_ns = ns(start);
    let receipt = Receipt {
        process: observe::process()?,
        before_ingest,
        before_validation,
        source,
        declaration,
        segments,
        builder,
        meta_sha256: support::file_sha256(&dir.join("meta.json"))?,
        scan_ns,
        ingest_ns,
        validation_ns,
    };
    open(&dir, &receipt, true, false)?;
    support::write_json(&root.join("receipt.json"), &receipt)?;
    println!(
        "{}",
        json!({"parents":receipt.source.parents,"rows":receipt.source.rows,"segments":previous.len(),
        "batches":receipt.segments.len(),"scan_ns":scan_ns,"ingest_ns":ingest_ns,"validation_ns":validation_ns})
    );
    Ok(())
}

fn open(dir: &Path, receipt: &Receipt, first: bool, compacted: bool) -> Result<Index> {
    let (schema, _) = profile()?;
    let index = riffle::open_index_with_plugins(dir, plugins(first))?;
    let meta = index.load_metas()?;
    let actual = population(&index)?;
    let source = &receipt.source;
    if receipt.declaration != declaration(&schema)?
        || meta.schema != schema
        || meta.index_settings != IndexSettings::default()
        || meta.payload.as_deref() != Some(&binding(source, &receipt.declaration)?)
        || receipt.segments.len() != source.batches.len()
    {
        return Err("scale declaration or receipt mismatch".into());
    }
    let mut initial = Population::new();
    let mut through = 0u64;
    for (batch, segments) in source.batches.iter().zip(&receipt.segments) {
        for (id, n) in segments {
            if initial.insert(id.clone(), *n).is_some() {
                return Err("duplicate batch segment".into());
            }
            through += u64::from(*n);
        }
        if through != batch.through_line {
            return Err("incorrect batch population".into());
        }
    }
    if through != source.parents
        || initial.len() < 2
        || if compacted {
            actual.len() != 1
                || actual.keys().any(|id| initial.contains_key(id))
                || actual.values().map(|&n| u64::from(n)).sum::<u64>() != through
        } else {
            actual != initial
                || support::file_sha256(&dir.join("meta.json"))? != receipt.meta_sha256
        }
    {
        return Err("wrong scale generation or population".into());
    }
    fuzzy::register_tokenizers(&index);
    Ok(index)
}

fn main() -> Result<()> {
    run(Args::parse())
}

fn run(args: Args) -> Result<()> {
    let root = &args.dir;
    if matches!(args.phase, Phase::Build) {
        let start = Instant::now();
        let source = source::historical(&args.input)?;
        let scan_ns = ns(start);
        eprintln!(
            "verified {} parents, {} rows in {} batches; admission: {}",
            source.parents,
            source.rows,
            source.batches.len(),
            source.census
        );
        return build(&args.input, root, source, scan_ns);
    }
    let receipt: Receipt = serde_json::from_slice(&fs::read(root.join("receipt.json"))?)?;
    if support::file_sha256(&args.input.join("manifest.json"))? != receipt.source.manifest_sha256 {
        return Err("wrong manifest".into());
    }
    if !matches!(args.phase, Phase::Replay | Phase::Compare)
        && receipt.builder != support::executable_record()?
    {
        return Err("use the same executable for all measured phases".into());
    }
    match args.phase {
        Phase::Before => observe::measure(root, &receipt, false),
        Phase::Merge => observe::merge(root, &receipt),
        Phase::After => observe::measure(root, &receipt, true),
        Phase::Replay | Phase::Compare => {
            if source::historical(&args.input)? != receipt.source {
                return Err("source replay disagrees with receipt".into());
            }
            if matches!(args.phase, Phase::Compare) {
                observe::compare(root, &receipt)
            } else {
                observe::replay(root, &receipt)
            }
        }
        Phase::Build => unreachable!(),
    }
}
