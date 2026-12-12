//! Raw complete members and every occurrence of their cell listings.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;

use serde_json::{json, Value};
use tantivy_spatial::cell_index_reader::CellIndexReader;
use tantivy_spatial::clip_options::ClipOptions;
use tantivy_spatial::clipped_shape::ClippedShape;
use tantivy_spatial::clipper::Clipper;
use tantivy_spatial::edge_reader::EdgeReader;
use tantivy_spatial::geometry_set::GeometrySet;
use tantivy_spatial::s2cell_id::S2CellId;
use tantivy_spatial::s2edge_clipping::{EDGE_CLIP_ERROR_UV_COORD, FACE_CLIP_ERROR_UV_COORD};
use tantivy_spatial::s2padded_cell::S2PaddedCell;
use tantivy_spatial::sphere::Sphere;
use tantivy_spatial::surface::Surface;

use super::direct::DirectQuery;
use super::support::{self, create_file, file_sha256, write_json, Result};
use super::{executable_record, load_ordinals, load_queries, load_segments, open_index, Segment};

fn bits<const N: usize>(point: [f64; N]) -> [String; N] {
    point.map(|v| format!("{:016x}", v.to_bits()))
}

fn bound_bits(cell: S2CellId, padding: f64) -> [String; 4] {
    let rect = S2PaddedCell::<Sphere>::new(cell, padding).bound();
    bits([rect[0].lo(), rect[0].hi(), rect[1].lo(), rect[1].hi()])
}

fn complement(listed: &[S2CellId]) -> Result<Vec<S2CellId>> {
    fn visit(cell: S2CellId, listed: &[S2CellId], omitted: &mut Vec<S2CellId>) {
        if listed.is_empty() {
            omitted.push(cell);
        } else if listed[0] == cell {
            assert_eq!(listed.len(), 1);
        } else {
            assert!(!cell.is_leaf());
            assert!(cell.contains(listed[0]));
            assert!(cell.contains(*listed.last().unwrap()));
            let mut start = 0;
            for child in cell.children() {
                let end = listed.partition_point(|id| id.0 <= child.range_max().0);
                visit(child, &listed[start..end], omitted);
                start = end;
            }
            assert_eq!(start, listed.len());
        }
    }

    let mut listed = listed.to_vec();
    listed.sort_unstable();
    if listed.iter().any(|id| !id.is_valid())
        || listed.windows(2).any(|pair| pair[0].intersects(pair[1]))
    {
        return Err("member listings must be valid, distinct and non-nested".into());
    }
    let mut omitted = Vec::new();
    let mut start = 0;
    for face in 0..6 {
        let end = listed.partition_point(|id| id.face() <= face);
        visit(S2CellId::from_face(face), &listed[start..end], &mut omitted);
        start = end;
    }
    assert_eq!(start, listed.len());
    Ok(omitted)
}

struct SelectedMember {
    source_line: u64,
    head: u32,
    member: usize,
    closed: bool,
    cells: Vec<S2CellId>,
}

struct Output {
    members: BufWriter<File>,
    listings: BufWriter<File>,
    omitted: BufWriter<File>,
    member_count: u64,
    listing_count: u64,
    omitted_count: u64,
    cells_scanned: u64,
    shape_refs_scanned: u64,
}

impl Output {
    fn new(out: &Path) -> Result<Self> {
        fs::create_dir(out)?;
        Ok(Self {
            members: BufWriter::new(create_file(&out.join("members.jsonl"))?),
            listings: BufWriter::new(create_file(&out.join("listings.jsonl"))?),
            omitted: BufWriter::new(create_file(&out.join("omitted.jsonl"))?),
            member_count: 0,
            listing_count: 0,
            omitted_count: 0,
            cells_scanned: 0,
            shape_refs_scanned: 0,
        })
    }

    fn members(
        &mut self,
        collection: &str,
        source_line: Option<u64>,
        head: u32,
        set: &GeometrySet<Sphere>,
        edge: impl Fn(usize, u32) -> ([f64; 3], [f64; 3]),
    ) -> Result<()> {
        for (position, member) in set.members.iter().enumerate() {
            let mut edges = Vec::new();
            for ring in member.ring_offsets.windows(2) {
                let end = if ring[1] == ring[0] + 1 {
                    ring[1]
                } else {
                    ring[1].saturating_sub(1)
                };
                for index in ring[0]..end {
                    let (a, b) = edge(position, index as u32);
                    edges.push(json!({"index":index, "a_bits":bits(a), "b_bits":bits(b)}));
                }
            }
            let mut frame_checks = Vec::new();
            for point in member
                .vertices
                .first()
                .into_iter()
                .chain(member.vertices.last())
            {
                for face in 0..6 {
                    let (u, v) = Sphere::point_to_face_uv(face, point);
                    if u.is_finite() && v.is_finite() {
                        frame_checks.push(
                            json!({"face":face, "preferred_face":Sphere::get_face(point),
                                "xyz_bits":bits(*point), "uv_bits":bits([u,v])}),
                        );
                    }
                }
            }
            serde_json::to_writer(
                &mut self.members,
                &json!({
                    "collection":collection, "member":head + position as u32,
                    "source_line":source_line, "value_head":head, "member_in_value":position,
                    "closed":member.closed, "contains_hilbert_start":member.contains_hilbert_start,
                    "vertex_count":member.vertices.len(), "ring_offsets":member.ring_offsets,
                    "edges":edges, "frame_checks":frame_checks,
                }),
            )?;
            self.members.write_all(b"\n")?;
            self.member_count += 1;
        }
        Ok(())
    }

    fn listing(
        &mut self,
        collection: &str,
        source_line: Option<u64>,
        cell: S2CellId,
        shape: &ClippedShape,
        complete_center_inside: bool,
    ) -> Result<()> {
        let error = FACE_CLIP_ERROR_UV_COORD + EDGE_CLIP_ERROR_UV_COORD;
        let mut bounds = serde_json::Map::new();
        for (name, padding) in [
            ("nominal", 0.0),
            ("padded", Sphere::CELL_PADDING),
            ("support", Sphere::CELL_PADDING + error),
        ] {
            bounds.insert(name.into(), json!(bound_bits(cell, padding)));
        }
        serde_json::to_writer(
            &mut self.listings,
            &json!({
                "collection":collection, "member":shape.geometry_id.1, "source_line":source_line,
                "cell_id":format!("{:016x}",cell.0), "face":cell.face(), "level":cell.level(),
                "bounds_bits":bounds, "center_bits":bits(Sphere::cell_center(cell)),
                "contains_center":shape.contains_center, "complete_center_inside":complete_center_inside,
                "edge_indices":shape.edge_indices, "merge_origin":"not recorded",
            }),
        )?;
        self.listings.write_all(b"\n")?;
        self.listing_count += 1;
        Ok(())
    }

    fn omitted(
        &mut self,
        collection: &str,
        source_line: Option<u64>,
        member: u32,
        listed: &[S2CellId],
        mut contains: impl FnMut(&[f64; 3]) -> Result<bool>,
    ) -> Result<()> {
        for cell in complement(listed)? {
            let center = Sphere::cell_center(cell);
            serde_json::to_writer(
                &mut self.omitted,
                &json!({
                    "collection":collection, "member":member, "source_line":source_line,
                    "cell_id":format!("{:016x}",cell.0), "face":cell.face(), "level":cell.level(),
                    "bounds_bits":{"nominal":bound_bits(cell, 0.0)}, "center_bits":bits(center),
                    "complete_center_inside":contains(&center)?,
                }),
            )?;
            self.omitted.write_all(b"\n")?;
            self.omitted_count += 1;
        }
        Ok(())
    }

    fn finish(mut self, out: &Path, identity: Value) -> Result<()> {
        self.members.flush()?;
        self.listings.flush()?;
        self.omitted.flush()?;
        self.members.get_ref().sync_all()?;
        self.listings.get_ref().sync_all()?;
        self.omitted.get_ref().sync_all()?;
        write_json(
            &out.join("manifest.json"),
            &json!({
                "version":3, "identity":identity, "executable":executable_record()?,
                "argv":std::env::args().collect::<Vec<_>>(),
                "members":self.member_count, "listings":self.listing_count,
                "omitted_cells":self.omitted_count,
                "directory_cells_scanned":self.cells_scanned, "shape_refs_scanned":self.shape_refs_scanned,
                "members_sha256":file_sha256(&out.join("members.jsonl"))?,
                "listings_sha256":file_sha256(&out.join("listings.jsonl"))?,
                "omitted_sha256":file_sha256(&out.join("omitted.jsonl"))?,
                "nominal_face_bounds_bits":(0..6).map(|face| bound_bits(S2CellId::from_face(face), 0.0)).collect::<Vec<_>>(),
                "padding_bits":format!("{:016x}",Sphere::CELL_PADDING.to_bits()),
                "clip_error_bits":format!("{:016x}",(FACE_CLIP_ERROR_UV_COORD + EDGE_CLIP_ERROR_UV_COORD).to_bits()),
                "bounds":"actual S2PaddedCell::new bounds at zero, P, and P plus clipping error; binary64 bits",
                "center_containment":"complete-ring parity from checked exterior points; stored initial bit not used",
                "scope":"listing and nominal-complement export; no exact floating-point ownership claim",
            }),
        )?;
        Ok(())
    }
}

fn parity_charge(edges: u64, listed: u64, omitted: u64) -> Result<u64> {
    listed
        .checked_add(omitted)
        .and_then(|centers| centers.checked_mul(edges))
        .and_then(|tests| tests.checked_mul(2))
        .ok_or_else(|| "parity charge overflow".into())
}

fn parity_preflight(segments: &[Segment], selected: &BTreeSet<u64>, maximum: u64) -> Result<Value> {
    let mut total = 0u64;
    let mut members = Vec::new();
    let mut open_members = 0u64;
    for segment in segments {
        let Some(spatial) = &segment.spatial else {
            continue;
        };
        let edges = EdgeReader::<Sphere>::open(spatial.edges_bytes())?;
        let mut closed = BTreeMap::<u32, (u64, u32, usize, u64, Vec<S2CellId>)>::new();
        for doc in 0..segment.max_doc {
            let line = segment.source_lines[doc as usize];
            if !selected.contains(&line) {
                continue;
            }
            for head in edges.value_heads(doc)? {
                let (_, value) = edges.read_geometry_set(head);
                for (member, shape) in value.members.iter().enumerate() {
                    if shape.closed {
                        let count = shape
                            .ring_offsets
                            .windows(2)
                            .map(|ring| match ring[1] - ring[0] {
                                0 => 0,
                                1 => 1,
                                n => n - 1,
                            })
                            .sum::<usize>() as u64;
                        closed.insert(
                            head + member as u32,
                            (line, head, member, count, Vec::new()),
                        );
                    } else {
                        open_members += 1;
                    }
                }
            }
        }
        if closed.is_empty() {
            continue;
        }
        let cells = CellIndexReader::open(spatial.cells_bytes())?;
        for cell in cells.iter() {
            for shape in &cell.shapes {
                if let Some((_, _, _, _, listed)) = closed.get_mut(&shape.geometry_id.1) {
                    listed.push(cell.cell_id);
                }
            }
        }
        for (_, (line, head, member, edges, listed)) in closed {
            let omitted = complement(&listed)?.len() as u64;
            let charge = parity_charge(edges, listed.len() as u64, omitted)?;
            total = total
                .checked_add(charge)
                .ok_or("total parity charge overflow")?;
            members.push(
                json!({"segment_id":segment.id, "source_line":line, "value_head":head,
                "member_in_value":member, "edges":edges, "listing_centers":listed.len(),
                "omitted_centers":omitted, "upper_bound_crossing_tests":charge}),
            );
        }
    }
    Ok(
        json!({"maximum_crossing_tests":maximum, "upper_bound_crossing_tests":total,
        "exceeded":total > maximum, "closed_members":members, "open_members_without_parity":open_members,
        "method":"two crossing tests per closed-member edge for every listing and maximal-complement center; cap shortcuts can reduce actual work",
        "scope":"all members of every selected complete value; no parity performed in preflight"}),
    )
}

pub fn stored(dir: &Path, ordinals: &Path, out: &Path, maximum: Option<u64>) -> Result<()> {
    let (ingest, ingest_hash) = support::read_ingest_record(dir)?;
    let meta_hash = file_sha256(&dir.join("meta.json"))?;
    let index = open_index(dir)?;
    let reader = index.reader()?;
    let searcher = reader.searcher();
    let segments = load_segments(&searcher, &ingest)?;
    let (selected, ordinals_hash) = load_ordinals(&segments, Some(ordinals))?;
    let selected = selected.unwrap();
    let preflight = maximum
        .map(|limit| parity_preflight(&segments, &selected, limit))
        .transpose()?;
    if preflight
        .as_ref()
        .is_some_and(|record| record["exceeded"] == true)
    {
        if file_sha256(&dir.join("meta.json"))? != meta_hash {
            return Err("index metadata changed during parity preflight".into());
        }
        fs::create_dir(out)?;
        write_json(
            &out.join("budget-exceeded.json"),
            &json!({
                "status":"not completed", "parity_preflight":preflight,
                "index_path":fs::canonicalize(dir)?, "index_meta_sha256":meta_hash,
                "source_ingest_sha256":ingest_hash, "source_sha256":ingest.source_sha256,
                "ordinals_sha256":ordinals_hash, "selected_source_lines":selected,
                "executable":executable_record()?, "argv":std::env::args().collect::<Vec<_>>(),
            }),
        )?;
        return Err("listing parity charge exceeds declared budget; no parity performed".into());
    }
    let mut output = Output::new(out)?;
    let mut actual_crossings = 0u64;
    let mut unindexed = Vec::new();
    for segment in &segments {
        let mut wanted = BTreeMap::new();
        let mut complete = HashMap::new();
        if let Some(spatial) = &segment.spatial {
            let edges = EdgeReader::<Sphere>::open(spatial.edges_bytes())?;
            for doc in 0..segment.max_doc {
                let line = segment.source_lines[doc as usize];
                if !selected.contains(&line) {
                    continue;
                }
                let heads: Vec<_> = edges.value_heads(doc)?.collect();
                if heads.is_empty() {
                    unindexed.push(line);
                }
                for head in heads {
                    let (_, set) = edges.read_geometry_set(head);
                    output.members(&segment.id, Some(line), head, &set, |member, index| {
                        edges.locate_entry(head + member as u32).edge(index)
                    })?;
                    for member in 0..set.members.len() {
                        wanted.insert(
                            head + member as u32,
                            SelectedMember {
                                source_line: line,
                                head,
                                member,
                                closed: set.members[member].closed,
                                cells: Vec::new(),
                            },
                        );
                    }
                    complete.insert(
                        head,
                        DirectQuery::new(set).map_err(|e| format!("source line {line}: {e}"))?,
                    );
                }
            }
            // Scan every cell, including distant occurrences. Edge-directed lookups would
            // miss unsupported listings and cannot establish that all occurrences were read.
            let cells = CellIndexReader::open(spatial.cells_bytes())?;
            for cell in cells.iter() {
                output.cells_scanned += 1;
                for shape in &cell.shapes {
                    output.shape_refs_scanned += 1;
                    if let Some(selected) = wanted.get_mut(&shape.geometry_id.1) {
                        let line = selected.source_line;
                        let (inside, count) = complete[&selected.head]
                            .member_contains_counted(
                                selected.member,
                                &Sphere::cell_center(cell.cell_id),
                            )
                            .map_err(|e| {
                                format!("source line {line}, cell {}: {e}", cell.cell_id.0)
                            })?;
                        actual_crossings = actual_crossings
                            .checked_add(count)
                            .ok_or("actual parity count overflow")?;
                        output.listing(&segment.id, Some(line), cell.cell_id, shape, inside)?;
                        selected.cells.push(cell.cell_id);
                    }
                }
            }
            for (id, selected) in &wanted {
                if selected.closed {
                    output
                        .omitted(
                            &segment.id,
                            Some(selected.source_line),
                            *id,
                            &selected.cells,
                            |center| {
                                let (inside, count) = complete[&selected.head]
                                    .member_contains_counted(selected.member, center)?;
                                actual_crossings = actual_crossings
                                    .checked_add(count)
                                    .ok_or("actual parity count overflow")?;
                                Ok(inside)
                            },
                        )
                        .map_err(|e| {
                            format!("source line {}, member {id}: {e}", selected.source_line)
                        })?;
                }
            }
        } else {
            unindexed.extend(
                segment
                    .source_lines
                    .iter()
                    .copied()
                    .filter(|line| selected.contains(line)),
            );
        }
    }
    if let Some(record) = &preflight {
        if actual_crossings > record["upper_bound_crossing_tests"].as_u64().unwrap() {
            return Err("actual parity count exceeded preflight charge".into());
        }
    }
    unindexed.sort_unstable();
    if file_sha256(&dir.join("meta.json"))? != meta_hash {
        return Err("index metadata changed during listing export".into());
    }
    output.finish(out,json!({
        "kind":"stored", "scope":"selected live source ordinals", "population_documents":selected.len(),
        "parity_preflight":preflight, "actual_parity_crossing_tests":actual_crossings,
        "ordinals_sha256":ordinals_hash, "unindexed_source_lines":unindexed,
        "source_ingest":ingest, "source_ingest_sha256":ingest_hash,
        "index_path":fs::canonicalize(dir)?, "index_meta_sha256":meta_hash,
        "segments":support::segments(&searcher),
    }))
}

pub fn queries(queries: &Path, out: &Path) -> Result<()> {
    let (queries, manifest_hash) = load_queries(queries)?;
    let mut output = Output::new(out)?;
    let mut records = Vec::new();
    for query in queries {
        let index = Clipper::new(ClipOptions::default()).build(std::slice::from_ref(&query.set));
        let complete = DirectQuery::new(query.set.clone())?;
        let mut listed = vec![Vec::new(); query.set.members.len()];
        output.members(&query.name, None, 0, &query.set, |member, index| {
            let vertices = &query.set.members[member].vertices;
            let i = index as usize;
            // QueryEdgeProvider uses consecutive vertices, or the point twice.
            (
                vertices[i],
                vertices[if vertices.len() == 1 { i } else { i + 1 }],
            )
        })?;
        for cell in &index.cells {
            output.cells_scanned += 1;
            for shape in &cell.shapes {
                output.shape_refs_scanned += 1;
                let inside = complete.member_contains(
                    shape.geometry_id.1 as usize,
                    &Sphere::cell_center(cell.cell_id),
                )?;
                output.listing(&query.name, None, cell.cell_id, shape, inside)?;
                listed[shape.geometry_id.1 as usize].push(cell.cell_id);
            }
        }
        for (member, cells) in listed.iter().enumerate() {
            if query.set.members[member].closed {
                output.omitted(&query.name, None, member as u32, cells, |center| {
                    complete.member_contains(member, center)
                })?;
            }
        }
        records.push(query.record);
    }
    output.finish(out,json!({"kind":"query", "scope":"every member and cell of each query index", "query_manifest_sha256":manifest_hash, "queries":records}))
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_parity_charge_counts_both_origins_and_detects_overflow() {
        assert_eq!(super::parity_charge(3, 4, 5).unwrap(), 54);
        assert_eq!(super::parity_charge(0, 4, 5).unwrap(), 0);
        assert!(super::parity_charge(u64::MAX, 1, 0).is_err());
        assert!(super::parity_charge(1, u64::MAX, 1).is_err());
    }
    use super::*;

    #[test]
    fn test_complement_empty_and_complete() {
        let faces: Vec<_> = (0..6).map(S2CellId::from_face).collect();
        assert_eq!(complement(&[]).unwrap(), faces);
        assert!(complement(&faces).unwrap().is_empty());
    }

    #[test]
    fn test_complement_partitions_leaf_ranges() {
        let face = S2CellId::from_face(4);
        let listed = vec![
            face.child(2).child(0),
            face.child(0),
            face.child(3).child(1).child(2),
        ];
        let omitted = complement(&listed).unwrap();
        let mut partition = listed.clone();
        partition.extend(omitted);
        partition.sort_unstable();
        assert_eq!(partition[0].range_min().0, 1);
        assert_eq!(partition.last().unwrap().range_max().0, (6_u64 << 61) - 1);
        for pair in partition.windows(2) {
            assert_eq!(pair[0].range_max().0 + 2, pair[1].range_min().0);
        }
        assert_eq!(
            complement(&[face.child_begin_at_level(30)]).unwrap().len(),
            95
        );
    }

    #[test]
    fn test_complement_rejects_nested_and_duplicate_cells() {
        let face = S2CellId::from_face(2);
        assert!(complement(&[face, face]).is_err());
        assert!(complement(&[face, face.child(1)]).is_err());
        assert!(complement(&[S2CellId(0)]).is_err());
    }
}
