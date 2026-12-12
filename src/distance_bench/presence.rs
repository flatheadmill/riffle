//! Check complete edge presence and the validity of listed edge indices.

use serde::Serialize;
use tantivy_spatial::geometry_set::GeometryKind;

use super::*;

struct Masks {
    offsets: Vec<u64>,
    real: Vec<u64>,
    seen: Vec<u64>,
    edges: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum Mark {
    Real,
    NotEdgeStart,
    IndexOutOfRange,
    MemberOutOfRange,
}

impl Mark {
    fn reason(&self) -> &'static str {
        match self {
            Self::Real => "real edge",
            Self::NotEdgeStart => "index is not an edge start",
            Self::IndexOutOfRange => "index outside its member vertices",
            Self::MemberOutOfRange => "member outside inventory",
        }
    }
}

impl Masks {
    fn new(counts: impl IntoIterator<Item = u64>) -> Result<Self> {
        let mut offsets = vec![0u64];
        for count in counts {
            offsets.push(
                offsets
                    .last()
                    .unwrap()
                    .checked_add(count)
                    .ok_or("vertex prefix overflow")?,
            );
        }
        let words = usize::try_from(
            offsets
                .last()
                .unwrap()
                .checked_add(63)
                .ok_or("mask size overflow")?
                / 64,
        )?;
        Ok(Self {
            offsets,
            real: vec![0; words],
            seen: vec![0; words],
            edges: 0,
        })
    }

    fn define(&mut self, member: usize, vertices: usize, rings: &[usize]) -> Result<()> {
        let count = self.offsets[member + 1] - self.offsets[member];
        if count != vertices as u64
            || rings.len() < 2
            || rings.first() != Some(&0)
            || rings.last() != Some(&vertices)
            || rings.windows(2).any(|r| r[0] > r[1] || r[1] > vertices)
        {
            return Err("vertex prefixes and complete ring inventory disagree".into());
        }
        for ring in rings.windows(2) {
            let end = match ring[1] - ring[0] {
                0 => ring[0],
                1 => ring[1],
                _ => ring[1] - 1,
            };
            for index in ring[0]..end {
                let bit = self.offsets[member]
                    .checked_add(index as u64)
                    .ok_or("edge bit overflow")?;
                self.real[usize::try_from(bit / 64)?] |= 1 << (bit % 64);
                self.edges = self
                    .edges
                    .checked_add(1)
                    .ok_or("real edge count overflow")?;
            }
        }
        Ok(())
    }

    fn mark(&mut self, member: u32, index: u32) -> Result<Mark> {
        let member = member as usize;
        if member >= self.offsets.len() - 1 {
            return Ok(Mark::MemberOutOfRange);
        }
        let vertices = self.offsets[member + 1] - self.offsets[member];
        // Check the member's own span before adding its prefix.
        if u64::from(index) >= vertices {
            return Ok(Mark::IndexOutOfRange);
        }
        let bit = self.offsets[member]
            .checked_add(u64::from(index))
            .ok_or("edge bit overflow")?;
        let word = usize::try_from(bit / 64)?;
        let mask = 1u64 << (bit % 64);
        // Invalid in-range starts still count as seen for the distinct-index total.
        self.seen[word] |= mask;
        Ok(if self.real[word] & mask == 0 {
            Mark::NotEdgeStart
        } else {
            Mark::Real
        })
    }

    fn missing(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.real
            .iter()
            .zip(&self.seen)
            .enumerate()
            .flat_map(move |(word, (&real, &seen))| {
                let mut bits = real & !seen;
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let bit = word as u64 * 64 + u64::from(bits.trailing_zeros());
                    bits &= bits - 1;
                    let member = self.offsets.partition_point(|&offset| offset <= bit) - 1;
                    Some((member as u32, (bit - self.offsets[member]) as u32))
                })
            })
    }

    fn invalid_in_range(&self) -> u64 {
        self.real
            .iter()
            .zip(&self.seen)
            .map(|(&real, &seen)| u64::from((seen & !real).count_ones()))
            .sum()
    }

    fn memory(&self) -> Value {
        json!({"vertex_slots":self.offsets.last().unwrap(),"real_mask_bytes":self.real.len()*8,
            "seen_mask_bytes":self.seen.len()*8,"offset_bytes":self.offsets.len()*8,
            "allocated_buffer_bytes":(self.real.capacity()+self.seen.capacity()+self.offsets.capacity())*8})
    }
}

fn inventory(segment: &Segment, reader: &EdgeReader<'_, Sphere>) -> Result<(Masks, u64)> {
    if segment.live.len() != segment.max_doc as usize {
        return Err("edge presence requires no deleted documents".into());
    }
    let mut members = 0u64;
    for doc in 0..segment.max_doc {
        let mut heads = reader.value_heads(doc)?;
        let head = heads
            .next()
            .ok_or("edge presence requires exactly one geometry value per document")?;
        if heads.next().is_some() {
            return Err("edge presence requires exactly one geometry value per document".into());
        }
        let entry = reader.locate_entry(head);
        if entry.head != head || entry.doc_id != doc || entry.member_count == 0 {
            return Err("invalid edge-presence value inventory".into());
        }
        members += u64::from(entry.member_count);
    }
    if members != u64::from(reader.geometry_count()) {
        return Err("edge-presence member inventory differs".into());
    }
    let mut masks = Masks::new(
        (0..reader.geometry_count()).map(|i| reader.locate_entry(i).vertex_count() as u64),
    )?;
    let mut raw_vertices = 0u64;
    let mut decoded_vertices = 0u64;
    for position in 0..reader.geometry_count() {
        let entry = reader.locate_entry(position);
        if entry.vertex_data.len() % 24 != 0 {
            return Err("Sphere vertex bytes are not triples of binary64".into());
        }
        let raw_count = entry.vertex_data.len() / 24;
        let member = entry.to_edge_set();
        if raw_count != entry.vertex_count() || raw_count != member.vertices.len() {
            return Err("raw and decoded vertex inventory differ".into());
        }
        raw_vertices += raw_count as u64;
        decoded_vertices += member.vertices.len() as u64;
        masks.define(
            position as usize,
            member.vertices.len(),
            &member.ring_offsets,
        )?;
    }
    if masks.offsets.last().copied() != Some(raw_vertices) || raw_vertices != decoded_vertices {
        return Err("final vertex prefix differs from complete reader inventory".into());
    }
    Ok((masks, raw_vertices))
}

fn identity(segment: &Segment, reader: &EdgeReader<'_, Sphere>, member: u32) -> Value {
    if member >= reader.geometry_count() {
        return json!({"stored_member":member,"source_line":null,"member_in_value":null});
    }
    let entry = reader.locate_entry(member);
    let kind = match entry.kind {
        GeometryKind::Point => "Point",
        GeometryKind::LineString => "LineString",
        GeometryKind::Polygon => "Polygon",
    };
    json!({"stored_member":member,"source_line":segment.source_lines[entry.doc_id as usize],
        "member_in_value":member-entry.head,"kind":kind})
}

fn row(writer: &mut BufWriter<fs::File>, record: &Value) -> Result<()> {
    serde_json::to_writer(&mut *writer, record)?;
    writer.write_all(b"\n")?;
    Ok(())
}

#[derive(Default, Serialize)]
struct Counts {
    documents: u64,
    members: u64,
    vertices: u64,
    real_edges: u64,
    cells: u64,
    references: u64,
    edge_occurrences: u64,
    missing_real_edges: u64,
    invalid_listing_occurrences: u64,
    distinct_invalid_in_range_starts: u64,
}

fn scan(label: &str, dir: &Path, out: &Path, reference: &Value) -> Result<Value> {
    let (ingest, ingest_hash) = support::read_ingest_record(dir)?;
    let meta = file_sha256(&dir.join("meta.json"))?;
    if reference[label]["meta_sha256"] != meta || reference["source_ingest_sha256"] != ingest_hash {
        return Err("edge-presence input differs from reference measurement".into());
    }
    let index = open_index(dir)?;
    let index_reader = index.reader()?;
    let searcher = index_reader.searcher();
    let segments = load_segments(&searcher, &ingest)?;
    if label == "merged" && segments.len() != 1 {
        return Err("merged edge presence requires one segment".into());
    }
    let missing_path = out.join(format!("{label}-missing-edges.jsonl"));
    let invalid_path = out.join(format!("{label}-invalid-listings.jsonl"));
    let mut missing_rows = BufWriter::new(create_file(&missing_path)?);
    let mut invalid_rows = BufWriter::new(create_file(&invalid_path)?);
    let mut totals = Counts::default();
    let mut segment_rows = Vec::new();
    for segment in &segments {
        let spatial = segment
            .spatial
            .as_ref()
            .ok_or("edge-presence segment has no spatial data")?;
        let edges = EdgeReader::<Sphere>::open(spatial.edges_bytes())?;
        let (mut masks, vertices) = inventory(segment, &edges)?;
        let memory = masks.memory();
        let cells = CellIndexReader::open(spatial.cells_bytes())?;
        let mut counts = Counts {
            documents: u64::from(segment.max_doc),
            members: u64::from(edges.geometry_count()),
            vertices,
            real_edges: masks.edges,
            cells: u64::from(cells.cell_count()),
            ..Counts::default()
        };
        let mut previous = None;
        for cell in cells.iter() {
            if !cell.cell_id.is_valid()
                || previous.is_some_and(|last: tantivy_spatial::s2cell_id::S2CellId| {
                    last.range_max() >= cell.cell_id.range_min()
                })
            {
                return Err("edge presence requires sorted disjoint cells".into());
            }
            previous = Some(cell.cell_id);
            for shape in cell.shapes {
                counts.references = counts
                    .references
                    .checked_add(1)
                    .ok_or("reference overflow")?;
                if shape.geometry_id.1 >= edges.geometry_count() && shape.edge_indices.is_empty() {
                    return Err("listing with no edges names a member outside inventory".into());
                }
                for index in shape.edge_indices {
                    counts.edge_occurrences = counts
                        .edge_occurrences
                        .checked_add(1)
                        .ok_or("occurrence overflow")?;
                    let mark = masks.mark(shape.geometry_id.1, index)?;
                    if mark != Mark::Real {
                        counts.invalid_listing_occurrences += 1;
                        row(
                            &mut invalid_rows,
                            &json!({"segment_id":segment.id,"cell_id":format!("{:016x}",cell.cell_id.0),
                            "member":identity(segment,&edges,shape.geometry_id.1),"edge_index":index,"reason":mark.reason()}),
                        )?;
                    }
                }
            }
        }
        if counts.references.checked_mul(4) != Some(spatial.doc_ids_bytes().len() as u64) {
            return Err("edge-presence reference count differs from document-id bytes".into());
        }
        if label == "fresh" {
            let expected = reference["fresh"]["sections"]
                .as_array()
                .ok_or("reference report lacks fresh sections")?
                .iter()
                .find(|r| r["segment_id"] == segment.id)
                .ok_or("fresh segment missing from reference report")?;
            if expected["docids_bytes"] != spatial.doc_ids_bytes().len() as u64
                || expected["cells_bytes"] != spatial.cells_bytes().len() as u64
                || expected["cell_count"] != cells.cell_count()
            {
                return Err("fresh segment differs from reference measurement".into());
            }
        }
        for (member, edge) in masks.missing() {
            counts.missing_real_edges += 1;
            row(
                &mut missing_rows,
                &json!({"segment_id":segment.id,"member":identity(segment,&edges,member),"edge_index":edge}),
            )?;
        }
        counts.distinct_invalid_in_range_starts = masks.invalid_in_range();
        totals.documents += counts.documents;
        totals.members += counts.members;
        totals.vertices += counts.vertices;
        totals.real_edges += counts.real_edges;
        totals.cells += counts.cells;
        totals.references += counts.references;
        totals.edge_occurrences += counts.edge_occurrences;
        totals.missing_real_edges += counts.missing_real_edges;
        totals.invalid_listing_occurrences += counts.invalid_listing_occurrences;
        totals.distinct_invalid_in_range_starts += counts.distinct_invalid_in_range_starts;
        segment_rows.push(json!({"segment_id":segment.id,"counts":counts,"memory":memory,"raw_vertex_slices":vertices,"prefix_and_ring_inventory_checked":true}));
    }
    if label == "merged" {
        if reference["summary"]["counts"]["references"] != totals.references
            || reference["summary"]["counts"]["edge_occurrences"] != totals.edge_occurrences
            || reference["cells"] != totals.cells
            || reference["members"] != totals.members
        {
            return Err("merged totals differ from reference measurement".into());
        }
    } else if reference["fresh"]["docids_bytes"].as_u64() != totals.references.checked_mul(4)
        || reference["fresh"]["sections"].as_array().unwrap().len() != segments.len()
    {
        return Err("fresh totals differ from reference measurement".into());
    }
    for writer in [&mut missing_rows, &mut invalid_rows] {
        writer.flush()?;
        writer.get_ref().sync_all()?;
    }
    if file_sha256(&dir.join("meta.json"))? != meta {
        return Err("index metadata changed during edge presence check".into());
    }
    Ok(
        json!({"index":label,"index_path":fs::canonicalize(dir)?,"index_meta_sha256":meta,"source_ingest_sha256":ingest_hash,
        "counts":totals,"segments":segment_rows,"every_real_member_edge_is_listed":totals.missing_real_edges==0,
        "every_listed_index_is_a_real_member_edge":totals.invalid_listing_occurrences==0,
        "missing_edges":{"file":missing_path.file_name().and_then(|name| name.to_str()).unwrap(),"rows":totals.missing_real_edges,"sha256":file_sha256(&missing_path)?},
        "invalid_occurrences":{"file":invalid_path.file_name().and_then(|name| name.to_str()).unwrap(),"rows":totals.invalid_listing_occurrences,"sha256":file_sha256(&invalid_path)?}}),
    )
}

pub fn export(fresh: &Path, merged: &Path, references: &Path, out: &Path) -> Result<bool> {
    let bytes = fs::read(references)?;
    let reference_hash = sha256(&bytes);
    let reference: Value = serde_json::from_slice(&bytes)?;
    fs::create_dir(out)?;
    let results = [
        scan("fresh", fresh, out, &reference)?,
        scan("merged", merged, out, &reference)?,
    ];
    for (label, directory) in [("fresh", fresh), ("merged", merged)] {
        if reference[label]["meta_sha256"] != file_sha256(&directory.join("meta.json"))?
            || reference["source_ingest_sha256"]
                != file_sha256(&directory.join("source-ingest.json"))?
        {
            return Err("input identity changed during edge presence check".into());
        }
    }
    if file_sha256(references)? != reference_hash {
        return Err("reference report changed during edge presence check".into());
    }
    let pass = results.iter().all(|r| {
        r["every_real_member_edge_is_listed"] == true
            && r["every_listed_index_is_a_real_member_edge"] == true
    });
    write_json(
        &out.join("presence.json"),
        &json!({"version":1,"status":if pass { "passed" } else { "findings" },"pass":pass,
        "scope":"Every real stored edge appears at least once, and every listed edge index names a real edge of its member. No partial-arc coverage, clipping-bound or parity claim.",
        "edge_definition":"Each consecutive pair in a ring is an edge; a singleton is one degenerate edge. Stored zero-length edges count. A longer ring's closing vertex is not an edge start. Repeated valid references are legitimate.",
        "inventory":"Exactly one value per live source document, no deletions. Member prefixes are checked against decoded ring ranges and the sum of raw vertex slices. The reader has no separate total-vertex footer.",
        "finding_counts":"Missing real edges are distinct inventory edges. Invalid listing rows are occurrences, not distinct indices. Distinct invalid in-range starts are counted separately; out-of-range occurrences never touch either mask.",
        "expected_missing_edges":0,"expected_invalid_occurrences":0,"references":{"path":fs::canonicalize(references)?,"sha256":reference_hash},
        "results":results,"executable":executable_record()?,"argv":std::env::args().collect::<Vec<_>>()}),
    )?;
    Ok(pass)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ring_starts_singletons_and_empty_members() {
        let mut masks = Masks::new([0, 1, 7]).unwrap();
        masks.define(0, 0, &[0, 0]).unwrap();
        masks.define(1, 1, &[0, 1]).unwrap();
        masks.define(2, 7, &[0, 3, 7]).unwrap();
        assert_eq!(masks.edges, 6);
        assert_eq!(
            masks.missing().collect::<Vec<_>>(),
            [(1, 0), (2, 0), (2, 1), (2, 3), (2, 4), (2, 5)]
        );
        assert_eq!(masks.mark(2, 2).unwrap(), Mark::NotEdgeStart);
        assert_eq!(masks.mark(2, 2).unwrap(), Mark::NotEdgeStart);
        assert_eq!(masks.invalid_in_range(), 1);
        assert_eq!(masks.mark(1, 0).unwrap(), Mark::Real);
        assert_eq!(masks.mark(1, 0).unwrap(), Mark::Real);
        assert_eq!(masks.missing().count(), 5);
    }

    #[test]
    fn test_bad_index_cannot_mark_the_next_member() {
        let mut masks = Masks::new([1, 1]).unwrap();
        masks.define(0, 1, &[0, 1]).unwrap();
        masks.define(1, 1, &[0, 1]).unwrap();
        assert_eq!(masks.mark(0, 1).unwrap(), Mark::IndexOutOfRange);
        assert_eq!(masks.mark(2, 0).unwrap(), Mark::MemberOutOfRange);
        assert_eq!(masks.missing().collect::<Vec<_>>(), [(0, 0), (1, 0)]);
        assert_eq!(masks.invalid_in_range(), 0);
    }

    #[test]
    fn test_stored_zero_length_line_edge_is_real() {
        use common::CountingWriter;
        use tantivy_spatial::edge_writer::EdgeWriter;
        let set = geometry_set_from_geojson::<Sphere>(
            0,
            &json!({
                "type":"LineString", "coordinates":[[-85.2,44.7],[-85.2,44.7]]
            }),
        )
        .unwrap();
        let mut bytes = Vec::new();
        let mut target = CountingWriter::wrap(&mut bytes);
        let mut writer = EdgeWriter::<Sphere, _>::new(&mut target);
        writer.insert(&set);
        writer.finish();
        let reader = EdgeReader::<Sphere>::open(&bytes).unwrap();
        let mut live = BitSet::with_max_value(1);
        live.insert(0);
        let segment = Segment {
            id: "test".to_string(),
            spatial: None,
            source_lines: vec![1],
            live,
            max_doc: 1,
        };
        let (mut masks, vertices) = inventory(&segment, &reader).unwrap();
        assert_eq!(vertices, 2);
        assert_eq!(masks.edges, 1);
        assert_eq!(masks.mark(0, 0).unwrap(), Mark::Real);
        assert_eq!(masks.missing().count(), 0);
        assert_eq!(masks.mark(0, 1).unwrap(), Mark::NotEdgeStart);
    }

    #[test]
    fn test_prefix_ring_disagreement_is_an_error() {
        let mut masks = Masks::new([3]).unwrap();
        assert!(masks.define(0, 2, &[0, 2]).is_err());
        assert!(masks.define(0, 3, &[1, 3]).is_err());
        assert!(masks.define(0, 3, &[0, 3, 2, 3]).is_err());
        assert!(Masks::new([u64::MAX, 1]).is_err());
    }
}
