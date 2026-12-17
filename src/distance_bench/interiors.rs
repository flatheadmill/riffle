//! Check support for bulk admission. A point inside a listed member
//! suffices. This does not check for missing listings or missing edges.

use std::thread;

use serde::Serialize;
use tantivy_spatial::crossings::S2EdgeCrosser;
use tantivy_spatial::geometry_set::{EdgeSet, GeometryKind};
use tantivy_spatial::math::{dot, norm2};
use tantivy_spatial::s2cell_id::S2CellId;
use tantivy_spatial::s2loop_measures::is_normalized;
use tantivy_spatial::sphere::ORIGIN;
use tantivy_spatial::surface::Surface;

use super::*;

type Point = [f64; 3];

#[derive(Debug, Default, Serialize)]
struct Counts {
    cells: u32,
    references: u64,
    edge_occurrences: u64,
    edge_free: u64,
    polygons: u64,
    rings: u64,
    centers_checked: u64,
    vertex_visits_per_origin: u64,
}

// A cap smaller than a hemisphere contains the minor arcs between
// its points. Require both origins well outside the cap of each ring.
// Never use a stored flag to decide where a ray starts.
fn check_ring(ring: &[Point], other: &Point) -> Result<()> {
    if ring.len() < 4 || ring.first() != ring.last() {
        return Err("expected a closed ring".into());
    }
    let axis = &ring[0];
    let mut cosine = 1.0_f64;
    for vertex in ring {
        let error = (norm2(vertex) - 1.0).abs();
        if !error.is_finite() || error >= 5.0 * f64::EPSILON {
            return Err("invalid ring vertex".into());
        }
        cosine = cosine.min(dot(axis, vertex));
    }
    if cosine <= 0.5 || dot(axis, &ORIGIN).max(dot(axis, other)) >= cosine - 1e-12 {
        return Err("cannot establish two exterior origins for this ring".into());
    }
    if !is_normalized(ring) {
        return Err("ring is not normalized".into());
    }
    if Sphere::origin_inside(ring) {
        return Err("computed origin state disagrees with the exterior cap".into());
    }
    Ok(())
}

fn rings(member: &EdgeSet<Sphere>) -> impl Iterator<Item = &[Point]> {
    member
        .ring_offsets
        .windows(2)
        .map(|r| &member.vertices[r[0]..r[1]])
}

fn check_centers(
    member: &EdgeSet<Sphere>,
    cells: &[S2CellId],
    other: &Point,
) -> std::result::Result<(), String> {
    for &cell in cells {
        let center = Sphere::cell_center(cell);
        if dot(&ORIGIN, &center).min(dot(other, &center)) <= -0.99 {
            return Err(format!("nearly antipodal ray at cell {:016x}", cell.0));
        }
        let mut first = S2EdgeCrosser::new(&ORIGIN, &center);
        let mut second = S2EdgeCrosser::new(other, &center);
        let mut a = false;
        let mut b = false;
        for ring in rings(member) {
            first.restart_at(&ring[0]);
            second.restart_at(&ring[0]);
            // Include the return to vertex zero, as in brute_force_contains.
            for vertex in ring[1..].iter().chain(&ring[..1]) {
                a ^= first.edge_or_vertex_crossing(vertex);
                b ^= second.edge_or_vertex_crossing(vertex);
            }
        }
        if a != b {
            return Err(format!("rays disagree at cell {:016x}: {a}, {b}", cell.0));
        }
        if !a {
            return Err(format!("center outside polygon at cell {:016x}", cell.0));
        }
    }
    Ok(())
}

fn check_member(
    member: &EdgeSet<Sphere>,
    cells: &[S2CellId],
    other: &Point,
    threads: usize,
) -> Result<()> {
    // A single member may account for most of a segment's work.
    let work = cells.len().saturating_mul(member.vertices.len());
    if threads == 1 || work < 1_000_000 {
        check_centers(member, cells, other)?;
    } else {
        thread::scope(|scope| -> Result<()> {
            let mut handles = Vec::new();
            for chunk in cells.chunks(cells.len().div_ceil(threads)) {
                handles.push(scope.spawn(move || check_centers(member, chunk, other)));
            }
            for handle in handles {
                handle.join().expect("center check panicked")?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn scan(
    cells: &CellIndexReader<'_>,
    edges: &EdgeReader<'_, Sphere>,
    ids: &[u8],
    lines: &[u64],
    other: &Point,
    threads: usize,
) -> Result<Counts> {
    let mut counts = Counts::default();
    let mut groups = BTreeMap::<u32, (EdgeSet<Sphere>, Vec<S2CellId>)>::new();
    let mut previous = None;
    for pos in 0..cells.cell_count() {
        let cell = cells.cell_at(pos);
        let id = cell.cell_id;
        if !id.is_valid()
            || id != cells.cell_id_at(pos)
            || previous.is_some_and(|last| last >= id.range_min())
            || cell.shapes.is_empty()
        {
            return Err(format!("invalid cell {:016x} at position {pos}", id.0).into());
        }
        previous = Some(id.range_max());
        let start = counts.references * 4;
        counts.cells += 1;
        counts.references += cell.shapes.len() as u64;
        let end = counts.references * 4;
        if cells.doc_id_range(pos, pos + 1) != (start, end) || end > ids.len() as u64 {
            return Err(format!("wrong sidecar range for cell {:016x}", id.0).into());
        }
        let docs = ids[start as usize..end as usize].chunks_exact(4);
        for (i, (shape, bytes)) in cell.shapes.iter().zip(docs).enumerate() {
            let (segment, gid) = shape.geometry_id;
            if segment != 0 || gid >= edges.geometry_count() {
                return Err(format!("invalid member {gid} in cell {:016x}", id.0).into());
            }
            let doc = edges.doc_id_for(gid);
            let listed = u32::from_le_bytes(bytes.try_into().unwrap());
            if doc != listed || doc as usize >= lines.len() {
                return Err(format!(
                    "cell {:016x} member {gid}: document {doc}, sidecar {listed}",
                    id.0
                )
                .into());
            }
            if cell.shapes[..i]
                .iter()
                .any(|s| s.geometry_id == shape.geometry_id)
            {
                return Err(format!("duplicate member {gid} in cell {:016x}", id.0).into());
            }
            counts.edge_occurrences += shape.edge_indices.len() as u64;
            if shape.edge_indices.is_empty() {
                if !shape.contains_center {
                    return Err(format!(
                        "cell {:016x} member {gid} document {doc} line {}: missing interior flag",
                        id.0, lines[doc as usize]
                    )
                    .into());
                }
                let (member, group) = groups
                    .entry(gid)
                    .or_insert_with(|| (edges.locate_entry(gid).to_edge_set(), Vec::new()));
                if group.is_empty() {
                    let location = || {
                        format!(
                            "cell {:016x} member {gid} document {doc} line {}",
                            id.0, lines[doc as usize]
                        )
                    };
                    if member.kind != GeometryKind::Polygon || !member.closed {
                        return Err(format!(
                            "{}: edge-free listing for an open member",
                            location()
                        )
                        .into());
                    }
                    for (i, ring) in rings(member).enumerate() {
                        check_ring(ring, other)
                            .map_err(|err| format!("{} ring {i}: {err}", location()))?;
                    }
                }
                group.push(id);
                counts.edge_free += 1;
            }
        }
    }
    if counts.references * 4 != ids.len() as u64 {
        return Err("sidecar length differs from listing count".into());
    }

    for (gid, (member, group)) in groups {
        let doc = edges.doc_id_for(gid);
        let visits = group.len() as u64 * member.vertices.len() as u64;
        if visits >= 1_000_000_000 {
            eprintln!(
                "member {gid}: {} centers, {visits} vertex visits per origin",
                group.len()
            );
        }
        check_member(&member, &group, other, threads).map_err(|err| {
            format!(
                "member {gid} document {doc} line {}: {err}",
                lines[doc as usize]
            )
        })?;
        counts.polygons += 1;
        counts.rings += (member.ring_offsets.len() - 1) as u64;
        counts.centers_checked += group.len() as u64;
        counts.vertex_visits_per_origin += visits;
    }
    if counts.centers_checked != counts.edge_free {
        return Err("incomplete interior scan".into());
    }
    Ok(counts)
}

pub fn run(dir: &Path, threads: usize, out: &Path) -> Result<()> {
    let (ingest, receipt) = support::read_ingest_record(dir)?;
    let meta = file_sha256(&dir.join("meta.json"))?;
    let index = open_index(dir)?;
    let reader = index.reader()?;
    let searcher = reader.searcher();
    let segments = load_segments(&searcher, &ingest)?;
    if segments.is_empty()
        || segments.iter().any(|s| s.live.len() != s.max_doc as usize)
        || segments.iter().map(|s| u64::from(s.max_doc)).sum::<u64>() != ingest.accepted
    {
        return Err("expected the entire ingest without deletions".into());
    }
    let other = Sphere::project(-20.0, -30.0);
    let mut rows = Vec::new();
    let start = Instant::now();
    fs::create_dir(out)?;
    for segment in segments {
        let field = segment
            .spatial
            .as_ref()
            .ok_or("segment has no spatial data")?;
        let ids = field.doc_ids_bytes();
        let cells = CellIndexReader::open_with_doc_ids(field.cells_bytes(), ids)?;
        let edges = EdgeReader::<Sphere>::open(field.edges_bytes())?;
        let counts = scan(&cells, &edges, ids, &segment.source_lines, &other, threads)
            .map_err(|err| format!("segment {}: {err}", segment.id))?;
        eprintln!(
            "{}: checked {} edge-free listings",
            segment.id, counts.centers_checked
        );
        rows.push(json!({"segment_id":segment.id, "documents":segment.max_doc,
            "members":edges.geometry_count(),"sidecar_bytes":ids.len(),"counts":counts}));
    }
    if meta != file_sha256(&dir.join("meta.json"))?
        || receipt != file_sha256(&dir.join("source-ingest.json"))?
    {
        return Err("index or source receipt changed during the scan".into());
    }
    write_json(
        &out.join("interiors.json"),
        &json!({
            "version":1, "argv":std::env::args().collect::<Vec<_>>(), "executable":executable_record()?,
            "index_path":fs::canonicalize(dir)?, "index_meta_sha256":meta,
            "source_ingest_sha256":receipt, "source_sha256":ingest.source_sha256,
            "origins":[ORIGIN, other], "segments":rows, "elapsed_ns":start.elapsed().as_nanos(),
        }),
    )
}

#[cfg(test)]
mod tests {
    use common::CountingWriter;
    use tantivy_spatial::clipped_shape::ClippedShape;
    use tantivy_spatial::edge_writer::EdgeWriter;
    use tantivy_spatial::shape_index::{ShapeCell, ShapeIndex};

    use super::*;

    fn polygon() -> GeometrySet<Sphere> {
        geometry_set_from_geojson::<Sphere>(
            0,
            &json!({
                "type":"Polygon",
                "coordinates":[
                    [[-86,43],[-84,43],[-84,45],[-86,45],[-86,43]],
                    [[-85.1,43.9],[-85.1,44.1],[-84.9,44.1],[-84.9,43.9],[-85.1,43.9]]
                ]
            }),
        )
        .unwrap()
    }

    fn cell(lon: f64) -> ShapeCell {
        let mut cell = ShapeCell::new(Sphere::cell_id_from_point(&Sphere::project(lon, 44.0)));
        cell.add_shape(ClippedShape::new((0, 0), true));
        cell
    }

    fn audit(set: &GeometrySet<Sphere>, mut cells: Vec<ShapeCell>, docs: &[u32]) -> Result<Counts> {
        let mut bytes = Vec::new();
        let mut target = CountingWriter::wrap(&mut bytes);
        let mut writer = EdgeWriter::<Sphere, _>::new(&mut target);
        writer.insert(set);
        writer.finish();
        let edges = EdgeReader::open(&bytes)?;
        cells.sort_by_key(|cell| cell.cell_id);
        let mut data = Vec::new();
        ShapeIndex { cells }.write_with_doc_ids(
            &mut CountingWriter::wrap(&mut data),
            Some(&mut CountingWriter::wrap(Vec::new())),
            Some(&[0]),
        );
        let sidecar = docs
            .iter()
            .flat_map(|id| id.to_le_bytes())
            .collect::<Vec<_>>();
        let reader = CellIndexReader::open_with_doc_ids(&data, &sidecar)?;
        scan(
            &reader,
            &edges,
            &sidecar,
            &[42],
            &Sphere::project(-20.0, -30.0),
            2,
        )
    }

    #[test]
    fn test_every_center_of_a_polygon_with_a_hole() {
        let set = polygon();
        let counts = audit(&set, vec![cell(-85.5), cell(-84.5)], &[0, 0]).unwrap();
        assert_eq!(counts.centers_checked, 2);
        assert_eq!(counts.rings, 2);
        assert_eq!(counts.vertex_visits_per_origin, 20);
        for outside in [-85.0, -83.0] {
            let error = audit(&set, vec![cell(-85.5), cell(outside)], &[0, 0]).unwrap_err();
            assert!(error.to_string().contains("center outside polygon"));
        }
    }

    #[test]
    fn test_unsupported_interior_listings() {
        let mut unmarked = cell(-85.5);
        unmarked.shapes[0].contains_center = false;
        let error = audit(&polygon(), vec![unmarked], &[0]).unwrap_err();
        assert!(error.to_string().contains("missing interior flag"));
        let mut point = GeometrySet::<Sphere>::new(0);
        point.push_point(Sphere::project(-85.5, 44.0));
        let error = audit(&point, vec![cell(-85.5)], &[0]).unwrap_err();
        assert!(error.to_string().contains("open member"));
    }

    #[test]
    fn test_sidecar_and_directory() {
        let set = polygon();
        for docs in [&[1][..], &[0, 0], &[]] {
            assert!(audit(&set, vec![cell(-85.5)], docs).is_err());
        }
        let mut bearing = cell(-86.0);
        bearing.shapes[0].add_edge(0);
        assert!(audit(&set, vec![bearing], &[1]).is_err());
        let mut repeated = cell(-85.5);
        repeated.add_shape(ClippedShape::new((0, 0), true));
        assert!(audit(&set, vec![repeated], &[0, 0]).is_err());
        assert!(audit(&set, vec![cell(-85.5), cell(-85.5)], &[0, 0]).is_err());
    }

    #[test]
    fn test_refuse_uncertain_origins_and_reversed_rings() {
        let other = Sphere::project(-20.0, -30.0);
        let set = polygon();
        let mut ring = rings(&set.members[0]).next().unwrap().to_vec();
        assert!(check_ring(&ring, &other).is_ok());
        assert!(check_ring(&ring, &ring[1]).is_err());
        ring.reverse();
        assert!(check_ring(&ring, &other).is_err());
        let polar = [
            ORIGIN,
            Sphere::project(0.0, 89.0),
            Sphere::project(90.0, 89.0),
            ORIGIN,
        ];
        assert!(check_ring(&polar, &other).is_err());
    }

    #[test]
    fn test_check_all_parallel_chunks() {
        let set = polygon();
        let mut cells = vec![cell(-85.5).cell_id; 100_001];
        let other = Sphere::project(-20.0, -30.0);
        check_member(&set.members[0], &cells, &other, 3).unwrap();
        *cells.last_mut().unwrap() = cell(-85.0).cell_id;
        assert!(check_member(&set.members[0], &cells, &other, 3).is_err());
    }
}
