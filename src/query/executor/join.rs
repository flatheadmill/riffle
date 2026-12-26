//! Spatial semi-join: return outer documents, irrespective of which side drives.
use super::*;
use crate::query::spatial::{JoinHits, SpatialIndex};
use tantivy_spatial::cell_index_reader::CellIndexReader;

struct Segment {
    spatial: Option<SpatialFieldReader>,
    outer: BitSet,
    inner: BitSet,
}

// Only consider a small driving side, and only when even probing *every*
// active outer segment beats one first-hit probe per eligible outer document
// by a clear margin. The cap bounds speculative head enumeration. This is a
// work estimate, not a claim that geometries have equal extent or complexity.
const MAX_ANCHOR_VALUES: usize = 256;
// A prepared anchor can be much more expensive than a handful of point
// witnesses. A positive-radius search also pays for its boundary in each
// probed segment, even when a forward search would stop in the interior.
const MIN_OUTER_PER_ANCHOR: usize = 128;
fn outer_per_anchor(outer_segments: usize, relation: &SpatialRelation) -> usize {
    let fanout = if matches!(relation, SpatialRelation::Near(r) if *r > 0.0) {
        8
    } else {
        4
    };
    MIN_OUTER_PER_ANCHOR.max(outer_segments.saturating_mul(fanout))
}

fn reverse_heads(
    index: &dyn SpatialIndex,
    relation: &SpatialRelation,
    segments: &[Segment],
) -> tantivy::Result<Option<Vec<(usize, u32)>>> {
    if !index.can_reverse_join(relation) {
        return Ok(None);
    }
    let outer_count: usize = segments
        .iter()
        .filter(|s| s.spatial.is_some())
        .map(|s| s.outer.len())
        .sum();
    let per_anchor = outer_per_anchor(
        segments
            .iter()
            .filter(|s| s.spatial.is_some() && s.outer.len() != 0)
            .count(),
        relation,
    );
    let budget = (outer_count / per_anchor).min(MAX_ANCHOR_VALUES);
    let inner_docs: usize = segments
        .iter()
        .filter(|s| s.spatial.is_some())
        .map(|s| s.inner.len())
        .sum();
    if budget == 0 || inner_docs > budget {
        return Ok(None);
    }

    let mut anchors = Vec::new();
    let mut heads = Vec::new();
    for (ord, s) in segments
        .iter()
        .enumerate()
        .filter(|(_, s)| s.inner.len() != 0)
    {
        let Some(spatial) = &s.spatial else { continue };
        let mut docs = BitSetDocSet::from(s.inner.clone());
        while docs.doc() != TERMINATED {
            heads.clear();
            let room = budget - anchors.len();
            index.value_heads(spatial.edges_bytes(), docs.doc(), &mut heads, room + 1)?;
            if heads.len() > room {
                return Ok(None);
            }
            anchors.extend(heads.iter().map(|&head| (ord, head)));
            docs.advance();
        }
    }
    // Stage membership does not imply a stored value. Establish the lower
    // bound using document directories only; stop as soon as it is proved.
    let mut needed = anchors.len() * per_anchor;
    for s in segments {
        if needed == 0 {
            break;
        }
        if s.outer.len() == 0 {
            continue;
        }
        if let Some(spatial) = &s.spatial {
            needed -= index.count_valued_docs(spatial.edges_bytes(), &s.outer, needed)?;
        }
    }
    Ok((needed == 0).then_some(anchors))
}

pub(super) fn execute(
    index: &dyn SpatialIndex,
    field: Field,
    relation: &SpatialRelation,
    readers: &[SegmentReader],
    mut outer: StageOutput,
    mut inner: StageOutput,
) -> tantivy::Result<StageOutput> {
    let mut segments = Vec::with_capacity(readers.len());
    let mut result = Vec::with_capacity(readers.len());
    for r in readers {
        let id = r.segment_id();
        let outer = outer.take_bitset(&id, r.max_doc());
        let inner = inner.take_bitset(&id, r.max_doc());
        // Reject obsolete cells even for an empty stage, as in the forward plan.
        let spatial = match SpatialFieldReader::open(r, field)? {
            Some(s) if CellIndexReader::open(s.cells_bytes())?.cell_count() != 0 => Some(s),
            _ => None,
        };
        segments.push(Segment {
            spatial,
            outer,
            inner,
        });
        result.push(BitSet::with_max_value(r.max_doc()));
    }
    if segments
        .iter()
        .any(|s| s.inner.len() != 0 && s.spatial.is_some())
        && segments
            .iter()
            .any(|s| s.outer.len() != 0 && s.spatial.is_some())
    {
        if let Some(anchors) = reverse_heads(index, relation, &segments)? {
            match_outer(index, relation, anchors, &mut segments, &mut result)?;
        } else {
            find_witnesses(index, relation, &segments, &mut result)?;
        }
    }
    Ok(StageOutput {
        results: readers
            .iter()
            .zip(result)
            .map(|(r, b)| (r.segment_id(), SegmentResult::Match(b)))
            .collect(),
    })
}

/// Probe every eligible outer document once per driving value.
fn match_outer(
    index: &dyn SpatialIndex,
    relation: &SpatialRelation,
    anchors: Vec<(usize, u32)>,
    segments: &mut [Segment],
    result: &mut [BitSet],
) -> tantivy::Result<()> {
    // Every head is segment-local. Accumulate into the *probed* outer
    // segment, subtracting hits so another value cannot return them twice.
    for (ord, head) in anchors {
        let query = index.prepare_join_query(
            segments[ord].spatial.as_ref().unwrap().edges_bytes(),
            head,
            relation,
            JoinHits::All,
        )?;
        for (s, out) in segments.iter_mut().zip(result.iter_mut()) {
            if s.outer.len() == 0 {
                continue;
            }
            let Some(spatial) = &s.spatial else { continue };
            let hits = query.search(spatial, s.outer.max_value(), Some(&s.outer))?;
            let mut docs = BitSetDocSet::from(hits);
            while docs.doc() != TERMINATED {
                let doc = docs.doc();
                debug_assert!(s.outer.contains(doc));
                out.insert(doc);
                s.outer.remove(doc);
                docs.advance();
            }
        }
        if segments
            .iter()
            .all(|s| s.outer.len() == 0 || s.spatial.is_none())
        {
            break;
        }
    }
    Ok(())
}

/// In the usual direction one inner witness is sufficient for each outer document.
fn find_witnesses(
    index: &dyn SpatialIndex,
    relation: &SpatialRelation,
    segments: &[Segment],
    result: &mut [BitSet],
) -> tantivy::Result<()> {
    #[cfg(feature = "distance-sport")]
    if let Some(opts) = crate::query::sport::options() {
        return measured_witnesses(index, relation, segments, result, opts);
    }
    let probes: Vec<_> = segments
        .iter()
        .filter(|s| s.inner.len() != 0)
        .filter_map(|s| s.spatial.as_ref().map(|r| (r, &s.inner)))
        .collect();
    let mut heads = Vec::new();
    for (s, out) in segments.iter().zip(result.iter_mut()) {
        if s.outer.len() == 0 {
            continue;
        }
        let Some(spatial) = &s.spatial else { continue };
        let mut docs = BitSetDocSet::from(s.outer.clone());
        while docs.doc() != TERMINATED {
            let doc = docs.doc();
            heads.clear();
            index.value_heads(spatial.edges_bytes(), doc, &mut heads, usize::MAX)?;
            'heads: for &head in &heads {
                let query = index.prepare_join_query(
                    spatial.edges_bytes(),
                    head,
                    relation,
                    JoinHits::First,
                )?;
                for &(probe, mask) in &probes {
                    if query.search(probe, mask.max_value(), Some(mask))?.len() != 0 {
                        out.insert(doc);
                        break 'heads;
                    }
                }
            }
            docs.advance();
        }
    }
    Ok(())
}

// Separate opt-in loop keeps all clocks, aggregation and instrumentation out of normal builds.
#[cfg(feature = "distance-sport")]
fn measured_witnesses(
    index: &dyn SpatialIndex,
    relation: &SpatialRelation,
    segments: &[Segment],
    result: &mut [BitSet],
    opts: crate::query::sport::Options,
) -> tantivy::Result<()> {
    use crate::query::sport::{save, Report, Work};
    use std::time::Instant;
    use tantivy_spatial::distance::DistanceStats;
    let mut probes: Vec<_> = segments
        .iter()
        .enumerate()
        .filter(|(_, s)| s.inner.len() != 0)
        .filter_map(|(ord, s)| s.spatial.as_ref().map(|r| (ord, r, &s.inner)))
        .collect();
    if opts.reverse_segments {
        probes.reverse();
    }
    let mut report = Report::new(if opts.diagnostic { segments.len() } else { 0 });
    let mut heads = Vec::new();
    let mut samples = Vec::new();
    for (s, out) in segments.iter().zip(result.iter_mut()) {
        if s.outer.len() == 0 {
            continue;
        }
        let Some(spatial) = &s.spatial else { continue };
        let mut docs = BitSetDocSet::from(s.outer.clone());
        while docs.doc() != TERMINATED {
            let doc = docs.doc();
            heads.clear();
            samples.clear();
            index.value_heads(spatial.edges_bytes(), doc, &mut heads, usize::MAX)?;
            let mut hit = false;
            'values: for &head in &heads {
                let t = opts.diagnostic.then(Instant::now);
                let q = index.prepare_join_query(
                    spatial.edges_bytes(),
                    head,
                    relation,
                    JoinHits::First,
                )?;
                report.prepared_values += 1;
                if let Some(t) = t {
                    report.preparation_ns += t.elapsed().as_nanos() as u64;
                }
                for &(ord, p, m) in &probes {
                    hit = if opts.diagnostic {
                        let mut st = DistanceStats::default();
                        let t = Instant::now();
                        let h = q.search_profiled(p, m.max_value(), Some(m), &mut st)?.len() != 0;
                        samples.push((ord, h, Work::sample(&st, t.elapsed().as_nanos() as u64)));
                        h
                    } else {
                        q.search(p, m.max_value(), Some(m))?.len() != 0
                    };
                    if hit {
                        out.insert(doc);
                        break 'values;
                    }
                }
            }
            report.end_doc(hit, &samples);
            docs.advance();
        }
    }
    save(report);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_outer_values_account_for_setup_and_fanout() {
        assert_eq!(outer_per_anchor(1, &SpatialRelation::Intersects), 128);
        assert_eq!(outer_per_anchor(132, &SpatialRelation::Near(0.)), 528);
        assert_eq!(outer_per_anchor(132, &SpatialRelation::Near(0.01)), 1056);
    }
}
