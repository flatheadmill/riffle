//! The I-90 checks use source geometry and properties, not the index.
//! Label selection reuses production `labels()`; edit distance is independent.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::super::labels;
use super::{Feature, Ids, Result};

type Point = [f64; 2];

#[derive(Deserialize)]
#[serde(tag = "type", content = "coordinates")]
enum Shape {
    Point(Point),
    LineString(Vec<Point>),
    MultiPolygon(Vec<Vec<Vec<Point>>>),
}

impl Shape {
    fn paths(&self) -> Vec<&[Point]> {
        match self {
            Self::Point(p) => vec![std::slice::from_ref(p)],
            Self::LineString(line) => vec![line],
            Self::MultiPolygon(polys) => polys.iter().flatten().map(Vec::as_slice).collect(),
        }
    }
}

// An independent, deliberately narrow spelling test: one ASCII token,
// optimal string alignment with at most two edits including transpositions.
fn elementray(token: &str) -> bool {
    let target = b"elementray";
    if !token.is_ascii() || token.len().abs_diff(target.len()) > 2 {
        return false;
    }
    let word = token.to_ascii_lowercase();
    let word = word.as_bytes();
    let mut d = [[0u8; 13]; 11];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i as u8;
    }
    for (j, c) in d[0].iter_mut().enumerate() {
        *c = j as u8;
    }
    for i in 1..=target.len() {
        for j in 1..=word.len() {
            d[i][j] = (d[i - 1][j - 1] + u8::from(target[i - 1] != word[j - 1]))
                .min(1 + d[i - 1][j].min(d[i][j - 1]));
            if i > 1 && j > 1 && target[i - 2] == word[j - 1] && target[i - 1] == word[j - 2] {
                d[i][j] = d[i][j].min(1 + d[i - 2][j - 2]);
            }
        }
    }
    d[target.len()][word.len()] <= 2
}

// Local equirectangular metres at the feature latitude. For this snapshot
// the witness gaps are tens of metres, not sub-metre boundary decisions.
fn point_segment(p: Point, a: Point, b: Point) -> f64 {
    let (x, y) = (b[0] - a[0], b[1] - a[1]);
    let (u, v) = (p[0] - a[0], p[1] - a[1]);
    let t = if x == 0. && y == 0. {
        0.
    } else {
        ((u * x + v * y) / (x * x + y * y)).clamp(0., 1.)
    };
    (u - t * x).hypot(v - t * y)
}

fn side(a: Point, b: Point, p: Point) -> f64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

// Only distances near the two thresholds matter. The coarse rejection
// below is padded by >2 km at South Dakota latitudes. No hit is inferred
// from a bounding box. Use all rings and both vertex-to-edge directions.
fn nearest(shape: &Shape, roads: &[[Point; 2]]) -> Option<u64> {
    let mut best = f64::INFINITY;
    for path in shape.paths() {
        let origin = path[0];
        let scale = 6_371_000.0_f64.to_radians();
        let longitude = scale * origin[1].to_radians().cos();
        let xy = |p: Point| [(p[0] - origin[0]) * longitude, (p[1] - origin[1]) * scale];
        let points = path.iter().copied().map(xy).collect::<Vec<_>>();
        let radius = points
            .iter()
            .map(|[x, y]| x.abs().max(y.abs()))
            .fold(0., f64::max)
            + 2500.;
        for &[a, b] in roads {
            let (a, b) = (xy(a), xy(b));
            if (0..2).any(|i| a[i].min(b[i]) > radius || a[i].max(b[i]) < -radius) {
                continue;
            }
            best = best.min(point_segment(points[0], a, b));
            for pair in points.windows(2) {
                let (c, d) = (pair[0], pair[1]);
                if side(a, b, c) * side(a, b, d) < 0. && side(c, d, a) * side(c, d, b) < 0. {
                    return Some(0);
                }
                best = best
                    .min(point_segment(d, a, b))
                    .min(point_segment(a, c, d))
                    .min(point_segment(b, c, d));
            }
        }
    }
    (best < 2500.).then(|| (best * 1000.).round() as u64)
}

#[derive(Default, Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Band {
    pub inside: BTreeMap<String, u64>,
    nearest_outside_mm: Option<u64>,
}

impl Band {
    fn add(&mut self, id: &str, mm: u64, limit: u64) {
        if mm <= limit * 1000 {
            self.inside.insert(id.into(), mm);
        } else {
            self.nearest_outside_mm = Some(self.nearest_outside_mm.unwrap_or(u64::MAX).min(mm));
        }
    }
    pub fn ids(&self) -> Ids {
        self.inside.keys().cloned().collect()
    }
}

#[derive(Default, Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Suite {
    pub ways: Ids,
    pub fuzzy: Ids,
    pub same: Band,
    pub separate: Band,
    pub amenity: Band,
    pub building: Band,
    pub excluded: Band,
    pub all: Band,
}

impl Suite {
    pub fn verify(&self) -> Result<()> {
        if self.ways.len() != 676
            || self.fuzzy.len() != 155
            || self.same.inside.len() != 10
            || self.separate.inside.len() != 12
            || !self.same.ids().is_subset(&self.separate.ids())
            || self.amenity.inside.len() != 6
            || self.building.inside.len() != 5
            || self.excluded.inside.len() != 7
            || self.all.inside.len() != 13
            || !self.building.ids().is_subset(&self.excluded.ids())
            || &self.amenity.ids() | &self.excluded.ids() != self.all.ids()
        {
            return Err("I-90 source witness mismatch".into());
        }
        for (band, cutoff) in [(&self.separate, 450000), (&self.all, 640000)] {
            if band.inside.values().max().unwrap() + 10000 >= cutoff
                || band.nearest_outside_mm.is_none_or(|d| d <= cutoff + 10000)
            {
                return Err("source distance too close to threshold".into());
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Scan {
    roads: Vec<[Point; 2]>,
    ways: Ids,
    candidates: Vec<(String, Shape, bool, bool)>,
}

impl Scan {
    pub fn add(&mut self, f: &Feature<'_>, id: &str, separate: bool) -> Result<()> {
        let tags = &f.properties;
        if tags.get("highway").is_some_and(|v| v == "motorway")
            && tags
                .get("ref")
                .is_some_and(|v| v.split(';').any(|p| p.trim() == "I 90"))
        {
            if let Shape::LineString(line) = serde_json::from_str(f.geometry.get())? {
                self.ways.insert(id.into());
                self.roads.extend(line.windows(2).map(|p| [p[0], p[1]]));
            }
        }
        let fuzzy = labels(tags).any(|l| {
            l.value
                .split(|c: char| !c.is_alphanumeric())
                .any(elementray)
        });
        if separate || fuzzy {
            self.candidates.push((
                id.into(),
                serde_json::from_str(f.geometry.get())?,
                fuzzy,
                tags.get("building").is_some_and(|v| v == "school"),
            ));
        }
        Ok(())
    }

    pub fn finish(self, same: &Ids, separate: &Ids) -> Suite {
        let mut result = Suite {
            ways: self.ways,
            ..Default::default()
        };
        for (id, shape, fuzzy, building) in self.candidates {
            if fuzzy {
                result.fuzzy.insert(id.clone());
            }
            let Some(mm) = nearest(&shape, &self.roads) else {
                continue;
            };
            if separate.contains(&id) {
                result.separate.add(&id, mm, 450);
            }
            if same.contains(&id) {
                result.same.add(&id, mm, 450);
            }
            if fuzzy {
                result.all.add(&id, mm, 640);
                if same.contains(&id) {
                    result.amenity.add(&id, mm, 640);
                } else {
                    result.excluded.add(&id, mm, 640);
                }
                if building {
                    result.building.add(&id, mm, 640);
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_measures_points_and_both_sides_of_rings() {
        let road = [[[0., 0.], [0.01, 0.]]];
        let point = Shape::Point([0.005, 0.004]);
        assert_eq!(nearest(&point, &road), Some(444780));
        let crossing = Shape::LineString(vec![[0.005, 0.01], [0.005, -0.01]]);
        assert_eq!(nearest(&crossing, &road), Some(0));
        let ring = Shape::MultiPolygon(vec![vec![vec![
            [-0.01, 0.005],
            [0.02, 0.005],
            [0.02, 0.02],
            [-0.01, 0.02],
            [-0.01, 0.005],
        ]]]);
        assert_eq!(nearest(&ring, &road), Some(555975));
        assert!(elementray("Elementary"));
        assert!(elementray("Elementray"));
        assert!(!elementray("Secondary"));
    }
}
