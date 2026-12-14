# Distance benchmark

`distance-bench` compares Sphere distance walks. The existing `--walk flood`
includes query-component containment,
covering traversal and the uniform flood. The covering traversal already
performs positive-distance tests. None of these is an Intersects prepass.

`--walk occupied` is experimental. It keeps the covering traversal but
searches an adaptive query hierarchy against occupied stored ranges instead
of preparing a uniform flood. Initial containment tests complete mapped
members using the existing origin rule. A range can be accepted if a point
on the query is close enough to cover its enclosing cell, including clipping
and rounding allowances. Remaining candidates still need individual tests.

Acceptance assumes every listed shape has a point in the enlarged cell.
An edge near the cell or a correctly marked interior center is enough.
Agreement on result sets alone does not establish this property. Other
listings of the same document can hide a misplaced reference.

## Build

Use Cargo to build ingest, merge and the benchmark:

```sh
cargo build --release --target-dir "$ARTIFACTS/target" \
  --bin ingest --bin merge --bin distance-bench
B="$ARTIFACTS/target/release"
```

Until the spatial instrumentation is published, supply Cargo's local override:
`--config 'patch."https://github.com/flatheadmill/tantivy.git".tantivy-spatial.path="/absolute/path/to/spatial"'`.
The override updates Cargo.lock. Retain that resolved lock with the binary,
then restore the repository's published lock after testing. Do not commit a
local-override lock as though it were the published dependency pin.

Keep the Cargo command, compiler version, checkout revisions, dirty diffs,
untracked source and executable hashes in the retained run directory. A README
is sufficient; no build recorder or special producer executable is required.
The benchmark embeds Cargo.lock at compilation and reports its hash and the
resolved Tantivy, spatial and common package versions and sources. Unused
patch entries are reported separately, not mistaken for dependencies. A path
override has no Git source in the lock and is labelled local. The retained
README supplies that checkout's revision and changes, as well as Riffle's own.
Do not infer a compiled revision from the checkout present at run time.

## Identified ingest

```sh
"$B/ingest" --input "$SOURCE" --dir "$ARTIFACTS/fresh" \
  --source-ordinal --threads 1 --batch-size 100000 --memory-gb 1
```

This mode requires a new destination. Each document has a stored, indexed and
fast `source_line` field. It is the one-based physical input line, counted
before blank or invalid records are skipped. Duplicate geometries remain
distinct documents. `--limit` counts accepted records, not physical lines.

`source-ingest.json` is published atomically only after successful completion.
The receipt contains the full source-file hash, physical lines consumed,
accepted count, skipped line numbers and reasons, winding normalization
counts, writer settings, surface and original segment layout. The source is
hashed before and after ingest. An incomplete directory without this receipt
cannot be benchmarked. Keep the receipt when copying an index. It describes
ingest; a run records the current segment layout after any merges or deletions.

The extra source_line field is appended after the normal fields. Ordinary
append requires exact schema agreement, so an interrupted identified ingest
without a receipt cannot be mistaken for an ordinary index.

The default source-ordinal writer uses one thread. Batch size is a commit
interval, not a promise about segment size. Ordinary ingest keeps its existing
thread default.

## Query manifest

```json
{
  "version": 1,
  "queries": [
    {
      "name": "box",
      "geometry": "box.json",
      "sha256": "the SHA-256 of the geometry file",
      "radians_bits": "3f3492beb441bce5"
    }
  ]
}
```

The example uses 2000 metres with radius 6371000 metres. Generate the bits
from the intended angular distance, for example with Python:

```python
import struct
bits = struct.pack(">d", 2000.0 / 6371000.0).hex()
```

Geometry paths are relative to the manifest. A file contains a GeoJSON
geometry or Feature. The driver verifies every file hash and requires finite
positive distances no greater than pi. It records the exact threshold bits
and projected vertex bits used. It does not silently clamp a threshold or
interpret a physical unit. Names must be unique ASCII letters, digits,
underscores or hyphens.

```sh
"$B/distance-bench" run \
  --dir "$ARTIFACTS/fresh" --queries "$QUERIES" \
  --walk flood --repeats 1 --out "$ARTIFACTS/fresh-run"
```

The output directory must not exist. Each query gets a sorted source-ordinal
JSON array. `run.json` is the completion record and includes result hashes.
The driver checks live source identities for missing, repeated or out-of-range
values. `--filter none` is the default and measures the production literal
kernel call. Deleted hits are removed and counted during extraction, after
search. `--filter live` instead passes the live-document bitset to the kernel;
this is a separate eligibility-filtered experiment, not a complete join-engine
benchmark. The report names the mode. Repetition checks compare deleted
segment/doc addresses as well as live source ordinals. Source identity is
`(source hash, source_line)`, not the ordinal alone.

The default `--docids ignore` resolves accepted shapes to documents from
the geometry directory. Use `--docids sidecar` to read the document ids
directly instead. This requires a sidecar on every nonempty spatial
segment. Flood does not use it. Compare both modes on the same index.

Preparation is timed once. One untimed warmup precedes repeated search. Search
time is the sum of per-segment calls; opening readers, identity checks, result
extraction, sorting and file serialization are outside that time. This is a
warm mapped-index run, not a cold-cache measurement. Reader construction and
resolver setup for each call are also outside the search timer.

Headline timings are labelled "patched ordinary search". Result equivalence
is tested, but timing equivalence with an unmodified pinned build has not yet
been measured.

A separate diagnostic replay records containment, covering and the selected
boundary phase, and must produce exactly the same IDs. The unselected boundary
phase is null. Diagnostic clocks include counter overhead and are not the
headline uninstrumented search timings.
Counters count repeated operations, not unique cells or shapes. Document
lookups, clipped-shape references and newly added documents are distinct.
The diagnostic also counts point and range lookups, kd-tree calls, geometry
locates, stored-edge fetches and query-containment tests. These count the named
calls, not internal cache reads or unique geometries. Component crossing edges
count only the initial containment loop, not every internal point-in-polygon
operation. In the flood selector's initial loop, the crossing-edge and
stored-edge-fetch counts coincide. Occupied containment counts complete-member
calls instead; its internal edge fetches are not counted and component crossing
edges is null when that helper was called. Kernel document additions include
deleted hits under `--filter none`; result counts exclude them. Allocation peak,
complete-value decode count and a separate Intersects result are not measured;
those fields are null.

The occupied queue counts ranges after containment and covering. Each pop
splits, rejects, skips an already settled leaf, accepts a range or visits a
leaf. Level counts distinguish visits, rejections and acceptances.
`acceptance` separates inherited vertex, query node vertex and query edge
tests. It also records the number of directory positions covered, references
read and new documents added. The last count is part of `documents_added`,
not in addition to it.

With the sidecar, each accepted reference supplies a document id. Without
it, the same reference supplies a shape, which may already have been seen.
This can change the breakdown of skips but not the number of references
or additions. An accepted singleton reuses the leaf precheck and does not
count as an additional decode.

Preserve the fresh index, merge a copy, then repeat against the copy. Use the
same recorded binary and manifests and compare the ordinal arrays. Timings
normally use the merged control; fresh segments supply a lifecycle check.

## Run identity

Each run records the current meta.json hash, segment inventory, executable
hash, exact arguments, embedded lock hash and dependency sources, source
receipt and query hashes. Export records the same index and executable
identity, plus its source and output hashes and optional ordinal-list hash.
Keep the actual source, queries, lock, executable and build notes alongside the
results. These records identify the experiment; they do not track an index's
mutation history. No concurrent source or index writers should run during it.

## Export

```sh
"$B/distance-bench" export \
  --dir "$ARTIFACTS/fresh" --out "$ARTIFACTS/geometry.jsonl" \
  --ordinals "$SELECTED_LINES"
```

Omit `--ordinals` for every live document. The selection file is a JSON array
of unique positive source lines; missing or deleted lines are errors. Export
writes GeoJSON Features with `properties.source_line` and the normalized
stored geometry, in segment/document order. The exported geometry is not
reconstructed from index edges.

Each row also has `properties.projection_check`. Export reprojects its stored
JSON through Riffle's adapter, reads the document's indexed value and compares
member metadata and XYZ coordinate bits. `match` means those representations
agree. Coordinate, member, document-id and value-count mismatches are reported
separately, not rounded away. `unindexed_empty` describes an empty source with
no stored value head; it is not a bitwise match claim. The manifest totals
these statuses. The check requires one stored JSON value per document, as
emitted by ingest. Inspect the statuses before using an export as an external
reference. Matching projection does not establish identical PostGIS predicate
conventions. The companion `.manifest.json` records source and output hashes
and is the completion marker. Existing output files are not replaced. A failed
export may leave an incomplete data file without a completion marker.

## Complete-value reference

```sh
"$B/distance-bench" reference \
  --dir "$ARTIFACTS/fresh" --queries "$QUERIES" --out "$ARTIFACTS/reference"
```

This calculates distance over live complete values using the document-to-value
map, not cell-index discovery. It checks all member pairs, both containment
directions and edge pairs. Scalar distance and crossing predicates are shared
with the indexed walk, so this is not an independent numerical implementation.
Use a few-edge query for an exhaustive corpus run; a detailed polygon can make
this calculation expensive.

For a declared subset, add `--ordinals FILE` with the same unique, positive,
live source-line array accepted by export. The report identifies the selection
hash, population count and selected scope. An omitted selection means the
complete live corpus. Sampled results are not an exhaustive corpus reference;
retain the sample construction and selected IDs before comparing indexed
results. The selection changes which documents are read, not how their
complete values are calculated. Empty documents count in the population but
have no complete indexed value or distance match.

Add `--record-distances` to retain a JSONL row for every complete value, with
its segment ID, source line, segment-local value head and exact squared-chord
bits. The computed minimum does not depend on the requested threshold. A
separate `no_geometry` row accounts for each live document without a value.
The report binds the row file by hash and counts. This option works with or
without an ordinal selection. Its timer includes row serialization and flush.

Routes identify the return path in evaluation order, not a topological class:
`query_vertex_in_candidate`, `candidate_vertex_in_query`, or `edge_minimum`.
An edge minimum can be zero. A later containment match can supersede an
earlier edge-pair zero. The bits remain authoritative; radians are diagnostic.
Infinity, negative and NaN have explicit tags. A consumer deriving result sets
must reject negative or NaN rows as unresolved rather than silently skipping
them; positive infinity is a nonmatch. OR value comparisons by source line,
using the exact recorded squared-chord threshold and inclusive comparison.
The writer uses that same comparison without excluding special values.

This reference is deliberately regional. Every query and stored vertex must
lie strictly inside a checked 30-degree cap about the first query vertex.
The Hilbert start and (1,0,0) must both lie between 60 and 120 degrees from
the center. Reference arcs therefore lie between 30 and 150 degrees.
Interior is defined by complete-ring parity starting at false in
the cap's complement. For a simple ring this selects its smaller side.
Ring offsets and closure are checked before calculation. Polygon validity is
not checked: a self-intersecting closed ring can have consistent parity.
Containment is evaluated from both outside points and must agree wherever
tested. A zero-distance match may end testing early; this does not check parity
at every vertex of a matching value.
Values outside the cap, invalid ring structure or parity disagreements stop the
calculation without a completed reference.json. The error names the source
line. Such a run is a failed exhaustive check, not a partial reference answer.
This avoids inheriting the stored initial containment bit.

Stored true initial bits are counted and reported by source line in separate
files, not silently repaired or dropped. Investigate these records, including
degenerate or self-intersecting rings, before treating agreement as a broad
correctness result. The calculation inherits projection and normalization from
the edge store. Use export's projection comparison to check stored values
against stored GeoJSON separately. The report identifies the cap and outside points. Its
elapsed time includes value decoding and direct calculation, unlike the
indexed search timer. Sorted source-ordinal files use the same names as run.
The closest computed complete-value distances on either side of the threshold
are retained with source lines and exact squared-chord bits. Their angular gaps
are diagnostic conversions, not rigorous bounds on scalar distance error. A
document with multiple values can contribute a value to either side.
Michigan ingest has one geometry value per document. Query records also retain
the threshold's squared-chord bits for comparison in the primitive's own
representation. Those bits are authoritative; do not derive tight error bounds
from subtraction of rounded angular conversions. Each neighbor record repeats
the scan scope: a selected run's margin is not a corpus margin.

Query records and reference results also report the largest rounded squared
vertex-length error. This is a floating-point measurement, not an exact norm
or proof that every input meets a primitive's normalization premise. The
smallest nonzero coordinate is retained to check the normal-product assumption
when bounding the measurement's own rounding error.

## Raw listing checks

```sh
"$B/distance-bench" listings --dir "$INDEX" --ordinals "$SELECTED_LINES" --out "$LISTINGS"
"$B/distance-bench" query-listings --queries "$QUERIES" --out "$QUERY_LISTINGS"
python3 scripts/check_sphere_listings.py "$LISTINGS" --out "$REPORT"
```

For large stored members, `listings --max-parity-crossings N` counts the
potential centre-parity work before doing it. The charge is twice the number
of complete-member edges times the number of listing and omitted-cell centres,
summed over all selected closed members. Open members incur no parity charge.
An export above the limit writes `budget-exceeded.json`, exits nonzero and
writes no raw data or completion manifest. A completed export records the
charge and the actual crossing-test count; cap shortcuts can reduce that count.

The Python checker accepts `--max-bound-records`, `--max-complete-edges`,
`--max-edge-occurrences` and `--max-owner-complement-cells`. These limits count
work before rational clipping. The last requires `--check-owner-margin`.
An ordinary-stage limit leaves the geometric checks unrun. An owner-only limit
still permits the ordinary checks, but cannot produce an overall pass.
Reports distinguish a pass (exit 0), a failed check (exit 1), and uncompleted
work (exit 2). Invalid input or a checker error can also exit nonzero without
a report; that is not a completed geometric failure. Early counts are marked
as lower bounds. A record-count stop precedes raw-file hashing and says so.
Limits cannot be combined with mutation controls.

Stored export requires an explicit live source-ordinal selection. It inventories
every edge from the complete selected members, then scans the whole cell
directory for every occurrence, including distant unsupported listings. Query
export includes every member and cell of each prepared adaptive query index.
Endpoints, actual cell centres and bounds at zero padding, P and P+E are raw
binary64 bits. P is CELL_PADDING; E is the sum of face and rectangle clipping
errors. The completed manifest binds all three JSONL files and identifies the inputs.
Centre containment uses the same checked regional complete-ring reference as
above, not a stored initial bit. These commands retain that regional restriction.
The checker requires a false stored initial bit for every closed member, so the
regional reference and indexed value use the same inside convention. The
complete parity shares the engine's crossing primitive; it is independent of
stored state and cell discovery, not an independent numerical predicate.

The Python check treats those coordinates and bounds as exact dyadics. A
non-antipodal minor arc follows directions of `(1-t)*a+t*b`; homogeneous face
halfspaces give exact rational intervals in t. Their union detects missing
middle portions as well as edges with no listing. Frame controls compare exact
u/w and v/w with the engine's rounded coordinate conversion and check positive
w on the engine's preferred face. Angular and UV gap sizes are diagnostic
conversions, not additional exact claims.

The report separates coverage gaps, unsupported edge occurrences, per-value
support and centre-state disagreements. One supported listed edge or a checked
inside centre suffices for positive value support in a cell. Support at P+E is
reported separately; this is not a universal proof of that error margin, and
acceptance bounds would have to enclose whichever support region is justified.
The edge-listing histogram shows how many edges exercise the interval union.
The command returns failure for nominal or padded gaps, unsupported values at
P+E, centre disagreements or missing nominal interiors, after writing the
findings. It does not reconstruct the merge path.

For each closed member, omitted.jsonl partitions the complement of its listed
nominal cells into maximal S2 cells, with complete-member parity at each centre.
The checker decodes each cell id one Hilbert child at a time and recomputes its
nominal bounds with the same binary64 operation order, requiring identical bits.
It verifies a non-overlapping partition of all six faces and that each centre
is strictly inside its nominal rectangle, using exact dyadic comparisons.
After that member's nominal boundary coverage passes, no boundary crosses an
omitted cell's open interior. Its parity is constant there, so an inside centre
exposes a missing interior listing. A failed boundary check leaves that member's
interior verdict unavailable, not passed. This is nominal geometric coverage,
not a proof of exact point ownership after floating-point coordinate conversion.
Older exports without omitted-cell data explicitly report that the interior
check did not run, even when their other checks pass.

Add `--check-owner-margin` for the more expensive point-ownership check. It
constructs the complement of each edge's own listings within its collection,
expands each nominal rectangle by the exact rational margin `4 * 2^-52`, and
requires that the complete edge not meet it. Every edge's listings and omitted
cells are checked as a complete six-face partition before any rejection.
An exact endpoint UV box avoids
unnecessary interval calculations; touching is never pruned. The report names
the failing edge and omitted cell for each failed edge, retaining the first 50
failures and the complete failed-edge count.

The margin exceeds the reviewed `37/12 * 2^-52` per-axis bound for exact UV
outside the cell selected by binary64 point-to-cell conversion. Combined with
nominal interior coverage and checked centre states, it supplies the geometric
listing conditions for member discovery and cell-local parity. This is complete
for every exported query member and remains selected-member evidence on stored
indexes. It assumes the stated conversion bound and shared crossing primitive;
it neither certifies all stored geometry nor changes distance acceptance radii.
The margin is sufficient, not necessary, so failure alone does not establish
an incorrect query result. Open-member margins check builder behavior rather
than a parity requirement.

The report can identify a necessary occurrence of a multi-listed edge. Rerun
with `--drop-listing COLLECTION MEMBER CELL` to omit that real exported listing
as a mutation control; a resulting gap must fail. The source export is not
modified, and the report names the mutation. A separate reported candidate is
an edge-free interior listing: dropping it must fail interior coverage while
leaving boundary coverage intact.
An independent `--flip-center COLLECTION MEMBER CELL` control must report a
centre-state mismatch. Run the independent script tests
with `PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_sphere_listings.py'`.

## Checks

The ordinary integration test uses Cargo's ingest, merge and benchmark binaries
on a small temporary fixture. It checks source identity, skipped lines,
normalization, duplicate records, both selectors' fresh/merged result equality, export,
deletion/filter handling, bad query identity, no overwrite and Plane rejection.
It does not load a retained corpus or require special build records.

```sh
cargo test --test distance_bench
cargo test --release --test distance_bench
```

Use the same local dependency override when testing unpublished spatial changes.

## Reducing recorded distances

`scripts/reduce_distance_rows.py --manifest PLAN --out DIR` validates a
predeclared set of reference shards before publishing `reduction.json`. The
plan binds the executable, index metadata, ingest receipt, source, primary
query manifest and geometry hashes. Threshold bits must match hash-bound
Rust-produced query records for the same geometry. The first threshold is the
one computed directly; additional thresholds are derived from those rows.

The inventory is a hash-bound text file with one positive source ordinal per
line in increasing order. Shard selections are JSON arrays containing stripes
by position in that inventory, in plan order. Every shard must have a zero exit
code, a completed reference report and the expected identities. Reduction
checks every live ordinal, explicit empty documents, per-value uniqueness
within and across shards, row hashes and counts, primary result bytes and
primary threshold neighbors. Rows need not be in source order. Final arrays
are sorted and values are ORed by document. Complete-mode inventory cardinality
must equal the reported live index cardinality; the reference already checks
each selected ordinal is live. Negative or NaN rows fail the run.
A failed reduction can leave diagnostic files, but never a completed report.

The reducer retains per-shard derived arrays, sorted value-head inventories,
route totals and the closest complete-value distances on either side of each
threshold. Aggregate distance ties use the smallest source line, then segment
ID and value head. Per-shard neighbor checks preserve Rust iteration order.
These are calculated minima under the reference's shared scalar
predicates, not rigorous numerical error bounds or topological classifications.

## Conservative merge-origin checks

```sh
"$B/distance-bench" origins --fresh "$FRESH" --merged "$MERGED" \
  --ordinals "$SELECTED_LINES" --out "$ORIGINS"
```

This bounded exporter selects output cells through the requested source
records, then compares their whole listings, including unrelated members.
It requires identical ingest receipts, one final segment, no retained deleted
documents, exactly one value per document, equal live source/member-count
inventories and internally disjoint directories. Values within one document
can reorder on merge, so a value ordinal is not a portable identity. Complete
member bits are checked for every member in the selected whole output cells.

Every fresh cell participates in the overlap scan. A canonical-equal source
cell disjoint from all other fresh cells is classified as `source_disjoint`.
A new cell ID, combined membership from different source segments, or a whole
listing different from every same-ID input proves `rewritten`. Overlapping
equality remains `unknown`, even for one merge call: an earlier absorption can
split an ancestor and drop an empty child before a later source cell arrives.
A changed listing in the source-disjoint case fails the check outright.

The report assumes the output descends from those inputs through Interleaver.
It records content checks and index identities, not an execution trace. Retain
clone/merge commands and their completion qualifications beside the experiment;
matching contents alone does not prove ancestry. These labels do not establish
edge support, polygon interior coverage or distance correctness. Use them to
separate stored-side evidence without pretending that equal cell IDs identify
a pass-through path.

## One-member streaming check

`check_streamed_sphere_listing.py` accepts only a version 3 export with one
closed member. It checks the full listed/omitted partition, nominal bounds,
strictly interior centres, hashes and counts while streaming both files.
Only edge-bearing listings are retained for exact boundary, support and owner
margin work. Interior coverage still requires complete nominal boundary
coverage. A large population of edge-free interior listings therefore need not
be retained in memory. Its report is a separate instrument, not a change to an
earlier all-records budget result.

The default limits are one million retained edge-bearing records, one million
complete edges, one million edge occurrences and ten million per-edge
complement cells. An unrun owner stage keeps the overall result unresolved
unless an ordinary check failed. Diagnostic samples are explicitly bounded;
separate failure counts remain complete. An input error produces no verdict.

## Directory reference distribution

```sh
"$B/distance-bench" references --dir "$MERGED" --fresh "$FRESH" --out "$REFERENCES"
```

This command measures the whole merged cell directory, not a query region or
search timing. It requires one final segment, no deleted documents and exactly
one geometry value per source document. Per-member rows count shape references,
edge-free references, edge occurrences and stored inside-centre flags. No
complete parity is computed by this counter. They also
record geometry kind, complete edge count and the derived listing byte cost.
The summary includes per-cell histograms and cumulative reference shares for
the top 10, 100 and 1,000 members.

The current uncompressed format stores nine bytes per shape reference, four
bytes per listed edge, and four bytes per reference in the document-id section.
Each cell also has a 12-byte header and a 24-byte directory entry; the footer
has 20 bytes. The command checks the derived cell and document-id totals
against the actual field sections. These figures exclude complete geometry
storage and component/container overhead. Fresh-index section byte totals are
reported separately, without per-member attribution.

Nonempty members with no listing are reported separately as findings, with an
expected count of zero. Edge-free references measure a polygon's interior
overlap with the directory partition, not its own complexity. Neighbouring
geometry may subdivide that partition and repeat a large simple polygon's
13-byte listing and document-id entry in every covered cell.

## Complete edge presence

```sh
"$B/distance-bench" edge-presence --fresh "$FRESH" --merged "$MERGED" \
  --references "$REFERENCES/references.json" --out "$PRESENCE"
```

This separate check establishes only whether every real stored member edge
appears in at least one listing, and whether every listed edge index names a
real edge of its member. A singleton point and a stored zero-length edge each
count as an edge. Repeated valid references are legitimate. Presence does not
establish coverage of every portion, clipping bounds, support or parity.

Each segment is checked separately with member vertex-prefix offsets and two
bitsets, real edge starts and seen indices. Ring ranges, raw vertex slices and
decoded vertex counts must agree with the prefixes. An index is checked against
its own member before its prefix is added. Out-of-range occurrences never
access the bitsets. The report states the inventory-derived memory use.

Missing edges and invalid listing occurrences are streamed to separate,
hash-bound files. Invalid occurrence counts are not distinct-index counts;
distinct invalid in-range starts are reported separately. Both expected
finding counts are zero. A completed report with findings exits nonzero, as
does an input error without a completion report. Merged totals must match the
identified reference-distribution report; each fresh segment's reference count
must match its document-id section size divided by four.
