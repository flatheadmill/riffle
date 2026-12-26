//! Stream one converted OSM snapshot into an index, or query a completed build.
#[allow(dead_code)]
#[path = "distance_bench/support.rs"]
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use riffle::fuzzy::{self, Fields as FuzzyFields, FOLDED_NAME_TOKENIZER, NAME_TOKENIZER};
use riffle::query::{QueryParser, QueryPlan};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::Result;
use tantivy::collector::Count;
use tantivy::indexer::NoMergePolicy;
use tantivy::schema::{
    Field, IndexRecordOption, OwnedValue, Schema, TextFieldIndexing, TextOptions, Value as _,
    INDEXED, STORED, STRING,
};
use tantivy::{Index, IndexWriter, TantivyDocument};

const RECEIPT: &str = "corpus-ingest.json";
const STREAM: &str = "features.geojsonseq";

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Build a fresh index from the directory produced by scripts/geofabrik.py.
    Build {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value_t = 50_000)]
        batch_size: usize,
        /// Includes the record separator and line feed; no oversized records.
        #[arg(long, default_value_t = 33_554_432)]
        batch_bytes: usize,
    },
    /// Parse a Riffle query, optionally restricting and ranking by fuzzy label.
    Search {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value = "*")]
        query: String,
        /// Legacy typed outer ranking; prefer label:$fuzzy("...") in --query.
        #[arg(long)]
        fuzzy: Option<String>,
        /// Count a parsed query without retrieving hits.
        #[arg(long, conflicts_with = "fuzzy")]
        count: bool,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Maximum posting candidates to verify per fuzzy document scope.
        #[arg(long, default_value_t = 10_000)]
        max_candidates: usize,
        /// Separate retrieval bound for ordinary root hits (does not affect --count).
        #[arg(long, default_value_t = 10_000)]
        max_results: usize,
    },
}

fn main() -> Result<()> {
    match Args::parse().command {
        Command::Build {
            input,
            dir,
            batch_size,
            batch_bytes,
        } => build(&input, &dir, batch_size, batch_bytes),
        Command::Search {
            dir,
            query,
            fuzzy,
            count,
            limit,
            max_candidates,
            max_results,
        } => search(
            &dir,
            &query,
            fuzzy.as_deref(),
            count,
            limit,
            max_candidates,
            max_results,
        ),
    }
}

#[derive(Clone, Copy)]
struct Fields {
    dataset: Field,
    representation: Field,
    source_type: Field,
    shape: Field,
    decision: Field,
    ordinal: Field,
    export_ordinal: Field,
    source_line: Field,
    tags: Field,
    name: Field,
    names: FuzzyFields,
    route_ref: Field,
    population: Field,
    admin_level: Field,
    stored_geometry: Field,
    geometry: Field,
}

fn schema() -> (Schema, Fields) {
    let analyzed = |tokenizer: &str| {
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(tokenizer)
                .set_index_option(IndexRecordOption::WithFreqs),
        )
    };
    let mut b = Schema::builder();
    let fields = Fields {
        dataset: b.add_text_field("dataset", STRING | STORED),
        representation: b.add_text_field("representation_id", STRING | STORED),
        source_type: b.add_text_field("source_type", STRING | STORED),
        shape: b.add_text_field("shape", STRING | STORED),
        decision: b.add_text_field("decision", STRING | STORED),
        ordinal: b.add_u64_field("source_ordinal", INDEXED | STORED),
        export_ordinal: b.add_u64_field("export_ordinal", INDEXED | STORED),
        source_line: b.add_u64_field("source_line", INDEXED | STORED),
        tags: b.add_json_field("tags", STRING | STORED),
        name: b.add_text_field("name", STRING | STORED),
        names: FuzzyFields {
            identity: b.add_text_field("source_id", STRING | STORED),
            stored: b.add_text_field("label", STRING | STORED),
            canonical: b.add_text_field("name_text", analyzed(NAME_TOKENIZER)),
            folded: b.add_text_field("name_folded", analyzed(FOLDED_NAME_TOKENIZER)),
        },
        route_ref: b.add_text_field("route_ref", STRING | STORED),
        population: b.add_u64_field("population", INDEXED | STORED),
        admin_level: b.add_u64_field("admin_level", INDEXED | STORED),
        stored_geometry: b.add_bytes_field("source_geometry", STORED),
        geometry: b.add_custom_field("geometry", "spatial", json!({"index":"sphere"})),
    };
    (b.build(), fields)
}

type Tags = BTreeMap<String, String>;

#[derive(Serialize)]
struct Label<'a> {
    key: &'a str,
    language: Option<&'a str>,
    value: &'a str,
}

// A syntactic hint, not a language registry. In particular, do not index
// name:etymology:wikidata, name:signed, etc. as names.
fn localized(suffix: &str) -> bool {
    let mut parts = suffix.split('-');
    let primary = parts.next().unwrap_or_default();
    (2..=3).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn labels(tags: &Tags) -> impl Iterator<Item = Label<'_>> {
    tags.iter().filter_map(|(key, value)| {
        let language = key
            .strip_prefix("name:")
            .filter(|s| *s != "alt" && localized(s));
        let variant = matches!(
            key.as_str(),
            "name" | "official_name" | "short_name" | "loc_name" | "alt_name" | "name:alt"
        );
        (!value.trim().is_empty() && (variant || language.is_some())).then_some(Label {
            key,
            language,
            value,
        })
    })
}

#[derive(Deserialize)]
struct Feature<'a> {
    r#type: String,
    id: String,
    properties: Tags,
    source: Source,
    #[serde(borrow)]
    geometry: &'a RawValue,
}

#[derive(Deserialize)]
struct Source {
    entity: String,
    ordinal: u64,
    export_ordinal: u64,
    decision: String,
}

#[derive(Deserialize)]
struct Geometry<'a> {
    r#type: &'a str,
}

#[derive(Default)]
struct Cursor {
    entity: (u8, u64),
    ordinal: u64,
    line: u64,
    labeled: u64,
    promotion_failures: BTreeMap<&'static str, u64>,
}

impl Cursor {
    fn document(
        &mut self,
        f: Feature<'_>,
        fields: Fields,
        dataset: &str,
    ) -> Result<TantivyDocument> {
        let source = f.source;
        let tags = f.properties;
        let geometry: Geometry = serde_json::from_str(f.geometry.get())?;
        let (prefix, digits) = source.entity.split_at_checked(1).ok_or("empty source ID")?;
        let id: u64 = digits.parse()?;
        let (rank, kind, shape, representation) = match (prefix, geometry.r#type) {
            ("n", "Point") => (0, "node", "point", format!("n{id}")),
            ("w", "LineString") => (1, "way", "line", format!("w{id}")),
            ("w", "MultiPolygon") => (1, "way", "polygon", format!("a{}", 2 * u128::from(id))),
            ("r", "MultiPolygon") => (
                2,
                "relation",
                "polygon",
                format!("a{}", 2 * u128::from(id) + 1),
            ),
            _ => return Err("invalid source/geometry combination".into()),
        };
        if f.r#type != "Feature"
            || id == 0
            || digits != id.to_string()
            || f.id != representation
            || tags.is_empty()
            || source.export_ordinal == 0
            || source.decision.is_empty()
        {
            return Err(format!("invalid feature for {}", source.entity).into());
        }
        // Sorted extract order proves uniqueness without a statewide HashSet.
        if (rank, id) <= self.entity || source.ordinal <= self.ordinal {
            return Err(format!("duplicate or out-of-order source {}", source.entity).into());
        }
        self.entity = (rank, id);
        self.ordinal = source.ordinal;
        self.line += 1;

        let mut doc = TantivyDocument::new();
        doc.add_text(fields.names.identity, format!("osm:{}", source.entity));
        doc.add_text(fields.dataset, dataset);
        doc.add_text(fields.representation, f.id);
        doc.add_text(fields.source_type, kind);
        doc.add_text(fields.shape, shape);
        doc.add_text(fields.decision, source.decision);
        doc.add_u64(fields.ordinal, self.ordinal);
        doc.add_u64(fields.export_ordinal, source.export_ordinal);
        doc.add_u64(fields.source_line, self.line);
        doc.add_bytes(fields.stored_geometry, f.geometry.get().as_bytes());
        doc.add_custom(fields.geometry, f.geometry.get().as_bytes());

        if let Some(name) = tags.get("name") {
            doc.add_text(fields.name, name);
        }
        let mut labeled = false;
        for label in labels(&tags) {
            doc.add_text(fields.names.stored, label.value);
            doc.add_text(fields.names.canonical, label.value);
            doc.add_text(fields.names.folded, label.value);
            labeled = true;
        }
        self.labeled += u64::from(labeled);
        if let Some(raw) = tags.get("ref") {
            for part in raw
                .split(';')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .collect::<BTreeSet<_>>()
            {
                doc.add_text(fields.route_ref, part);
            }
        }
        for (key, field) in [
            ("population", fields.population),
            ("admin_level", fields.admin_level),
        ] {
            if let Some(raw) = tags.get(key) {
                match raw.parse::<u64>() {
                    Ok(n) if raw.bytes().all(|b| b.is_ascii_digit()) => doc.add_u64(field, n),
                    _ => *self.promotion_failures.entry(key).or_default() += 1,
                }
            }
        }
        // Do not let JSON conversion infer dates from RFC 3339 strings.
        doc.add_object(
            fields.tags,
            tags.into_iter()
                .map(|(k, v)| (k, OwnedValue::Str(v)))
                .collect(),
        );
        Ok(doc)
    }
}

#[derive(Default)]
struct Batch {
    docs: usize,
    bytes: usize,
}

impl Batch {
    fn commit(
        &mut self,
        writer: &mut IndexWriter,
        index: &Index,
        log: &mut File,
        cursor: &Cursor,
    ) -> Result<()> {
        if self.docs != 0 {
            writer.commit()?;
            writeln!(
                log,
                "{}",
                json!({
                    "documents": self.docs, "bytes": self.bytes, "through_line": cursor.line,
                    "through_source_ordinal": cursor.ordinal, "segments": index.searchable_segment_ids()?.len()
                })
            )?;
            *self = Batch::default();
        }
        Ok(())
    }
}

fn build(input: &Path, dir: &Path, batch_size: usize, batch_bytes: usize) -> Result<()> {
    if batch_size == 0 || batch_bytes == 0 || batch_bytes == usize::MAX {
        return Err("invalid batch limits".into());
    }
    let manifest = fs::read(input.join("manifest.json"))?;
    let conversion: Value = serde_json::from_slice(&manifest)?;
    let source = conversion["source_sha256"]
        .as_str()
        .ok_or("missing source hash")?;
    let expected = conversion["files"][STREAM]
        .as_str()
        .ok_or("missing stream hash")?;
    let dataset = format!("osm:osm-shape-v1:{source}:{expected}");
    if conversion["policy"] != "osm-shape-v1"
        || conversion["dataset"] != dataset
        || source.len() != 64
        || !source.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("invalid conversion policy or dataset".into());
    }
    let mut reader = BufReader::new(File::open(input.join(STREAM))?);
    fs::create_dir(dir)?;
    let mut log = support::create_file(&dir.join("batches.jsonl"))?;
    let (schema, fields) = schema();
    let index = riffle::create_opaque_index(dir, schema)?;
    fuzzy::register_tokenizers(&index);
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 128_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    let mut cursor = Cursor::default();
    let mut hash = Sha256::new();
    let mut batch = Batch::default();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let len = reader
            .by_ref()
            .take(batch_bytes as u64 + 1)
            .read_until(b'\n', &mut buf)?;
        if len == 0 {
            break;
        }
        let line = cursor.line + 1;
        if len > batch_bytes {
            return Err(format!("line {line} exceeds batch byte limit").into());
        }
        if buf[0] != 0x1e || buf[len - 1] != b'\n' {
            return Err(format!("invalid GeoJSONSeq framing on line {line}").into());
        }
        if batch.docs == batch_size || len > batch_bytes - batch.bytes {
            batch.commit(&mut writer, &index, &mut log, &cursor)?;
        }
        hash.update(&buf);
        let feature =
            serde_json::from_slice(&buf[1..len - 1]).map_err(|e| format!("line {line}: {e}"))?;
        let doc = cursor
            .document(feature, fields, &dataset)
            .map_err(|e| format!("line {line}: {e}"))?;
        writer.add_document(doc)?;
        batch.docs += 1;
        batch.bytes += len;
    }
    if format!("{:x}", hash.finalize()) != expected
        || conversion["counts"]["admitted"] != cursor.line
    {
        return Err("conversion digest or count mismatch".into());
    }
    batch.commit(&mut writer, &index, &mut log, &cursor)?;
    log.sync_all()?;
    writer.wait_merging_threads()?;
    let searcher = index.reader()?.searcher();
    if searcher.num_docs() != cursor.line {
        return Err("committed document count mismatch".into());
    }
    let totals = json!({
        "dataset": dataset, "committed": cursor.line, "labeled": cursor.labeled,
        "promotion_failures": cursor.promotion_failures, "segments": searcher.segment_readers().len(),
    });
    support::write_json(
        &dir.join(RECEIPT),
        &json!({
            "conversion": conversion, "manifest_sha256": support::sha256(&manifest),
            "batch_size": batch_size, "batch_bytes": batch_bytes, "totals": totals,
            "batches_sha256": support::file_sha256(&dir.join("batches.jsonl"))?,
            "segments": support::segments(&searcher),
        }),
    )?;
    println!("{totals}");
    Ok(())
}

fn render(doc: &TantivyDocument, fields: Fields, hit: Option<&fuzzy::Hit>) -> Result<Value> {
    let text = |field| doc.get_first(field).and_then(|v| v.as_str());
    let number = |field| doc.get_first(field).and_then(|v| v.as_u64());
    let geometry = doc
        .get_first(fields.stored_geometry)
        .and_then(|v| v.as_bytes())
        .ok_or("missing geometry")?;
    let tags = OwnedValue::from(doc.get_first(fields.tags).ok_or("missing tags")?);
    let tags: Tags = serde_json::from_value(serde_json::to_value(tags)?)?;
    let labels: Vec<_> = labels(&tags).collect();
    let refs: Vec<_> = doc
        .get_all(fields.route_ref)
        .filter_map(|v| v.as_str())
        .collect();
    Ok(json!({
        "source_id": text(fields.names.identity), "dataset": text(fields.dataset),
        "representation_id": text(fields.representation), "source_type": text(fields.source_type),
        "shape": text(fields.shape), "decision": text(fields.decision),
        "source_ordinal": number(fields.ordinal), "export_ordinal": number(fields.export_ordinal),
        "source_line": number(fields.source_line), "tags": tags,
        "geometry": serde_json::from_slice::<Value>(geometry)?,
        "name": text(fields.name), "labels": labels, "route_ref": refs,
        "population": number(fields.population), "admin_level": number(fields.admin_level),
        "match": hit.map(|h| json!({"label":h.name, "edits":h.edit_distance, "folded":h.folded,
            "extra_tokens":h.extra_tokens})),
    }))
}

fn search(
    dir: &Path,
    query: &str,
    input: Option<&str>,
    count: bool,
    limit: usize,
    max_candidates: usize,
    max_results: usize,
) -> Result<()> {
    if limit == 0 || max_candidates == 0 || max_results == 0 {
        return Err("limit, max_candidates and max_results must be positive".into());
    }
    if !dir.join(RECEIPT).is_file() {
        return Err("missing completed corpus ingest".into());
    }
    let index = riffle::open_opaque_index(dir)?;
    let (schema, fields) = schema();
    if index.schema() != schema {
        return Err("unexpected corpus schema".into());
    }
    fuzzy::register_tokenizers(&index);
    let searcher = index.reader()?.searcher();
    let mut parser = QueryParser::for_index(&index, vec![fields.names.canonical]);
    parser.register_fuzzy(fields.names, max_candidates)?;
    let plan = parser.parse_plan(query)?;
    if count {
        println!("{}", searcher.search(&*plan.into_query(), &Count)?);
        return Ok(());
    }
    let mut out = std::io::stdout().lock();
    let result = match (plan, input) {
        (QueryPlan::Fuzzy(_), Some(_)) => {
            return Err("cannot combine --fuzzy with a root $fuzzy".into())
        }
        (QueryPlan::Fuzzy(plan), None) => plan.search(&searcher, limit)?,
        (QueryPlan::Ordinary(query), Some(input)) => fuzzy::search(
            &index,
            &searcher,
            fields.names,
            input,
            Some(query),
            limit,
            max_candidates,
        )?,
        (QueryPlan::Ordinary(query), None) => {
            let addresses = fuzzy::bounded_matches(&searcher, query.as_ref(), max_results)?;
            let mut hits = Vec::with_capacity(addresses.len());
            for addr in addresses {
                let doc: TantivyDocument = searcher.doc(addr)?;
                let id = doc
                    .get_first(fields.names.identity)
                    .and_then(|v| v.as_str())
                    .ok_or("missing source ID")?;
                hits.push((id.to_owned(), addr));
            }
            hits.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            writeln!(
                out,
                "{}",
                json!({"candidates":hits.len(),"returned":hits.len().min(limit)})
            )?;
            for (_, addr) in hits.into_iter().take(limit) {
                writeln!(out, "{}", render(&searcher.doc(addr)?, fields, None)?)?;
            }
            return Ok(());
        }
    };
    writeln!(
        out,
        "{}",
        json!({"candidates":result.candidates, "returned":result.hits.len()})
    )?;
    for hit in result.hits {
        writeln!(
            out,
            "{}",
            render(&searcher.doc(hit.address)?, fields, Some(&hit))?
        )?;
    }
    Ok(())
}
