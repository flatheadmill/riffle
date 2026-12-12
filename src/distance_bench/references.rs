//! Count stored listing references and their current-format byte cost.

use serde::Serialize;
use tantivy_spatial::geometry_set::GeometryKind;

use super::*;

#[derive(Clone, Copy, Default, Serialize)]
struct Counts {
    references: u64,
    edge_free_references: u64,
    edge_occurrences: u64,
    stored_center_inside_references: u64,
}

impl Counts {
    fn add(&mut self, edges: usize, inside: bool) -> Result<()> {
        self.references = self
            .references
            .checked_add(1)
            .ok_or("reference count overflow")?;
        self.edge_free_references = self
            .edge_free_references
            .checked_add(u64::from(edges == 0))
            .ok_or("edge-free count overflow")?;
        self.edge_occurrences = self
            .edge_occurrences
            .checked_add(edges as u64)
            .ok_or("edge occurrence overflow")?;
        self.stored_center_inside_references = self
            .stored_center_inside_references
            .checked_add(u64::from(inside))
            .ok_or("center count overflow")?;
        Ok(())
    }

    fn listing_bytes(&self) -> Result<u64> {
        self.references
            .checked_mul(13)
            .and_then(|n| {
                self.edge_occurrences
                    .checked_mul(4)
                    .and_then(|e| n.checked_add(e))
            })
            .ok_or_else(|| "listing byte count overflow".into())
    }
}

#[derive(Default, Serialize)]
struct Summary {
    counts: Counts,
    references_per_cell: BTreeMap<usize, u64>,
    edge_free_references_per_cell: BTreeMap<usize, u64>,
}

fn measure(reader: &CellIndexReader<'_>, members: u32) -> Result<(Vec<Counts>, Summary)> {
    let mut counts = vec![Counts::default(); members as usize];
    let mut summary = Summary::default();
    let mut previous = None;
    for cell in reader.iter() {
        if !cell.cell_id.is_valid()
            || previous.is_some_and(|last: tantivy_spatial::s2cell_id::S2CellId| {
                last.range_max() >= cell.cell_id.range_min()
            })
        {
            return Err("reference measurement requires sorted disjoint cells".into());
        }
        previous = Some(cell.cell_id);
        *summary
            .references_per_cell
            .entry(cell.shapes.len())
            .or_default() += 1;
        let mut edge_free = 0;
        for shape in cell.shapes {
            let count = counts
                .get_mut(shape.geometry_id.1 as usize)
                .ok_or("listing member outside inventory")?;
            count.add(shape.edge_indices.len(), shape.contains_center)?;
            summary
                .counts
                .add(shape.edge_indices.len(), shape.contains_center)?;
            edge_free += usize::from(shape.edge_indices.is_empty());
        }
        *summary
            .edge_free_references_per_cell
            .entry(edge_free)
            .or_default() += 1;
    }
    Ok((counts, summary))
}

fn missing_listing(counts: Counts, complete_edges: u64) -> bool {
    counts.references == 0 && complete_edges > 0
}

fn section_bytes(cells: u64, counts: Counts) -> Result<(u64, u64)> {
    // A cell has a 12-byte header and a 24-byte directory entry. The footer is 20 bytes.
    let cell_bytes = cells
        .checked_mul(36)
        .and_then(|n| {
            counts
                .references
                .checked_mul(9)
                .and_then(|r| n.checked_add(r))
        })
        .and_then(|n| {
            counts
                .edge_occurrences
                .checked_mul(4)
                .and_then(|e| n.checked_add(e))
        })
        .and_then(|n| n.checked_add(20))
        .ok_or("cell byte count overflow")?;
    let doc_bytes = counts
        .references
        .checked_mul(4)
        .ok_or("document byte count overflow")?;
    Ok((cell_bytes, doc_bytes))
}

fn member_record(
    segment: &Segment,
    edges: &EdgeReader<'_, Sphere>,
    position: u32,
    counts: Counts,
) -> Result<Value> {
    let entry = edges.locate_entry(position);
    let member = entry.to_edge_set();
    let complete_edges: usize = member
        .ring_offsets
        .windows(2)
        .map(|r| match r[1] - r[0] {
            0 => 0,
            1 => 1,
            n => n - 1,
        })
        .sum();
    let kind = match entry.kind {
        GeometryKind::Point => "Point",
        GeometryKind::LineString => "LineString",
        GeometryKind::Polygon => "Polygon",
    };
    Ok(json!({
        "source_line":segment.source_lines[entry.doc_id as usize], "member_in_value":position-entry.head,
        "entry":position, "value_head":entry.head, "kind":kind, "closed":entry.closed,
        "vertices":entry.vertex_count(), "rings":member.ring_offsets.len()-1,
        "complete_edges":complete_edges, "counts":counts, "derived_listing_and_docid_bytes":counts.listing_bytes()?,
    }))
}

pub fn export(dir: &Path, fresh: &Path, out: &Path) -> Result<()> {
    let (ingest, ingest_hash) = support::read_ingest_record(dir)?;
    let (_, fresh_ingest_hash) = support::read_ingest_record(fresh)?;
    if ingest_hash != fresh_ingest_hash {
        return Err("reference byte comparison requires matching ingest receipts".into());
    }
    let meta = file_sha256(&dir.join("meta.json"))?;
    let fresh_meta = file_sha256(&fresh.join("meta.json"))?;
    let index = open_index(dir)?;
    let index_reader = index.reader()?;
    let searcher = index_reader.searcher();
    let segments = load_segments(&searcher, &ingest)?;
    if segments.len() != 1 {
        return Err("reference distribution requires one final segment".into());
    }
    let segment = &segments[0];
    if segment.live.len() != segment.max_doc as usize {
        return Err("reference distribution requires no deleted documents".into());
    }
    let spatial = segment
        .spatial
        .as_ref()
        .ok_or("segment has no spatial data")?;
    let edges = EdgeReader::<Sphere>::open(spatial.edges_bytes())?;
    let cells = CellIndexReader::open(spatial.cells_bytes())?;
    let mut members = 0u64;
    for doc in 0..segment.max_doc {
        let mut heads = edges.value_heads(doc)?;
        let head = heads
            .next()
            .ok_or("reference distribution requires exactly one geometry value per document")?;
        if heads.next().is_some() {
            return Err(
                "reference distribution requires exactly one geometry value per document".into(),
            );
        }
        let entry = edges.locate_entry(head);
        if entry.head != head || entry.doc_id != doc || entry.member_count == 0 {
            return Err("invalid value in reference inventory".into());
        }
        members += u64::from(entry.member_count);
    }
    if members != u64::from(edges.geometry_count()) {
        return Err("member inventory differs from edge reader".into());
    }
    let (counts, summary) = measure(&cells, edges.geometry_count())?;
    let (expected_cells, expected_docids) =
        section_bytes(u64::from(cells.cell_count()), summary.counts)?;
    if expected_cells != spatial.cells_bytes().len() as u64
        || expected_docids != spatial.doc_ids_bytes().len() as u64
    {
        return Err("derived reference bytes differ from stored field sections".into());
    }
    let fresh_index = open_index(fresh)?;
    let fresh_reader = fresh_index.reader()?;
    let fresh_searcher = fresh_reader.searcher();
    let field = fresh_searcher.schema().get_field("geometry")?;
    let mut fresh_sections = Vec::new();
    let mut fresh_cells_bytes = 0u64;
    let mut fresh_docid_bytes = 0u64;
    for reader in fresh_searcher.segment_readers() {
        let spatial =
            SpatialFieldReader::open(reader, field)?.ok_or("fresh segment has no spatial data")?;
        let cell_count = CellIndexReader::open(spatial.cells_bytes())?.cell_count();
        let cell_bytes = spatial.cells_bytes().len() as u64;
        let docid_bytes = spatial.doc_ids_bytes().len() as u64;
        fresh_cells_bytes += cell_bytes;
        fresh_docid_bytes += docid_bytes;
        fresh_sections.push(json!({"segment_id":reader.segment_id().uuid_string(), "cell_count":cell_count, "cells_bytes":cell_bytes, "docids_bytes":docid_bytes}));
    }
    let mut ranked: Vec<u32> = (0..edges.geometry_count()).collect();
    ranked.sort_unstable_by(|&a, &b| {
        counts[b as usize]
            .references
            .cmp(&counts[a as usize].references)
            .then(a.cmp(&b))
    });
    let top: BTreeSet<u32> = ranked.iter().take(1000).copied().collect();
    let mut top_rows = BTreeMap::new();
    fs::create_dir(out)?;
    let path = out.join("members.jsonl");
    let mut rows = BufWriter::new(create_file(&path)?);
    let missing_path = out.join("unlisted-nonempty-members.jsonl");
    let mut missing_rows = BufWriter::new(create_file(&missing_path)?);
    let mut missing_count = 0u64;
    for (position, &count) in counts.iter().enumerate() {
        let position = position as u32;
        let record = member_record(segment, &edges, position, count)?;
        if missing_listing(count, record["complete_edges"].as_u64().unwrap()) {
            serde_json::to_writer(&mut missing_rows, &record)?;
            missing_rows.write_all(b"\n")?;
            missing_count += 1;
        }
        serde_json::to_writer(&mut rows, &record)?;
        rows.write_all(b"\n")?;
        if top.contains(&position) {
            top_rows.insert(position, record);
        }
    }
    rows.flush()?;
    rows.get_ref().sync_all()?;
    missing_rows.flush()?;
    missing_rows.get_ref().sync_all()?;
    let top_members: Vec<_> = ranked
        .iter()
        .take(1000)
        .map(|position| top_rows.remove(position).unwrap())
        .collect();
    let concentration: Vec<_> = [10usize,100,1000].into_iter().map(|n| {
        let references: u64 = ranked.iter().take(n).map(|&i| counts[i as usize].references).sum();
        json!({"top_members_requested":n,"members_included":n.min(ranked.len()),"references":references,
            "total_references":summary.counts.references,"share":if summary.counts.references==0 { None } else { Some(references as f64/summary.counts.references as f64) }})
    }).collect();
    if file_sha256(&dir.join("meta.json"))? != meta
        || file_sha256(&fresh.join("meta.json"))? != fresh_meta
    {
        return Err("index metadata changed during reference measurement".into());
    }
    write_json(
        &out.join("references.json"),
        &json!({
            "version":1, "scope":"whole merged directory; not query-region costs or timing",
            "identity":"one geometry value per document, source ordinal and member ordinal; no deleted documents",
            "documents":segment.max_doc, "members":members, "zero_reference_members":counts.iter().filter(|c| c.references==0).count(),
            "cells":cells.cell_count(), "summary":summary, "concentration":concentration, "top_members":top_members,
            "rank_order":"references descending, then merged entry id ascending",
        "stored_center_inside_references":"counts the stored contains_center flag; no complete parity is computed",
        "interpretation":"Edge-free references measure interior overlap with the directory partition, not the member's own complexity. Neighbouring geometry can subdivide that partition, repeating a large simple polygon's 13-byte listing and docid entry in every covered cell.",
        "unlisted_nonempty_members":{"expected":0,"rows":missing_count,"status":if missing_count==0 { "none found" } else { "finding: nonempty members have no listing" },"file":"unlisted-nonempty-members.jsonl","sha256":file_sha256(&missing_path)?},
            "member_rows":{"file":"members.jsonl","rows":members,"sha256":file_sha256(&path)?},
            "storage":{"formula":"member listing and docid bytes = 13*references + 4*edge occurrences; cells section = 36*cells + 9*references + 4*edge occurrences + 20; docids section = 4*references",
                "scope":"current uncompressed cell format; excludes edge geometry and component/container overhead",
                "derived_listing_and_docid_bytes":summary.counts.listing_bytes()?,"cells_bytes":expected_cells,"docids_bytes":expected_docids,"section_lengths_checked":true},
            "merged":{"path":fs::canonicalize(dir)?,"meta_sha256":meta,"segment_id":segment.id},
            "fresh":{"path":fs::canonicalize(fresh)?,"meta_sha256":fresh_meta,"scope":"section byte totals only, no per-member attribution","cells_bytes":fresh_cells_bytes,"docids_bytes":fresh_docid_bytes,"sections":fresh_sections},
            "source_ingest_sha256":ingest_hash, "source_sha256":ingest.source_sha256,
            "executable":executable_record()?,"argv":std::env::args().collect::<Vec<_>>(),
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use common::CountingWriter;
    use tantivy_spatial::clipped_shape::ClippedShape;
    use tantivy_spatial::s2cell_id::S2CellId;
    use tantivy_spatial::shape_index::{ShapeCell, ShapeIndex};

    use super::*;

    #[test]
    fn test_reference_bytes_and_histograms_match_writer() {
        let mut cell = ShapeCell::new(S2CellId::from_face(0));
        cell.shapes = vec![
            ClippedShape {
                geometry_id: (0, 0),
                contains_center: true,
                edge_indices: vec![],
            },
            ClippedShape {
                geometry_id: (0, 1),
                contains_center: false,
                edge_indices: vec![0, 2],
            },
        ];
        let index = ShapeIndex { cells: vec![cell] };
        let mut cells = Vec::new();
        let mut docids = Vec::new();
        index.write_with_doc_ids(
            &mut CountingWriter::wrap(&mut cells),
            Some(&mut CountingWriter::wrap(&mut docids)),
            Some(&[7, 8]),
        );
        let reader = CellIndexReader::open(&cells).unwrap();
        let (counts, summary) = measure(&reader, 3).unwrap();
        assert_eq!(counts[0].edge_free_references, 1);
        assert_eq!(counts[1].edge_occurrences, 2);
        assert_eq!(counts[2].references, 0);
        assert_eq!(summary.references_per_cell, BTreeMap::from([(2, 1)]));
        assert_eq!(
            summary.edge_free_references_per_cell,
            BTreeMap::from([(1, 1)])
        );
        assert_eq!(
            section_bytes(1, summary.counts).unwrap(),
            (cells.len() as u64, docids.len() as u64)
        );
        assert_eq!(summary.counts.listing_bytes().unwrap(), 34);
        assert!(measure(&reader, 1).is_err());
    }

    #[test]
    fn test_nonempty_members_without_references_are_reported() {
        assert!(missing_listing(Counts::default(), 1));
        assert!(!missing_listing(Counts::default(), 0));
        assert!(!missing_listing(
            Counts {
                references: 1,
                ..Counts::default()
            },
            1
        ));
    }

    #[test]
    fn test_reference_byte_counts_detect_overflow() {
        assert!(section_bytes(u64::MAX, Counts::default()).is_err());
        let counts = Counts {
            references: u64::MAX,
            ..Counts::default()
        };
        assert!(counts.listing_bytes().is_err());
    }
}
