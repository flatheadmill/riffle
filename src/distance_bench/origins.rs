//! Compare complete cell listings under a recorded Interleaver merge ancestry.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tantivy_spatial::edge_reader::LocatedEntry;
use tantivy_spatial::geometry_set::GeometryKind;
use tantivy_spatial::s2cell_id::S2CellId;
use tantivy_spatial::shape_index::ShapeCell;

use super::*;

struct Document {
    line: u64,
    segment: usize,
    head: u32,
    members: u32,
}

fn inventory(segments: &[Segment]) -> Result<Vec<Document>> {
    let mut documents = Vec::new();
    for (ordinal, segment) in segments.iter().enumerate() {
        if segment.live.len() != segment.max_doc as usize {
            return Err("origin checks require no deleted documents".into());
        }
        let spatial = segment
            .spatial
            .as_ref()
            .ok_or("segment has no spatial data")?;
        let edges = EdgeReader::<Sphere>::open(spatial.edges_bytes())?;
        for doc in 0..segment.max_doc {
            let heads: Vec<_> = edges.value_heads(doc)?.collect();
            if heads.len() != 1 {
                return Err(format!(
                    "source line {} must have exactly one geometry value",
                    segment.source_lines[doc as usize]
                )
                .into());
            }
            let entry = edges.locate_entry(heads[0]);
            if entry.head != heads[0] || entry.doc_id != doc || entry.member_count == 0 {
                return Err("invalid value head in origin inventory".into());
            }
            documents.push(Document {
                line: segment.source_lines[doc as usize],
                segment: ordinal,
                head: entry.head,
                members: entry.member_count,
            });
        }
    }
    documents.sort_unstable_by_key(|doc| doc.line);
    if documents
        .windows(2)
        .any(|pair| pair[0].line == pair[1].line)
    {
        return Err("duplicate source line in origin inventory".into());
    }
    Ok(documents)
}

fn inventory_hash(documents: &[Document]) -> String {
    let mut digest = Sha256::new();
    for doc in documents {
        digest.update(doc.line.to_le_bytes());
        digest.update(doc.members.to_le_bytes());
    }
    format!("{:x}", digest.finalize())
}

fn member_hash(entry: &LocatedEntry<'_, Sphere>) -> String {
    let mut digest = Sha256::new();
    let kind = match entry.kind {
        GeometryKind::Point => 0,
        GeometryKind::LineString => 1,
        GeometryKind::Polygon => 2,
    };
    digest.update([kind, entry.closed as u8, entry.contains_hilbert_start as u8]);
    let member = entry.to_edge_set();
    digest.update((member.ring_offsets.len() as u64).to_le_bytes());
    for offset in member.ring_offsets {
        digest.update((offset as u64).to_le_bytes());
    }
    digest.update(entry.vertex_data);
    format!("{:x}", digest.finalize())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct Listing {
    source_line: u64,
    member: u32,
    member_sha256: String,
    contains_center: bool,
    edge_indices: Vec<u32>,
}

fn canonical(
    cell: &ShapeCell,
    segment: &Segment,
    edges: &EdgeReader<'_, Sphere>,
    hashes: &mut BTreeMap<u32, String>,
) -> Result<Vec<Listing>> {
    let mut result = Vec::new();
    for shape in &cell.shapes {
        let position = shape.geometry_id.1;
        let entry = edges.locate_entry(position);
        let member = position
            .checked_sub(entry.head)
            .ok_or("member before head")?;
        if member >= entry.member_count {
            return Err("member outside value".into());
        }
        let source_line = *segment
            .source_lines
            .get(entry.doc_id as usize)
            .ok_or("member document outside segment")?;
        let mut edge_indices = shape.edge_indices.clone();
        edge_indices.sort_unstable();
        if edge_indices.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err("duplicate edge in listing".into());
        }
        result.push(Listing {
            source_line,
            member,
            member_sha256: hashes
                .entry(position)
                .or_insert_with(|| member_hash(&entry))
                .clone(),
            contains_center: shape.contains_center,
            edge_indices,
        });
    }
    result.sort_unstable();
    if result
        .windows(2)
        .any(|pair| (pair[0].source_line, pair[0].member) == (pair[1].source_line, pair[1].member))
    {
        return Err("duplicate member in cell".into());
    }
    Ok(result)
}

fn check_directory(reader: &CellIndexReader<'_>) -> Result<()> {
    let mut previous = None;
    for position in 0..reader.cell_count() {
        let cell = reader.cell_id_at(position);
        if !cell.is_valid()
            || previous.is_some_and(|last: S2CellId| last.range_max() >= cell.range_min())
        {
            return Err("cell directory is invalid, unordered or overlapping".into());
        }
        previous = Some(cell);
    }
    Ok(())
}

struct Target {
    cell: S2CellId,
    listing: Vec<Listing>,
    source_segments: BTreeSet<usize>,
    overlaps: Vec<(usize, S2CellId)>,
    same_id: Vec<(usize, Vec<Listing>)>,
}

fn classification(target: &Target) -> (&'static str, &'static str) {
    let equal = target
        .same_id
        .iter()
        .filter(|(_, listing)| listing == &target.listing)
        .count();
    if target.same_id.is_empty() {
        (
            "rewritten",
            "output cell ID absent from every fresh directory",
        )
    } else if target.source_segments.len() > 1 {
        (
            "rewritten",
            "output listing combines members from different fresh segments",
        )
    } else if equal == 0 {
        (
            "rewritten",
            "whole canonical listing differs from every same-ID fresh cell",
        )
    } else if target.overlaps.len() == 1 && target.overlaps[0].1 == target.cell {
        (
            "source_disjoint",
            "canonical-equal source cell disjoint from all other fresh cells",
        )
    } else {
        (
            "unknown",
            "same-ID equality does not establish the path through overlapping sources",
        )
    }
}

pub fn export(fresh: &Path, merged: &Path, ordinals: &Path, out: &Path) -> Result<()> {
    let (ingest, ingest_hash) = support::read_ingest_record(fresh)?;
    let (_, merged_ingest_hash) = support::read_ingest_record(merged)?;
    if ingest_hash != merged_ingest_hash {
        return Err("origin checks require identical ingest receipts".into());
    }
    let fresh_meta = file_sha256(&fresh.join("meta.json"))?;
    let merged_meta = file_sha256(&merged.join("meta.json"))?;
    let fresh_index = open_index(fresh)?;
    let merged_index = open_index(merged)?;
    let fresh_reader = fresh_index.reader()?;
    let merged_reader = merged_index.reader()?;
    let fresh_searcher = fresh_reader.searcher();
    let merged_searcher = merged_reader.searcher();
    let sources = load_segments(&fresh_searcher, &ingest)?;
    let outputs = load_segments(&merged_searcher, &ingest)?;
    if outputs.len() != 1 {
        return Err("origin checks require one final segment".into());
    }
    let (selected, ordinals_hash) = load_ordinals(&outputs, Some(ordinals))?;
    let selected = selected.unwrap();
    let before = inventory(&sources)?;
    let after = inventory(&outputs)?;
    if before.len() != after.len()
        || before
            .iter()
            .zip(&after)
            .any(|(a, b)| a.line != b.line || a.members != b.members)
    {
        return Err("live source inventories or member counts differ".into());
    }
    let inventory_sha256 = inventory_hash(&before);
    drop(after);
    let output = &outputs[0];
    let spatial = output.spatial.as_ref().unwrap();
    let output_edges = EdgeReader::<Sphere>::open(spatial.edges_bytes())?;
    let output_cells = CellIndexReader::open(spatial.cells_bytes())?;
    check_directory(&output_cells)?;
    let mut hashes = BTreeMap::new();
    let mut targets = Vec::new();
    for cell in output_cells.iter() {
        if !cell.shapes.iter().any(|shape| {
            let entry = output_edges.locate_entry(shape.geometry_id.1);
            selected.contains(&output.source_lines[entry.doc_id as usize])
        }) {
            continue;
        }
        let listing = canonical(&cell, output, &output_edges, &mut hashes)?;
        let source_segments = listing
            .iter()
            .map(|shape| {
                before[before
                    .binary_search_by_key(&shape.source_line, |doc| doc.line)
                    .unwrap()]
                .segment
            })
            .collect();
        targets.push(Target {
            cell: cell.cell_id,
            listing,
            source_segments,
            overlaps: Vec::new(),
            same_id: Vec::new(),
        });
    }
    let mut member_checks = vec![BTreeMap::new(); sources.len()];
    for target in &targets {
        for shape in &target.listing {
            let doc = &before[before
                .binary_search_by_key(&shape.source_line, |doc| doc.line)
                .unwrap()];
            member_checks[doc.segment].insert(doc.head + shape.member, shape.member_sha256.clone());
        }
    }
    let mut input_cells_scanned = 0u64;
    for (ordinal, source) in sources.iter().enumerate() {
        let spatial = source.spatial.as_ref().unwrap();
        let cells = CellIndexReader::open(spatial.cells_bytes())?;
        let edges = EdgeReader::<Sphere>::open(spatial.edges_bytes())?;
        check_directory(&cells)?;
        let mut source_hashes = BTreeMap::new();
        // Check complete bits once per member, including unrelated members in whole cells.
        for (&position, expected) in &member_checks[ordinal] {
            let entry = edges.locate_entry(position);
            let digest = member_hash(&entry);
            if &digest != expected {
                return Err(format!(
                    "source line {}, member {} changed geometry",
                    source.source_lines[entry.doc_id as usize],
                    position - entry.head
                )
                .into());
            }
            source_hashes.insert(position, digest);
        }
        for position in 0..cells.cell_count() {
            input_cells_scanned += 1;
            let cell = cells.cell_id_at(position);
            let start =
                targets.partition_point(|target| target.cell.range_max() < cell.range_min());
            for target in targets[start..]
                .iter_mut()
                .take_while(|target| target.cell.range_min() <= cell.range_max())
            {
                target.overlaps.push((ordinal, cell));
                if cell == target.cell {
                    target.same_id.push((
                        ordinal,
                        canonical(&cells.cell_at(position), source, &edges, &mut source_hashes)?,
                    ));
                }
            }
        }
    }
    for target in &targets {
        if target.overlaps.is_empty() {
            return Err("output cell has no overlapping fresh ancestor".into());
        }
        if target.overlaps.len() == 1
            && target.overlaps[0].1 == target.cell
            && (target.same_id.len() != 1 || target.same_id[0].1 != target.listing)
        {
            return Err(format!(
                "disjoint source cell {:016x} changed its listing",
                target.cell.0
            )
            .into());
        }
    }
    fs::create_dir(out)?;
    let mut rows = BufWriter::new(create_file(&out.join("origins.jsonl"))?);
    let mut counts = BTreeMap::<&str, u64>::new();
    for target in &targets {
        let (class, reason) = classification(target);
        *counts.entry(class).or_default() += 1;
        let overlaps: Vec<_> = target.overlaps.iter().map(|(segment, cell)| json!({"segment_id":sources[*segment].id,"cell_id":format!("{:016x}",cell.0)})).collect();
        let same_id: Vec<_> = target
            .same_id
            .iter()
            .map(|(segment, listing)| json!({"segment_id":sources[*segment].id,"listing":listing}))
            .collect();
        serde_json::to_writer(
            &mut rows,
            &json!({
                "cell_id":format!("{:016x}",target.cell.0), "level":target.cell.level(),
                "classification":class, "reason":reason, "listing":target.listing,
                "overlapping_fresh_cells":overlaps, "same_id_fresh_cells":same_id,
            }),
        )?;
        rows.write_all(b"\n")?;
    }
    rows.flush()?;
    if file_sha256(&fresh.join("meta.json"))? != fresh_meta
        || file_sha256(&merged.join("meta.json"))? != merged_meta
    {
        return Err("index metadata changed during origin export".into());
    }
    write_json(
        &out.join("origins.json"),
        &json!({
            "version":1, "rows":targets.len(), "counts":counts,
            "file":"origins.jsonl", "sha256":file_sha256(&out.join("origins.jsonl"))?,
            "assumption":"output descends from these fresh segments through Interleaver; retain clone/merge commands separately; content equality is not historical provenance",
            "overlap_scope":"all directory entries, including any empty cells skipped by Interleaver; overlap is not evidence of absorption",
        "classification_scope":"sufficient source-disjoint and rewrite evidence, not an execution trace; overlapping equality remains unknown even in one merge call",
            "selected_source_lines":selected, "ordinals_sha256":ordinals_hash,
            "documents":before.len(), "inventory_sha256":inventory_sha256,
            "inventory_encoding":"sorted source line u64 LE, member count u32 LE; exactly one value per document; no deletions",
            "member_identity":"source line and member ordinal; full member bits checked for every member in selected whole output cells",
            "input_cells_scanned":input_cells_scanned, "output_cells_scanned":output_cells.cell_count(),
            "fresh":{"path":fs::canonicalize(fresh)?,"meta_sha256":fresh_meta,"segments":support::segments(&fresh_searcher)},
            "merged":{"path":fs::canonicalize(merged)?,"meta_sha256":merged_meta,"segments":support::segments(&merged_searcher)},
            "source_ingest_sha256":ingest_hash,"source_sha256":ingest.source_sha256,
            "executable":executable_record()?,"argv":std::env::args().collect::<Vec<_>>(),
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        let cell = S2CellId::from_face(0).children()[0];
        let listing = vec![Listing {
            source_line: 1,
            member: 0,
            member_sha256: "geometry".into(),
            contains_center: false,
            edge_indices: vec![0],
        }];
        Target {
            cell,
            same_id: vec![(0, listing.clone())],
            listing,
            source_segments: BTreeSet::from([0]),
            overlaps: vec![(0, cell)],
        }
    }

    #[test]
    fn test_conservative_origin_classes() {
        let mut target = target();
        assert_eq!(classification(&target).0, "source_disjoint");
        target.overlaps.push((1, S2CellId::from_face(0)));
        assert_eq!(classification(&target).0, "unknown");
        target.overlaps[1].1 = target.cell.children()[0];
        assert_eq!(classification(&target).0, "unknown");
        target.same_id[0].1[0].contains_center = true;
        assert_eq!(classification(&target).0, "rewritten");
        target.same_id.clear();
        assert_eq!(classification(&target).0, "rewritten");
    }

    #[test]
    fn test_origin_directory_requires_disjoint_sorted_cells() {
        use common::CountingWriter;
        use tantivy_spatial::shape_index::ShapeIndex;
        let face = S2CellId::from_face(0);
        let child = face.children()[0];
        for (ids, valid) in [
            (vec![child, face.children()[1]], true),
            (vec![face, child], false),
            (vec![child, child], false),
            (vec![face.children()[1], child], false),
        ] {
            let index = ShapeIndex {
                cells: ids.into_iter().map(ShapeCell::new).collect(),
            };
            let mut bytes = Vec::new();
            index.write(&mut CountingWriter::wrap(&mut bytes));
            assert_eq!(
                check_directory(&CellIndexReader::open(&bytes).unwrap()).is_ok(),
                valid
            );
        }
    }

    #[test]
    fn test_whole_cell_composition_proves_rewrite() {
        let mut target = target();
        target.source_segments.insert(1);
        assert_eq!(classification(&target).0, "rewritten");
    }
}
