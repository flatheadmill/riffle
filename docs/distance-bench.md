# Distance benchmark

`distance-bench` measures the existing Sphere distance query. It does not
implement a new walk. `--walk flood` includes query-component containment,
covering traversal and the uniform flood. The covering traversal already
performs positive-distance tests. None of these is an Intersects prepass.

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

Preparation is timed once. One untimed warmup precedes repeated search. Search
time is the sum of per-segment calls; opening readers, identity checks, result
extraction, sorting and file serialization are outside that time. This is a
warm mapped-index run, not a cold-cache measurement. Reader construction and
resolver setup for each call are also outside the search timer.

Headline timings are labelled "patched ordinary search". Result equivalence
is tested, but timing equivalence with an unmodified pinned build has not yet
been measured.

A separate diagnostic replay records containment, covering and flood clocks
and work counters, and must produce exactly the same IDs. These clocks include
counter overhead and are not the headline uninstrumented search timings.
Counters count repeated operations, not unique cells or shapes. Document
lookups, clipped-shape references and newly added documents are distinct.
The diagnostic also counts point and range lookups, kd-tree calls, geometry
locates, stored-edge fetches and query-containment tests. These count the named
calls, not internal cache reads or unique geometries. Component crossing edges
count only the initial containment loop, not every internal point-in-polygon
operation. In that loop, the crossing-edge and stored-edge-fetch counts
coincide. Kernel document additions include deleted hits under `--filter none`;
result counts exclude them. No new-walk counters, allocation peak,
complete-value decode count or separate Intersects result are claimed; those
fields are null. `.docids` is not read by this path.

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

## Checks

The ordinary integration test uses Cargo's ingest, merge and benchmark binaries
on a small temporary fixture. It checks source identity, skipped lines,
normalization, duplicate records, fresh/merged result equality, export,
deletion/filter handling, bad query identity, no overwrite and Plane rejection.
It does not load a retained corpus or require special build records.

```sh
cargo test --test distance_bench
cargo test --release --test distance_bench
```

Use the same local dependency override when testing unpublished spatial changes.
