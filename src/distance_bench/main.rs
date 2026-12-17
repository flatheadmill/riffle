use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::{Parser, Subcommand, ValueEnum};
use common::BitSet;
use riffle::spatial::SpatialFieldReader;
use riffle::{geometry_set_from_geojson, open_index};
use serde::Deserialize;
use serde_json::{json, Value};
use tantivy::query::BitSetDocSet;
use tantivy::schema::{FieldType, Value as DocumentValue};
use tantivy::{DocAddress, DocSet, Searcher, TantivyDocument, TERMINATED};
use tantivy_spatial::cell_index_reader::CellIndexReader;
use tantivy_spatial::distance::{Distance, DistancePhaseStats, DistanceStats, DistanceWalk};
use tantivy_spatial::edge_reader::EdgeReader;
use tantivy_spatial::edge_resolver::EdgeResolver;
use tantivy_spatial::geometry_set::GeometrySet;
use tantivy_spatial::region_coverer::CovererOptions;
use tantivy_spatial::s1chord_angle::S1ChordAngle;
use tantivy_spatial::sphere::Sphere;

mod blocks;
mod direct;
mod interiors;
mod listing;
mod origins;
mod presence;
mod references;
mod segments;
#[allow(dead_code)]
mod support;
use blocks::{BlockCache, IndexedField};
use support::{create_file, file_sha256, sha256, write_json, IngestRecord, Result};

#[derive(Parser)]
#[command(about = "Compare Sphere distance walks on an identified corpus")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Measure Occupied distance across segments with a fixed executor.
    Segments(segments::Args),
    /// Check every edge-free listing against the complete stored polygon.
    Interiors {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value = "1")]
        threads: std::num::NonZeroU8,
        #[arg(long)]
        out: PathBuf,
    },
    /// Check edge presence and listed edge-index validity over fresh and merged indexes.
    EdgePresence {
        #[arg(long)]
        fresh: PathBuf,
        #[arg(long)]
        merged: PathBuf,
        #[arg(long)]
        references: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Count merged-directory references per member and compare field-section sizes.
    References {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        fresh: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Compare selected whole cells under a retained no-deletion merge ancestry.
    Origins {
        #[arg(long)]
        fresh: PathBuf,
        #[arg(long)]
        merged: PathBuf,
        #[arg(long)]
        ordinals: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Export all occurrences of selected complete members for independent listing checks.
    Listings {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        ordinals: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// Preflight closed-member center parity and stop before work above this charge.
        #[arg(long)]
        max_parity_crossings: Option<u64>,
    },
    /// Export every edge and cell in the prepared query indexes.
    QueryListings {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    Run {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        queries: PathBuf,
        #[arg(long, value_enum)]
        walk: Walk,
        /// Pass live-document eligibility into the distance query.
        #[arg(long, value_enum, default_value_t = Filter::None)]
        filter: Filter,
        /// Open the optional document id file, or ignore it even when present.
        #[arg(long, value_enum, default_value_t = DocIds::Ignore)]
        docids: DocIds,
        /// Build distinct document lists for the occupied sidecar walk.
        #[arg(long)]
        blocks: bool,
        #[arg(long, default_value_t = 5)]
        repeats: usize,
        #[arg(long)]
        out: PathBuf,
    },
    Export {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// JSON array of source lines. Every requested line must be live.
        #[arg(long)]
        ordinals: Option<PathBuf>,
    },
    /// Calculate distance from complete values, without indexed candidate discovery.
    Reference {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        queries: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// Check only these live source lines; omitted means the complete live corpus.
        #[arg(long)]
        ordinals: Option<PathBuf>,
        /// Write every complete computed distance and explicit geometry-free records.
        #[arg(long)]
        record_distances: bool,
    },
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Walk {
    Flood,
    Occupied,
}

impl Walk {
    fn name(self) -> &'static str {
        match self {
            Self::Flood => "flood",
            Self::Occupied => "occupied",
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum DocIds {
    Ignore,
    Sidecar,
}

impl DocIds {
    fn name(self) -> &'static str {
        match self {
            Self::Ignore => "ignore",
            Self::Sidecar => "sidecar",
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Filter {
    None,
    Live,
}

impl Filter {
    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Live => "live",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryManifest {
    version: u32,
    queries: Vec<QuerySpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuerySpec {
    name: String,
    geometry: PathBuf,
    sha256: String,
    radians_bits: String,
}

struct LoadedQuery {
    name: String,
    set: GeometrySet<Sphere>,
    radians: f64,
    record: Value,
}

fn threshold(bits: &str) -> Result<f64> {
    if bits.len() != 16 || !bits.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("radians_bits must contain exactly 16 hexadecimal digits".into());
    }
    let value = f64::from_bits(u64::from_str_radix(bits, 16)?);
    if !value.is_finite() || value <= 0.0 || value > std::f64::consts::PI {
        return Err("distance must be finite, positive and no greater than pi".into());
    }
    Ok(value)
}

fn load_queries(path: &Path) -> Result<(Vec<LoadedQuery>, String)> {
    let bytes = fs::read(path)?;
    let manifest: QueryManifest = serde_json::from_slice(&bytes)?;
    if manifest.version != 1 || manifest.queries.is_empty() {
        return Err("expected a nonempty version 1 query manifest".into());
    }
    let mut names = BTreeSet::new();
    let mut queries = Vec::new();
    for spec in manifest.queries {
        if spec.name.is_empty()
            || !spec
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            || !names.insert(spec.name.clone())
        {
            return Err(
                "query names must be unique ASCII letters, digits, underscores or hyphens".into(),
            );
        }
        let radians = threshold(&spec.radians_bits)?;
        let geometry_path = path.parent().unwrap_or(Path::new(".")).join(&spec.geometry);
        let geometry_bytes = fs::read(&geometry_path)?;
        if sha256(&geometry_bytes) != spec.sha256 {
            return Err(format!("geometry hash mismatch for {}", spec.name).into());
        }
        let geometry: Value = serde_json::from_slice(&geometry_bytes)?;
        let geometry = if geometry.get("type").and_then(Value::as_str) == Some("Feature") {
            geometry.get("geometry").ok_or("Feature has no geometry")?
        } else {
            &geometry
        };
        let set = geometry_set_from_geojson::<Sphere>(0, geometry)?;
        let mut norm_stats = direct::NormStats::default();
        norm_stats.observe(&set);
        // Retain the actual projected vertices as well as the input file identity.
        let projected: Vec<_> = set.members.iter().map(|member| json!({
            "closed": member.closed,
            "ring_offsets": member.ring_offsets,
            "vertex_bits": member.vertices.iter().map(|p| p.map(|v| format!("{:016x}", v.to_bits()))).collect::<Vec<_>>(),
        })).collect();
        let record = json!({
            "name": spec.name,
            "geometry_path": fs::canonicalize(&geometry_path)?,
            "geometry_sha256": spec.sha256,
            "radians_bits": format!("{:016x}", radians.to_bits()),
            "squared_chord_threshold_bits": format!("{:016x}", S1ChordAngle::from_radians(radians).length2().to_bits()),
            "radians": radians,
            "projected": projected,
            "vertex_norms": norm_stats,
        });
        queries.push(LoadedQuery {
            name: spec.name,
            set,
            radians,
            record,
        });
    }
    Ok((queries, sha256(&bytes)))
}

struct Segment {
    id: String,
    spatial: Option<IndexedField>,
    source_lines: Vec<u64>,
    live: BitSet,
    max_doc: u32,
}

fn load_segments(searcher: &Searcher, ingest: &IngestRecord) -> Result<Vec<Segment>> {
    if ingest.surface != "sphere" {
        return Err("distance-bench requires a Sphere source index".into());
    }
    let field = searcher.schema().get_field("geometry")?;
    match searcher.schema().get_field_entry(field).field_type() {
        FieldType::Custom(options)
            if options.type_name() == "spatial"
                && options.params().get("index").and_then(Value::as_str) == Some("sphere") => {}
        _ => return Err("geometry must be a Sphere spatial field".into()),
    }
    let mut result = Vec::new();
    let mut all_lines = Vec::new();
    for reader in searcher.segment_readers() {
        let column = reader.fast_fields().u64("source_line")?;
        let mut source_lines = vec![0; reader.max_doc() as usize];
        let mut live = BitSet::with_max_value(reader.max_doc());
        for doc in 0..reader.max_doc() {
            if reader.is_deleted(doc) {
                continue;
            }
            let mut values = column.values_for_doc(doc);
            let line = values.next().ok_or("live document has no source_line")?;
            if line == 0 || line > ingest.lines_read || values.next().is_some() {
                return Err(
                    "source_line must be a single nonzero physical line from this ingest".into(),
                );
            }
            live.insert(doc);
            source_lines[doc as usize] = line;
            all_lines.push(line);
        }
        result.push(Segment {
            id: reader.segment_id().uuid_string(),
            spatial: IndexedField::open(reader, field)?,
            source_lines,
            live,
            max_doc: reader.max_doc(),
        });
    }
    all_lines.sort_unstable();
    if all_lines.windows(2).any(|pair| pair[0] == pair[1])
        || all_lines.len() as u64 > ingest.accepted
    {
        return Err("source lines are duplicated or exceed the ingest record".into());
    }
    for skipped in &ingest.skipped {
        if all_lines.binary_search(&skipped.source_line).is_ok() {
            return Err("a skipped source line appears in the index".into());
        }
    }
    Ok(result)
}

fn phase(stats: &DistancePhaseStats) -> Value {
    json!({
        "elapsed_ns": stats.elapsed.as_nanos(),
        "stored_cells_opened": stats.stored_cells_opened,
        "clipped_shape_refs": stats.clipped_shape_refs,
        "document_lookups": stats.document_lookups,
        "seen_skips": stats.seen_skips,
        "settled_document_skips": stats.settled_document_skips,
        "filtered_skips": stats.filtered_skips,
        "edge_pairs": stats.edge_pairs,
        "edge_bound_skips": stats.edge_bound_skips,
        "component_crossing_edges": (stats.complete_member_contains_tests == 0).then_some(stats.containment_edges),
        "complete_member_contains_tests": stats.complete_member_contains_tests,
        "point_lookups": stats.point_lookups,
        "range_lookups": stats.range_lookups,
        "kd_nearest_calls": stats.kd_nearest_calls,
        "kd_within_calls": stats.kd_within_calls,
        "geometry_locates": stats.geometry_locates,
        "stored_edge_fetches": stats.stored_edge_fetches,
        "query_contains_tests": stats.query_contains_tests,
        "query_nodes": stats.query_nodes,
        "query_nodes_rejected": stats.query_nodes_rejected,
        "query_edge_bounds": stats.query_edge_bounds,
        "boundary_rejected_ranges": stats.boundary_rejected_ranges,
        "range_splits": stats.range_splits,
        "leaf_prechecks": stats.leaf_prechecks,
        "all_seen_leaves": stats.all_seen_leaves,
        "rejected_leaves": stats.rejected_leaves,
        "occupied_leaf_levels": stats.occupied_leaf_levels,
        "rejected_range_levels": stats.rejected_range_levels,
        "documents_added": stats.documents_added,
        "queue_pops": stats.queue_pops,
        "queue_high_water": stats.queue_high_water,
        "empty_lookups": stats.empty_lookups,
    })
}

fn occupied_phase(stats: &DistancePhaseStats) -> Value {
    let mut counters = phase(stats);
    counters["precheck_sidecar_refs"] = json!(stats.precheck_sidecar_refs);
    counters["precheck_short_circuits"] = json!(stats.precheck_short_circuits);
    counters["sidecar_settled_leaves"] = json!(stats.sidecar_settled_leaves);
    counters["leaf_decodes"] = json!(stats.leaf_decodes);
    counters["rejected_positions"] = json!(stats.rejected_positions);
    counters["acceptance"] = json!({
        "hint_tests": stats.hint_tests,
        "hint_accepts": stats.hint_accepts,
        "vertex_tests": stats.vertex_tests,
        "vertex_accepts": stats.vertex_accepts,
        "edge_tests": stats.edge_tests,
        "edge_accepts": stats.edge_accepts,
        "interior_tests": stats.interior_tests,
        "interior_accepts": stats.interior_accepts,
        "interior_positions": stats.interior_positions,
        "interior_documents_added": stats.interior_documents_added,
        "accepted_ranges": stats.accepted_ranges,
        "accepted_range_levels": stats.accepted_range_levels,
        "accepted_leaves": stats.accepted_leaves,
        "accepted_positions": stats.accepted_positions,
        "bulk_sidecar_refs": stats.bulk_sidecar_refs,
        "bulk_list_refs": stats.bulk_list_refs,
        "bulk_replaced_refs": stats.bulk_replaced_refs,
        "bulk_cells_decoded": stats.bulk_cells_decoded,
        "bulk_shape_refs": stats.bulk_shape_refs,
        "bulk_seen_skips": stats.bulk_seen_skips,
        "bulk_filtered_skips": stats.bulk_filtered_skips,
        "bulk_repeat_skips": stats.bulk_repeat_skips,
        "bulk_documents_added": stats.bulk_documents_added,
    });
    counters
}

fn search(
    query: &Distance<Sphere>,
    segments: &[Segment],
    diagnostic: bool,
    filter: Filter,
    walk: Walk,
    docids: DocIds,
    cache: &BlockCache,
) -> Result<(Vec<u64>, Value)> {
    let mut ids = Vec::new();
    let mut search_ns = 0;
    let mut extraction_ns = 0;
    let mut deleted_hits_removed = 0u64;
    let mut deleted_doc_addresses = Vec::<[u32; 2]>::new();
    let mut diagnostics = Vec::new();
    for (segment_ord, segment) in segments.iter().enumerate() {
        let Some(spatial) = &segment.spatial else {
            continue;
        };
        // Reader setup is not part of the timed query.
        let cells = match docids {
            DocIds::Ignore => CellIndexReader::open(spatial.cells_bytes())?,
            DocIds::Sidecar => {
                let reader = cache.reader(spatial)?;
                if reader.cell_count() != 0 && !reader.has_doc_ids() {
                    return Err(format!("missing .docids for segment {}", segment.id).into());
                }
                reader
            }
        };
        let edges = EdgeReader::<Sphere>::open(spatial.edges_bytes())?;
        let mut resolver = EdgeResolver::new(vec![edges]);
        let mut stats = DistanceStats::default();
        let terms_filter = match filter {
            Filter::None => None,
            Filter::Live => Some(&segment.live),
        };
        let started = Instant::now();
        let hits = if diagnostic {
            query.search_with_stats(
                &cells,
                terms_filter,
                &mut resolver,
                segment.max_doc,
                &mut stats,
            )
        } else {
            query.search(&cells, terms_filter, &mut resolver, segment.max_doc)
        };
        search_ns += started.elapsed().as_nanos();
        let started = Instant::now();
        let mut docs = BitSetDocSet::from(hits);
        while docs.doc() != TERMINATED {
            let doc = docs.doc();
            if segment.live.contains(doc) {
                ids.push(segment.source_lines[doc as usize]);
            } else {
                if matches!(filter, Filter::Live) {
                    return Err("live-filtered search returned a deleted document".into());
                }
                deleted_hits_removed += 1;
                deleted_doc_addresses.push([segment_ord as u32, doc]);
            }
            docs.advance();
        }
        extraction_ns += started.elapsed().as_nanos();
        if diagnostic {
            diagnostics.push(json!({
                "segment_id": segment.id,
                "docids_bytes": spatial.doc_ids_bytes().len(),
                "cell_count": cells.cell_count(),
                "containment": phase(&stats.containment),
                "covering": phase(&stats.covering),
                "flood": (walk == Walk::Flood).then(|| phase(&stats.flood)),
                "occupied": (walk == Walk::Occupied).then(|| occupied_phase(&stats.occupied)),
            }));
        }
    }
    let started = Instant::now();
    ids.sort_unstable();
    extraction_ns += started.elapsed().as_nanos();
    Ok((
        ids,
        json!({"search_ns": search_ns, "extraction_ns": extraction_ns, "deleted_hits_removed": deleted_hits_removed, "deleted_doc_addresses": deleted_doc_addresses, "segments": diagnostics}),
    ))
}

fn dependency_sources(lock: &str) -> Result<(Vec<Value>, Vec<Value>)> {
    let mut sections = Vec::<(bool, BTreeMap<&str, String>)>::new();
    let mut active = false;
    for line in lock.lines().map(str::trim) {
        if line.starts_with('[') {
            active = matches!(line, "[[package]]" | "[[patch.unused]]");
            if active {
                sections.push((line == "[[patch.unused]]", BTreeMap::new()));
            }
        } else if active {
            if let Some((key, value)) = line.split_once(" = ") {
                if matches!(key, "name" | "version" | "source") {
                    // Cargo writes these package identifiers as quoted strings.
                    sections
                        .last_mut()
                        .unwrap()
                        .1
                        .insert(key, serde_json::from_str(value)?);
                }
            }
        }
    }
    let mut dependencies = Vec::new();
    let mut unused_patches = Vec::new();
    for (unused, fields) in sections {
        if matches!(
            fields.get("name").map(String::as_str),
            Some("tantivy" | "tantivy-spatial" | "tantivy-common")
        ) {
            let package = json!({
                "name": fields["name"], "version": fields["version"],
                "source": fields.get("source").map(String::as_str).unwrap_or("local (no source in lock)"),
            });
            if unused {
                unused_patches.push(package);
            } else {
                dependencies.push(package);
            }
        }
    }
    Ok((dependencies, unused_patches))
}

fn executable_record() -> Result<Value> {
    let lock = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock"));
    let (dependencies, unused_patches) = dependency_sources(lock)?;
    Ok(json!({
        "sha256": file_sha256(&std::env::current_exe()?)?,
        "package_version": env!("CARGO_PKG_VERSION"),
        "cargo_lock_sha256": sha256(lock.as_bytes()),
        "dependencies": dependencies,
        "unused_patches": unused_patches,
    }))
}

fn run(
    dir: &Path,
    queries: &Path,
    repeats: usize,
    filter: Filter,
    walk: Walk,
    docids: DocIds,
    blocks: bool,
    out: &Path,
) -> Result<()> {
    if blocks && (walk != Walk::Occupied || !matches!(docids, DocIds::Sidecar)) {
        return Err("blocks require the occupied walk and document sidecar".into());
    }
    if repeats == 0 {
        return Err("repeats must be positive".into());
    }
    let (queries, manifest_hash) = load_queries(queries)?;
    let (ingest, ingest_hash) = support::read_ingest_record(dir)?;
    let meta_hash = file_sha256(&dir.join("meta.json"))?;
    let started = Instant::now();
    let index = open_index(dir)?;
    let reader = index.reader()?;
    let searcher = reader.searcher();
    let index_open_ns = started.elapsed().as_nanos();
    let (cache, block_report) = BlockCache::prepare(&searcher, blocks)?;
    let started = Instant::now();
    let segments = load_segments(&searcher, &ingest)?;
    let segment_setup_ns = started.elapsed().as_nanos();
    fs::create_dir(out)?;
    let mut results = Vec::new();
    for loaded in queries {
        let started = Instant::now();
        let query = Distance::<Sphere>::new_with_walk(
            loaded.set,
            loaded.radians,
            CovererOptions::default(),
            match walk {
                Walk::Flood => DistanceWalk::Flood,
                Walk::Occupied => DistanceWalk::Occupied,
            },
        );
        let preparation_ns = started.elapsed().as_nanos();
        let (expected, warmup) = search(&query, &segments, false, filter, walk, docids, &cache)?;
        let mut repetitions = Vec::new();
        for _ in 0..repeats {
            let (actual, measurement) =
                search(&query, &segments, false, filter, walk, docids, &cache)?;
            if actual != expected
                || measurement["deleted_doc_addresses"] != warmup["deleted_doc_addresses"]
            {
                return Err("result changed between repetitions".into());
            }
            repetitions.push(measurement);
        }
        let (diagnostic_ids, diagnostic) =
            search(&query, &segments, true, filter, walk, docids, &cache)?;
        if diagnostic_ids != expected
            || diagnostic["deleted_doc_addresses"] != warmup["deleted_doc_addresses"]
        {
            return Err("diagnostic search changed the result".into());
        }
        let filename = format!("{}.ids.json", loaded.name);
        write_json(&out.join(&filename), &expected)?;
        results.push(json!({
            "query": loaded.record,
            "preparation_ns": preparation_ns,
            "flood_cover": query.flood_cover().map(|(level, cells)| json!({"level": level, "boundary_cells": cells})),
            "adaptive_query_cells": query.query_cell_count(),
            "query_hierarchy_nodes": query.query_tree_node_count(),
            "query_boundary_leaf_levels": query.query_leaf_levels(),
            "hits": expected.len(),
            "result_file": filename,
            "result_sha256": file_sha256(&out.join(&filename))?,
            "repetitions": repetitions,
            "diagnostic_replay": diagnostic,
            "occupied_walk": (walk == Walk::Occupied).then(|| json!({
                "range_acceptance": true,
                "initial_containment": "complete mapped members, existing origin rule",
                "counter_scope": "interior and boundary after reverse containment",
            })),
            "peak_preparation_bytes": null,
            "complete_values_decoded": null,
            "candidate_intersects": null,
        }));
    }
    if file_sha256(&dir.join("meta.json"))? != meta_hash {
        return Err("index metadata changed during the run".into());
    }
    write_json(
        &out.join("run.json"),
        &json!({
            "version": 1,
            "walk": walk.name(),
            "filter": filter.name(),
            "cache": "one warmup per query, repeated search on mapped segments",
            "timing": "patched ordinary search, summed per segment; diagnostic clocks are a separate replay",
            "docids": docids.name(),
            "blocks": block_report,
            "argv": std::env::args().collect::<Vec<_>>(),
            "executable": executable_record()?,
            "index_path": fs::canonicalize(dir)?,
            "index_meta_sha256": meta_hash,
            "source_ingest_sha256": ingest_hash,
            "source_ingest": ingest,
            "segments": support::segments(&searcher),
            "query_manifest_sha256": manifest_hash,
            "index_open_ns": index_open_ns,
            "segment_setup_ns": segment_setup_ns,
            "results": results,
        }),
    )?;
    eprintln!("wrote {}", out.join("run.json").display());
    Ok(())
}

fn compare_projection(
    projected: &GeometrySet<Sphere>,
    indexed: &GeometrySet<Sphere>,
) -> &'static str {
    if projected.doc_id != indexed.doc_id {
        return "document_mismatch";
    }
    if projected.members.len() != indexed.members.len() {
        return "member_mismatch";
    }
    for (expected, actual) in projected.members.iter().zip(&indexed.members) {
        if expected.kind != actual.kind
            || expected.closed != actual.closed
            || expected.contains_hilbert_start != actual.contains_hilbert_start
            || expected.ring_offsets != actual.ring_offsets
            || expected.vertices.len() != actual.vertices.len()
        {
            return "member_mismatch";
        }
        if expected
            .vertices
            .iter()
            .zip(&actual.vertices)
            .any(|(a, b)| a.iter().zip(b).any(|(x, y)| x.to_bits() != y.to_bits()))
        {
            return "coordinate_mismatch";
        }
    }
    "match"
}

fn check_projection(
    value: &Value,
    doc: u32,
    reader: Option<&EdgeReader<'_, Sphere>>,
) -> Result<&'static str> {
    let projected = geometry_set_from_geojson::<Sphere>(doc, value)?;
    let heads = match reader {
        Some(reader) => reader.value_heads(doc)?.collect::<Vec<_>>(),
        None => Vec::new(),
    };
    if heads.is_empty() {
        return Ok(
            if projected
                .members
                .iter()
                .all(|member| member.vertices.is_empty() && !member.contains_hilbert_start)
            {
                "unindexed_empty"
            } else {
                "missing_indexed_value"
            },
        );
    }
    if heads.len() != 1 {
        return Ok("value_count_mismatch");
    }
    let reader = reader.unwrap();
    if heads[0] >= reader.geometry_count() {
        return Err("invalid value head during export".into());
    }
    let (_, indexed) = reader.read_geometry_set(heads[0]);
    Ok(compare_projection(&projected, &indexed))
}

fn load_ordinals(
    segments: &[Segment],
    ordinals: Option<&Path>,
) -> Result<(Option<BTreeSet<u64>>, Option<String>)> {
    if let Some(path) = ordinals {
        let bytes = fs::read(path)?;
        let lines: Vec<u64> = serde_json::from_slice(&bytes)?;
        let selected: BTreeSet<_> = lines.iter().copied().collect();
        if selected.len() != lines.len() || selected.contains(&0) {
            return Err("ordinal list must contain unique positive integers".into());
        }
        let mut missing = selected.clone();
        // load_segments leaves deleted documents at zero, which cannot be requested here.
        for segment in segments {
            for &line in &segment.source_lines {
                missing.remove(&line);
            }
        }
        if !missing.is_empty() {
            return Err(format!("ordinals are not live: {missing:?}").into());
        }
        Ok((Some(selected), Some(sha256(&bytes))))
    } else {
        Ok((None, None))
    }
}

fn export(dir: &Path, out: &Path, ordinals: Option<&Path>) -> Result<()> {
    let (ingest, ingest_hash) = support::read_ingest_record(dir)?;
    let meta_hash = file_sha256(&dir.join("meta.json"))?;
    let index = open_index(dir)?;
    let reader = index.reader()?;
    let searcher = reader.searcher();
    let segments = load_segments(&searcher, &ingest)?;
    let (selected, ordinals_hash) = load_ordinals(&segments, ordinals)?;
    let geometry = searcher.schema().get_field("_geometry")?;
    let manifest_path = PathBuf::from(format!("{}.manifest.json", out.display()));
    if manifest_path.exists() {
        return Err("export manifest already exists".into());
    }
    let mut file = BufWriter::new(create_file(out)?);
    let mut count = 0;
    let mut projection_checks = BTreeMap::<&str, u64>::new();
    for (segment_ord, segment) in segments.iter().enumerate() {
        let edge_reader = segment
            .spatial
            .as_ref()
            .map(|spatial| EdgeReader::<Sphere>::open(spatial.edges_bytes()))
            .transpose()?;
        for doc in 0..segment.max_doc {
            if !segment.live.contains(doc) {
                continue;
            }
            let line = segment.source_lines[doc as usize];
            if selected
                .as_ref()
                .is_some_and(|selected| !selected.contains(&line))
            {
                continue;
            }
            let document: TantivyDocument =
                searcher.doc(DocAddress::new(segment_ord as u32, doc))?;
            if document.get_all(geometry).count() != 1 {
                return Err("export requires one stored geometry value per document".into());
            }
            let bytes = document
                .get_first(geometry)
                .and_then(|value| value.as_bytes())
                .ok_or("document has no stored geometry")?;
            let value: Value = serde_json::from_slice(bytes)?;
            let projection_check = check_projection(&value, doc, edge_reader.as_ref())?;
            *projection_checks.entry(projection_check).or_default() += 1;
            serde_json::to_writer(
                &mut file,
                &json!({"type": "Feature", "properties": {"source_line": line, "projection_check": projection_check}, "geometry": value}),
            )?;
            file.write_all(b"\n")?;
            count += 1;
        }
    }
    file.flush()?;
    if file_sha256(&dir.join("meta.json"))? != meta_hash {
        return Err("index metadata changed during export".into());
    }
    write_json(
        &manifest_path,
        &json!({
            "version": 1, "rows": count, "sha256": file_sha256(out)?,
            "projection_checks": projection_checks,
            "source_sha256": ingest.source_sha256, "source_ingest_sha256": ingest_hash,
            "ordinals_sha256": ordinals_hash,
            "index_path": fs::canonicalize(dir)?, "index_meta_sha256": meta_hash, "segments": support::segments(&searcher),
            "order": "segment then document", "executable": executable_record()?,
            "argv": std::env::args().collect::<Vec<_>>(),
        }),
    )?;
    eprintln!("exported {count} records");
    Ok(())
}

fn reference(
    dir: &Path,
    queries: &Path,
    out: &Path,
    ordinals: Option<&Path>,
    record_distances: bool,
) -> Result<()> {
    let (queries, manifest_hash) = load_queries(queries)?;
    let (ingest, ingest_hash) = support::read_ingest_record(dir)?;
    let meta_hash = file_sha256(&dir.join("meta.json"))?;
    let index = open_index(dir)?;
    let reader = index.reader()?;
    let searcher = reader.searcher();
    let segments = load_segments(&searcher, &ingest)?;
    let (selected, ordinals_hash) = load_ordinals(&segments, ordinals)?;
    let population_documents = selected.as_ref().map_or_else(
        || {
            segments
                .iter()
                .map(|segment| segment.live.len() as usize)
                .sum()
        },
        BTreeSet::len,
    );
    let scope = if selected.is_some() {
        "selected source ordinals"
    } else {
        "complete live corpus"
    };
    fs::create_dir(out)?;
    let mut results = Vec::new();
    for loaded in queries {
        let query = direct::DirectQuery::new(loaded.set)?;
        let limit = S1ChordAngle::from_radians(loaded.radians);
        let mut ids = Vec::new();
        let mut origin_true_ids = BTreeSet::new();
        let mut values = 0u64;
        let mut without_geometry = 0u64;
        let mut row_count = 0u64;
        let distance_filename = format!("{}.distances.jsonl", loaded.name);
        let mut distance_rows = if record_distances {
            Some(BufWriter::new(create_file(&out.join(&distance_filename))?))
        } else {
            None
        };
        let mut origin_true_members = 0u64;
        let mut norm_stats = direct::NormStats::default();
        let mut nearest_inside: Option<(S1ChordAngle, u64, u32)> = None;
        let mut nearest_outside: Option<(S1ChordAngle, u64, u32)> = None;
        let started = Instant::now();
        for segment in &segments {
            let edges = segment
                .spatial
                .as_ref()
                .map(|spatial| EdgeReader::<Sphere>::open(spatial.edges_bytes()))
                .transpose()?;
            for doc in 0..segment.max_doc {
                if !segment.live.contains(doc) {
                    continue;
                }
                let source_line = segment.source_lines[doc as usize];
                if selected
                    .as_ref()
                    .is_some_and(|lines| !lines.contains(&source_line))
                {
                    continue;
                }
                let mut matched = false;
                let mut has_geometry = false;
                let heads = edges
                    .as_ref()
                    .map(|reader| reader.value_heads(doc))
                    .transpose()?;
                for head in heads.into_iter().flatten() {
                    has_geometry = true;
                    let (_, value) = edges.as_ref().unwrap().read_geometry_set(head);
                    norm_stats.observe(&value);
                    values += 1;
                    let trues = value
                        .members
                        .iter()
                        .filter(|member| member.closed && member.contains_hilbert_start)
                        .count();
                    if trues != 0 {
                        origin_true_ids.insert(source_line);
                        origin_true_members += trues as u64;
                    }
                    let computed = query
                        .distance_with_route(&value)
                        .map_err(|error| format!("source line {source_line}: {error}"))?;
                    let distance = computed.distance;
                    if let Some(writer) = &mut distance_rows {
                        let length2 = distance.length2();
                        let special = if length2.is_nan() {
                            Some("nan")
                        } else if length2 == f64::INFINITY {
                            Some("infinity")
                        } else if length2 < 0.0 {
                            Some("negative")
                        } else {
                            None
                        };
                        let vertices: usize = value.members.iter().map(|m| m.vertices.len()).sum();
                        let edge_count: usize = value
                            .members
                            .iter()
                            .flat_map(|m| m.ring_offsets.windows(2))
                            .map(|ring| match ring[1] - ring[0] {
                                0 => 0,
                                1 => 1,
                                n => n - 1,
                            })
                            .sum();
                        serde_json::to_writer(
                            &mut *writer,
                            &json!({
                                "kind":"value", "segment_id":segment.id,
                                "source_line":source_line, "value_head":head,
                                "squared_chord_bits":format!("{:016x}",length2.to_bits()),
                                "radians":special.is_none().then(|| distance.to_radians()), "special":special,
                                "route":computed.route, "members":value.members.len(),
                                "vertices":vertices, "edges":edge_count, "origin_true_members":trues,
                            }),
                        )?;
                        writer.write_all(b"\n")?;
                        row_count += 1;
                    }
                    if !distance.is_special() {
                        if distance <= limit {
                            if nearest_inside.is_none_or(|(best, _, _)| distance > best) {
                                nearest_inside = Some((distance, source_line, head));
                            }
                        } else if nearest_outside.is_none_or(|(best, _, _)| distance < best) {
                            nearest_outside = Some((distance, source_line, head));
                        }
                    }
                    matched |= distance <= limit;
                }
                if !has_geometry {
                    without_geometry += 1;
                    if let Some(writer) = &mut distance_rows {
                        serde_json::to_writer(
                            &mut *writer,
                            &json!({
                                "kind":"no_geometry", "segment_id":segment.id,
                                "source_line":source_line, "value_head":null,
                            }),
                        )?;
                        writer.write_all(b"\n")?;
                        row_count += 1;
                    }
                }
                if matched {
                    ids.push(source_line);
                }
            }
        }
        if let Some(writer) = &mut distance_rows {
            writer.flush()?;
            writer.get_ref().sync_all()?;
            assert_eq!(row_count, values + without_geometry);
        }
        let elapsed_ns = started.elapsed().as_nanos();
        let rows_record = if record_distances {
            Some(json!({
                "file":distance_filename, "sha256":file_sha256(&out.join(&distance_filename))?,
                "rows":row_count, "value_rows":values, "no_geometry_rows":without_geometry,
                "distance":"complete computed minimum, independent of the threshold",
                "route":"return path in evaluation order, not a topological classification; a later containment match can supersede an earlier edge-pair zero",
            }))
        } else {
            None
        };
        ids.sort_unstable();
        let filename = format!("{}.ids.json", loaded.name);
        write_json(&out.join(&filename), &ids)?;
        let origin_filename = format!("{}.origin-true.ids.json", loaded.name);
        write_json(&out.join(&origin_filename), &origin_true_ids)?;
        let threshold_neighbor = |value: Option<(S1ChordAngle, u64, u32)>| {
            value.map(|(distance, source_line, head)| {
                json!({
                    "source_line": source_line, "value_head": head,
                    "scope": scope,
                    "squared_chord_bits": format!("{:016x}", distance.length2().to_bits()),
                    "radians": distance.to_radians(),
                    "absolute_gap_radians": (distance.to_radians() - limit.to_radians()).abs(),
                })
            })
        };
        results.push(json!({
            "query": loaded.record, "hits": ids.len(), "complete_values": values,
            "documents_without_geometry":without_geometry, "distance_rows":rows_record,
            "stored_vertex_norms": norm_stats,
            "nearest_value_below_or_at_threshold": threshold_neighbor(nearest_inside),
            "nearest_value_above_threshold": threshold_neighbor(nearest_outside),
            "elapsed_ns": elapsed_ns,
            "timing": if record_distances {
                "complete-value decoding, calculation, distance-row serialization and flush; not the indexed search timing"
            } else {
                "complete-value decoding and calculation; not the indexed search timing"
            },
            "cap_center": query.center(), "cap_radius_degrees": direct::CAP_RADIUS_DEGREES,
            "outside_points": query.origins(), "initial_inside": false,
            "origin_true_members": origin_true_members,
            "origin_true_source_lines": origin_true_ids.len(),
            "origin_true_file": origin_filename,
            "result_file": filename, "result_sha256": file_sha256(&out.join(&filename))?,
        }));
    }
    if file_sha256(&dir.join("meta.json"))? != meta_hash {
        return Err("index metadata changed during the reference calculation".into());
    }
    write_json(
        &out.join("reference.json"),
        &json!({
            "version": 1, "method": "complete values, checked exterior points, shared scalar predicates",
            "containment_model": "complete-ring parity, false in the common cap's complement",
            "validation": "ring offsets, closure and cap checked; polygon validity not checked",
            "parity_checks": "two origins agree for tested points; a zero distance may end testing early",
            "input_geometry": "stored complete values; inherits ingest projection and normalization",
            "candidate_discovery": "document-to-values map; no cell-directory selection",
            "scope": scope,
            "ordinals_sha256": ordinals_hash, "population_documents": population_documents,
            "stored_true_bits": "reported separately; the stored and reference interiors differ for these values",
            "argv": std::env::args().collect::<Vec<_>>(), "executable": executable_record()?,
            "index_path": fs::canonicalize(dir)?, "index_meta_sha256": meta_hash,
            "source_ingest_sha256": ingest_hash, "source_ingest": ingest,
            "segments": support::segments(&searcher), "query_manifest_sha256": manifest_hash,
            "results": results,
        }),
    )?;
    eprintln!("wrote {}", out.join("reference.json").display());
    Ok(())
}

fn main() -> Result<()> {
    match Args::parse().command {
        Command::Segments(args) => segments::run(args),
        Command::Interiors { dir, threads, out } => {
            interiors::run(&dir, usize::from(threads.get()), &out)
        }
        Command::EdgePresence {
            fresh,
            merged,
            references,
            out,
        } => {
            if presence::export(&fresh, &merged, &references, &out)? {
                Ok(())
            } else {
                Err("edge presence findings; read presence.json".into())
            }
        }
        Command::References { dir, fresh, out } => references::export(&dir, &fresh, &out),
        Command::Origins {
            fresh,
            merged,
            ordinals,
            out,
        } => origins::export(&fresh, &merged, &ordinals, &out),
        Command::Listings {
            dir,
            ordinals,
            out,
            max_parity_crossings,
        } => listing::stored(&dir, &ordinals, &out, max_parity_crossings),
        Command::QueryListings { queries, out } => listing::queries(&queries, &out),
        Command::Run {
            dir,
            queries,
            walk,
            filter,
            docids,
            blocks,
            repeats,
            out,
        } => run(&dir, &queries, repeats, filter, walk, docids, blocks, &out),
        Command::Export { dir, out, ordinals } => export(&dir, &out, ordinals.as_deref()),
        Command::Reference {
            dir,
            queries,
            out,
            ordinals,
            record_distances,
        } => reference(&dir, &queries, &out, ordinals.as_deref(), record_distances),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dependency_sources_distinguish_git_local_and_unused() {
        let lock = r#"
version = 4

[[package]]
name = "tantivy"
version = "0.27.0"
source = "git+https://example.com/tantivy?rev=abc#abc"

[[package]]
name = "tantivy-spatial"
version = "0.27.0"

[[package]]
name = "unrelated"
version = "1.0.0"

[[patch.unused]]
name = "tantivy-spatial"
version = "0.28.0"

[metadata]
name = "tantivy-common"
version = "99.0.0"
"#;
        let (dependencies, unused) = dependency_sources(lock).unwrap();
        assert_eq!(
            dependencies,
            vec![
                json!({"name":"tantivy", "version":"0.27.0", "source":"git+https://example.com/tantivy?rev=abc#abc"}),
                json!({"name":"tantivy-spatial", "version":"0.27.0", "source":"local (no source in lock)"}),
            ]
        );
        assert_eq!(
            unused,
            vec![
                json!({"name":"tantivy-spatial", "version":"0.28.0", "source":"local (no source in lock)"}),
            ]
        );
    }

    #[test]
    fn test_projection_comparison_checks_bits_and_members() {
        let mut projected = GeometrySet::<Sphere>::new(3);
        projected.push_point([1.0, 0.0, 0.0]);
        let mut indexed = projected.clone();
        indexed.doc_id = 4;
        assert_eq!(
            compare_projection(&projected, &indexed),
            "document_mismatch"
        );
        indexed.doc_id = 3;
        assert_eq!(compare_projection(&projected, &indexed), "match");
        indexed.members[0].vertices[0][1] = -0.0;
        assert_eq!(
            compare_projection(&projected, &indexed),
            "coordinate_mismatch"
        );
        indexed = projected.clone();
        indexed.members[0].closed = true;
        assert_eq!(compare_projection(&projected, &indexed), "member_mismatch");
        indexed = projected.clone();
        indexed.members.clear();
        assert_eq!(compare_projection(&projected, &indexed), "member_mismatch");
    }

    #[test]
    fn test_threshold_bits_are_exact_and_bounded() {
        let distance = 2000.0f64 / 6371000.0;
        assert_eq!(
            threshold(&format!("{:016x}", distance.to_bits()))
                .unwrap()
                .to_bits(),
            distance.to_bits()
        );
        for bits in [
            "0",
            "0000000000000000",
            "8000000000000000",
            "7ff0000000000000",
            "7ff8000000000000",
            "4010000000000000",
            "xxxxxxxxxxxxxxxx",
        ] {
            assert!(threshold(bits).is_err(), "{bits}");
        }
    }
}
