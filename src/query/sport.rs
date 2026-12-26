//! Opt-in, request-scoped, synchronous forward distance join experiments.
//! The ordinary build has no dependency on this module.
use serde::Serialize;
use std::cell::{Cell, RefCell};
use tantivy_spatial::distance::{DistancePhaseStats, DistanceStats};

#[derive(Clone, Copy)]
pub struct Options {
    pub walk_first: bool,
    pub reverse_segments: bool,
    pub diagnostic: bool,
}

thread_local! {
    static OPTIONS: Cell<Option<Options>> = const { Cell::new(None) };
    static REPORT: RefCell<Option<Report>> = const { RefCell::new(None) };
}
pub(crate) fn options() -> Option<Options> {
    OPTIONS.get()
}
pub(crate) fn save(r: Report) {
    REPORT.with_borrow_mut(|x| {
        assert!(x.is_none(), "one forward join required");
        *x = Some(r);
    });
}

/// The query weight must be constructed on this thread. Never inherit a plan across requests.
pub fn measure<F, R>(opts: Options, work: F) -> (R, Option<Report>)
where
    F: FnOnce() -> R,
{
    assert!(options().is_none(), "nested experiment");
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            OPTIONS.set(None);
            REPORT.take();
        }
    }
    OPTIONS.set(Some(opts));
    let _reset = Reset;
    let result = work();
    (result, REPORT.take())
}

macro_rules! counters { ($name:ident: $($f:ident),+ $(,)?) => {
    #[derive(Default,Clone,Serialize)]
    struct $name { $($f:u64,)+ }
    impl $name {
        fn observe(&mut self,s:&DistancePhaseStats){$(self.$f+=s.$f;)+}
        fn merge(&mut self,s:&$name){$(self.$f+=s.$f;)+}
    }
};}
counters!(
    Occupied:
    queue_pops,
    range_lookups,
    empty_lookups,
    stored_cells_opened,
    geometry_locates,
    stored_edge_fetches,
    edge_pairs,
    query_contains_tests,
    boundary_rejected_ranges,
    rejected_positions,
    range_splits,
    leaf_prechecks,
    leaf_decodes,
    precheck_sidecar_refs,
    bulk_sidecar_refs,
    bulk_list_refs,
    bulk_replaced_refs,
    accepted_ranges,
    accepted_positions,
    edge_bound_skips,
    sidecar_settled_leaves,
    query_nodes,
    query_nodes_rejected
);

#[derive(Default, Clone, Serialize)]
struct Containment {
    point_lookups: u64,
    empty_lookups: u64,
    stored_cells_opened: u64,
    clipped_shape_refs: u64,
    seen_skips: u64,
    document_lookups: u64,
    filtered_skips: u64,
    settled_document_skips: u64,
    geometry_locates: u64,
    complete_member_contains_tests: u64,
    documents_added: u64,
}

impl Containment {
    fn observe(&mut self, stats: &tantivy_spatial::intersects::ContainmentStats) {
        self.point_lookups += stats.point_lookups;
        self.empty_lookups += stats.empty_lookups;
        self.stored_cells_opened += stats.stored_cells_opened;
        self.clipped_shape_refs += stats.candidates.clipped_shape_refs;
        self.seen_skips += stats.candidates.seen_skips;
        self.document_lookups += stats.candidates.document_lookups;
        self.filtered_skips += stats.candidates.filtered_skips;
        self.settled_document_skips += stats.candidates.settled_document_skips;
        self.geometry_locates += stats.geometry_locates;
        self.complete_member_contains_tests += stats.complete_member_contains_tests;
        self.documents_added += stats.documents_added;
    }

    fn merge(&mut self, other: &Self) {
        self.point_lookups += other.point_lookups;
        self.empty_lookups += other.empty_lookups;
        self.stored_cells_opened += other.stored_cells_opened;
        self.clipped_shape_refs += other.clipped_shape_refs;
        self.seen_skips += other.seen_skips;
        self.document_lookups += other.document_lookups;
        self.filtered_skips += other.filtered_skips;
        self.settled_document_skips += other.settled_document_skips;
        self.geometry_locates += other.geometry_locates;
        self.complete_member_contains_tests += other.complete_member_contains_tests;
        self.documents_added += other.documents_added;
    }
}
#[derive(Default, Clone, Serialize)]
pub(crate) struct Work {
    probes: u64,
    ns: u64,
    containment: Containment,
    occupied: Occupied,
}
impl Work {
    pub(crate) fn sample(st: &DistanceStats, ns: u64) -> Self {
        let mut w = Self {
            probes: 1,
            ns,
            ..Self::default()
        };
        w.containment.observe(&st.containment);
        w.occupied.observe(&st.occupied);
        w
    }
    fn merge(&mut self, r: &Self) {
        self.probes += r.probes;
        self.ns += r.ns;
        self.containment.merge(&r.containment);
        self.occupied.merge(&r.occupied);
    }
}
#[derive(Default, Serialize)]
pub struct Report {
    pub outer_positive: u64,
    pub outer_negative: u64,
    pub prepared_values: u64,
    pub preparation_ns: u64,
    /// Indexed by number of segment probes through the first hit (including earlier value heads).
    pub positive_probe_rank: Vec<u64>,
    /// Categories: witness, early negative of eventual positive, final negative.
    groups: [Work; 3],
    segments: Vec<[Work; 3]>,
}
impl Report {
    pub(crate) fn new(segments: usize) -> Self {
        Self {
            segments: vec![Default::default(); segments],
            ..Self::default()
        }
    }
    pub(crate) fn end_doc(&mut self, hit: bool, probes: &[(usize, bool, Work)]) {
        self.outer_positive += u64::from(hit);
        self.outer_negative += u64::from(!hit);
        if probes.is_empty() {
            return;
        }
        if hit {
            self.positive_probe_rank
                .resize(self.positive_probe_rank.len().max(probes.len() + 1), 0);
            self.positive_probe_rank[probes.len()] += 1;
        }
        for (ord, witness, w) in probes {
            let k = if *witness {
                0
            } else if hit {
                1
            } else {
                2
            };
            self.groups[k].merge(w);
            self.segments[*ord][k].merge(w);
        }
    }
}
