use tantivy_spatial::crossings::S2EdgeCrosser;
use tantivy_spatial::geometry_set::{EdgeSet, GeometrySet};
use tantivy_spatial::s1chord_angle::S1ChordAngle;
use tantivy_spatial::s2edge_distances::update_edge_pair_min_distance;
use tantivy_spatial::sphere::Sphere;
use tantivy_spatial::surface::Surface;

use super::support::Result;

pub const CAP_RADIUS_DEGREES: f64 = 30.0;

fn dot(a: &[f64; 3], b: &[f64; 3]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[derive(Default, serde::Serialize)]
pub struct NormStats {
    vertex_count: u64,
    max_rounded_squared_norm_error: f64,
    max_error_vertex: Option<[f64; 3]>,
    min_nonzero_abs_coordinate: Option<f64>,
}

impl NormStats {
    pub fn observe(&mut self, set: &GeometrySet<Sphere>) {
        for point in set.members.iter().flat_map(|member| &member.vertices) {
            self.vertex_count += 1;
            let error = (dot(point, point) - 1.0).abs();
            if error > self.max_rounded_squared_norm_error {
                self.max_rounded_squared_norm_error = error;
                self.max_error_vertex = Some(*point);
            }
            for coordinate in point {
                let coordinate = coordinate.abs();
                if coordinate != 0.0 {
                    self.min_nonzero_abs_coordinate = Some(
                        self.min_nonzero_abs_coordinate
                            .map_or(coordinate, |minimum| minimum.min(coordinate)),
                    );
                }
            }
        }
    }
}

fn edges(member: &EdgeSet<Sphere>) -> impl Iterator<Item = ([f64; 3], [f64; 3])> + '_ {
    member.ring_offsets.windows(2).flat_map(move |ring| {
        let start = ring[0];
        let end = ring[1];
        let edge_end = if end == start + 1 {
            end
        } else {
            end.saturating_sub(1)
        };
        (start..edge_end).map(move |i| (member.vertices[i], member.vertices[(i + 1).min(end - 1)]))
    })
}

/// Complete-value calculation for a corpus within a checked 30-degree cap.
/// Both reference points are outside that cap. No stored containment bit or
/// cell index supplies the initial state.
pub struct DirectQuery {
    set: GeometrySet<Sphere>,
    center: [f64; 3],
    cap_cosine: f64,
    origins: [[f64; 3]; 2],
}

pub struct DirectDistance {
    pub distance: S1ChordAngle,
    pub route: &'static str,
}

impl DirectQuery {
    pub fn new(set: GeometrySet<Sphere>) -> Result<Self> {
        let center = set
            .members
            .iter()
            .flat_map(|m| &m.vertices)
            .next()
            .copied()
            .ok_or("direct reference requires a nonempty query")?;
        let query = Self {
            set,
            center,
            cap_cosine: CAP_RADIUS_DEGREES.to_radians().cos(),
            origins: [Sphere::hilbert_start(), [1.0, 0.0, 0.0]],
        };
        // Origins 60 to 120 degrees from the center keep reference arcs between 30 and 150.
        if query
            .origins
            .iter()
            .any(|p| dot(p, &center).abs() >= 0.5 - 1e-12)
        {
            return Err("direct reference origins are not outside the query cap".into());
        }
        query.check_value(&query.set)?;
        Ok(query)
    }

    pub fn center(&self) -> [f64; 3] {
        self.center
    }

    pub fn origins(&self) -> [[f64; 3]; 2] {
        self.origins
    }

    /// Complete-member parity at a cell centre, without indexed containment state.
    pub fn member_contains(&self, member: usize, point: &[f64; 3]) -> Result<bool> {
        Ok(self.member_contains_counted(member, point)?.0)
    }

    pub fn member_contains_counted(&self, member: usize, point: &[f64; 3]) -> Result<(bool, u64)> {
        if point.iter().any(|v| !v.is_finite()) || (dot(point, point) - 1.0).abs() > 1e-12 {
            return Err("invalid listing centre".into());
        }
        // The complete geometry is inside the checked convex cap. Centres safely outside
        // cannot be inside it; the remaining reference arcs stay far from antipodal.
        if dot(point, &self.center) < self.cap_cosine - 1e-12 {
            return Ok((false, 0));
        }
        self.inside_counted(point, &self.set.members[member])
    }

    fn check_value(&self, set: &GeometrySet<Sphere>) -> Result<()> {
        for member in &set.members {
            if member.ring_offsets.first() != Some(&0)
                || member.ring_offsets.last() != Some(&member.vertices.len())
                || member.ring_offsets.windows(2).any(|r| r[0] > r[1])
            {
                return Err("invalid complete-value ring offsets".into());
            }
            if member.closed {
                for range in member.ring_offsets.windows(2) {
                    let ring = &member.vertices[range[0]..range[1]];
                    if !ring.is_empty() && (ring.len() < 4 || ring.first() != ring.last()) {
                        return Err("complete-value polygon ring is not closed".into());
                    }
                }
            }
        }
        for point in set.members.iter().flat_map(|m| &m.vertices) {
            if point.iter().any(|v| !v.is_finite())
                || (dot(point, point) - 1.0).abs() > 1e-12
                || dot(point, &self.center) <= self.cap_cosine + 1e-12
            {
                return Err("value is outside the direct reference's checked cap".into());
            }
        }
        Ok(())
    }

    fn inside(&self, point: &[f64; 3], member: &EdgeSet<Sphere>) -> Result<bool> {
        Ok(self.inside_counted(point, member)?.0)
    }

    fn inside_counted(&self, point: &[f64; 3], member: &EdgeSet<Sphere>) -> Result<(bool, u64)> {
        if !member.closed {
            return Ok((false, 0));
        }
        let mut states = [false; 2];
        let mut crossing_tests = 0;
        let mut first = S2EdgeCrosser::new(&self.origins[0], point);
        let mut second = S2EdgeCrosser::new(&self.origins[1], point);
        for (a, b) in edges(member) {
            states[0] ^= first.edge_or_vertex_crossing_two(&a, &b);
            states[1] ^= second.edge_or_vertex_crossing_two(&a, &b);
            crossing_tests += 2;
        }
        if states[0] != states[1] {
            return Err("complete-ring containment differs between outside points".into());
        }
        Ok((states[0], crossing_tests))
    }

    #[cfg(test)]
    pub fn distance(&self, candidate: &GeometrySet<Sphere>) -> Result<S1ChordAngle> {
        Ok(self.distance_with_route(candidate)?.distance)
    }

    /// Preserve evaluation order. The route names the return path, not a topological class.
    pub fn distance_with_route(&self, candidate: &GeometrySet<Sphere>) -> Result<DirectDistance> {
        self.check_value(candidate)?;
        let mut distance = S1ChordAngle::infinity();
        for a in &self.set.members {
            for b in &candidate.members {
                for p in &a.vertices {
                    if self.inside(p, b)? {
                        return Ok(DirectDistance {
                            distance: S1ChordAngle::zero(),
                            route: "query_vertex_in_candidate",
                        });
                    }
                }
                for p in &b.vertices {
                    if self.inside(p, a)? {
                        return Ok(DirectDistance {
                            distance: S1ChordAngle::zero(),
                            route: "candidate_vertex_in_query",
                        });
                    }
                }
                for (a0, a1) in edges(a) {
                    for (b0, b1) in edges(b) {
                        update_edge_pair_min_distance(&a0, &a1, &b0, &b1, &mut distance);
                    }
                }
            }
        }
        Ok(DirectDistance {
            distance,
            route: "edge_minimum",
        })
    }
}

#[cfg(test)]
mod tests {
    use riffle::geometry_set_from_geojson;
    use serde_json::{json, Value};

    use super::*;

    fn set(value: Value) -> GeometrySet<Sphere> {
        geometry_set_from_geojson::<Sphere>(0, &value).unwrap()
    }

    fn point(lon: f64, lat: f64) -> GeometrySet<Sphere> {
        set(json!({"type":"Point", "coordinates":[lon,lat]}))
    }

    #[test]
    fn test_direct_points_and_crossings() {
        let query = DirectQuery::new(point(-86.0, 45.0)).unwrap();
        assert_eq!(
            query.distance(&point(-86.0, 45.0)).unwrap(),
            S1ChordAngle::zero()
        );
        let radians = query.distance(&point(-86.0, 46.0)).unwrap().to_radians();
        assert!((radians - 1.0f64.to_radians()).abs() < 1e-15);
        let a = set(json!({"type":"LineString", "coordinates":[[-86.1,45.0],[-85.9,45.0]]}));
        let b = set(json!({"type":"LineString", "coordinates":[[-86.0,44.9],[-86.0,45.1]]}));
        assert_eq!(
            DirectQuery::new(a).unwrap().distance(&b).unwrap(),
            S1ChordAngle::zero()
        );
    }

    #[test]
    fn test_member_parity_counter_counts_crossings_and_cap_shortcut() {
        let polygon = set(json!({"type":"Polygon", "coordinates":[[
            [-86.2,44.8],[-85.8,44.8],[-85.8,45.2],[-86.2,45.2],[-86.2,44.8]
        ]]}));
        let query = DirectQuery::new(polygon).unwrap();
        assert_eq!(
            query
                .member_contains_counted(0, &point(-86.0, 45.0).members[0].vertices[0])
                .unwrap(),
            (true, 8)
        );
        assert_eq!(
            query.member_contains_counted(0, &[1.0, 0.0, 0.0]).unwrap(),
            (false, 0)
        );
        let query = DirectQuery::new(point(-86.0, 45.0)).unwrap();
        assert_eq!(
            query.member_contains_counted(0, &query.center()).unwrap(),
            (false, 0)
        );
    }

    #[test]
    fn test_direct_routes_preserve_evaluation_order() {
        let line = set(json!({"type":"LineString", "coordinates":[[-86.1,45.0],[-85.9,45.0]]}));
        let crossing = set(json!({"type":"LineString", "coordinates":[[-86.0,44.9],[-86.0,45.1]]}));
        let query = DirectQuery::new(line).unwrap();
        let result = query.distance_with_route(&crossing).unwrap();
        assert_eq!(result.distance, S1ChordAngle::zero());
        assert_eq!(result.route, "edge_minimum");

        let candidate = set(json!({"type":"GeometryCollection", "geometries":[
            {"type":"LineString", "coordinates":[[-86.0,44.9],[-86.0,45.1]]},
            {"type":"Polygon", "coordinates":[[[-86.15,44.95],[-86.05,44.95],[-86.05,45.05],[-86.15,45.05],[-86.15,44.95]]]}
        ]}));
        assert!(!candidate.members[0].closed && candidate.members[1].closed);
        let result = query.distance_with_route(&candidate).unwrap();
        // A later containment match is returned even after an earlier edge-pair zero.
        assert_eq!(result.distance, S1ChordAngle::zero());
        assert_eq!(result.route, "query_vertex_in_candidate");

        let polygon = set(json!({"type":"Polygon", "coordinates":[[
            [-86.2,44.8],[-85.8,44.8],[-85.8,45.2],[-86.2,45.2],[-86.2,44.8]
        ]]}));
        let query = DirectQuery::new(polygon).unwrap();
        let result = query.distance_with_route(&point(-86.0, 45.0)).unwrap();
        assert_eq!(result.distance, S1ChordAngle::zero());
        assert_eq!(result.route, "candidate_vertex_in_query");
    }

    #[test]
    fn test_direct_holes_members_and_initial_state() {
        let polygon = set(json!({"type":"Polygon", "coordinates":[
            [[-86.2,44.8],[-85.8,44.8],[-85.8,45.2],[-86.2,45.2],[-86.2,44.8]],
            [[-86.1,44.9],[-85.9,44.9],[-85.9,45.1],[-86.1,45.1],[-86.1,44.9]]
        ]}));
        let query = DirectQuery::new(polygon.clone()).unwrap();
        assert!(query.distance(&point(-86.0, 45.0)).unwrap() > S1ChordAngle::zero());
        assert_eq!(
            query.distance(&point(-86.15, 45.0)).unwrap(),
            S1ChordAngle::zero()
        );
        let mut changed = polygon;
        changed.members[0].contains_hilbert_start = true;
        let query = DirectQuery::new(point(-86.0, 45.0)).unwrap();
        assert!(query.distance(&changed).unwrap() > S1ChordAngle::zero());
        let members = set(json!({"type":"GeometryCollection", "geometries":[
            {"type":"Point","coordinates":[-87.0,44.0]},
            {"type":"Point","coordinates":[-86.0,45.0]}
        ]}));
        assert_eq!(query.distance(&members).unwrap(), S1ChordAngle::zero());
        assert_eq!(
            query.distance(&GeometrySet::new(0)).unwrap(),
            S1ChordAngle::infinity()
        );
    }

    #[test]
    fn test_direct_rejects_unproved_outside_state() {
        assert!(DirectQuery::new(point(0.0, 0.0)).is_err());
        let query = DirectQuery::new(point(-86.0, 45.0)).unwrap();
        assert!(query.distance(&point(100.0, -45.0)).is_err());
    }

    #[test]
    fn test_direct_checks_ring_structure() {
        let query = DirectQuery::new(point(-86.0, 45.0)).unwrap();
        let mut polygon = set(json!({"type":"Polygon", "coordinates":[[
            [-86.1,44.9],[-85.9,44.9],[-85.9,45.1],[-86.1,45.1],[-86.1,44.9]
        ]]}));
        polygon.members[0].vertices.pop();
        polygon.members[0].ring_offsets[1] = 4;
        assert!(query.distance(&polygon).is_err());

        let mut p = Sphere::project(-90.0, 45.0);
        p[0] = 0.0;
        polygon.members[0].vertices = vec![p; 4];
        polygon.members[0].vertices[3][0] = -0.0;
        assert!(query.check_value(&polygon).is_ok());
        polygon.members[0].vertices.pop();
        polygon.members[0].ring_offsets[1] = 3;
        assert!(query.check_value(&polygon).is_err());

        let mut point = point(-86.0, 45.0);
        point.members[0].ring_offsets = vec![0, 2, 1];
        assert!(query.distance(&point).is_err());
    }

    #[test]
    fn test_norm_stats_report_rounded_measurements() {
        let mut set = point(-86.0, 45.0);
        set.members[0].vertices = vec![[1.0, 0.0, 0.0], [0.0, 0.0, 2.0]];
        let mut stats = NormStats::default();
        stats.observe(&set);
        assert_eq!(stats.vertex_count, 2);
        assert_eq!(stats.max_rounded_squared_norm_error, 3.0);
        assert_eq!(stats.max_error_vertex, Some([0.0, 0.0, 2.0]));
        assert_eq!(stats.min_nonzero_abs_coordinate, Some(1.0));
    }
}
