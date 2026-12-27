# Named places: a South Dakota corpus

Which Riverside Park is within 200 feet of the James River? The example now
indexes the **whole tagged geometric population** of a sorted OSM snapshot.
Names, parks, rivers and towns are search predicates, not conversion filters.
This replaces the old city/town/village FeatureCollection and `--name --bbox`
example. Old indexes need rebuilding.

The [Named Places package](../crates/named-places/Cargo.toml) builds both
`named-places` and its sibling `merge`. It is a default workspace member, so
the root commands below still work. The package reaches the engine only through
`riffle::consumer`; it has no direct backend dependency. Its checkpoints bind
the builder to the workspace `Cargo.lock`. Finish any interrupted ingest or
sealed merge with the binaries that started it, not a rebuild of the new
package.

## Quickstart

The conversion and quickstart scripts moved from the repository's
`scripts/` directory to `crates/named-places/scripts/`. Binary names and
the workspace `target/release` directory have not changed.

Use Python 3.11+ (standard library), osmium-tool on `PATH` (tested with
1.19.1, libosmium 2.23.1) and Rust with Cargo. Save a sorted snapshot from
[Geofabrik](https://download.geofabrik.de/north-america/us/south-dakota.html)
outside Git. From the repository root, give the driver a **local file** and
a **new directory outside Git**, not a URL or an existing index:

```sh
pbf="$HOME/Downloads/south-dakota-latest.osm.pbf"
out="$HOME/riffle-sd"
python3 crates/named-places/scripts/quickstart.py "$pbf" "$out"
```

The [current South Dakota download](https://download.geofabrik.de/north-america/us/south-dakota-latest.osm.pbf)
is a moving snapshot. It reproduces the procedure, **not** the answer key.
Geofabrik no longer serves the dated `south-dakota-251010.osm.pbf` URL.
To reproduce the [historical results](#replay-and-provenance), use a retained
copy with the recorded SHA-256. The digest, not the filename, selects those
checks. The historical [Michigan](#resume-a-merge) and [United
States](#united-states-result) extracts also have fixed profiles. For other
extracts the driver checks the ledger, populated point, line and polygon
classes, an indexed source-line probe and consistent counts and hits.
South Dakota searches may legitimately return nothing.

The driver builds locked release binaries, converts the PBF, ingests bounded
segments and merges them to one. It compares the complete search replies
from fresh readers before and after merging, then prints three commands for
the finished index. Only `$out/complete.json` marks success. It records the
dataset, document and segment counts, profile, seal and endpoint digests,
and stage timings. Merge time includes both sets of searches. The driver
renders `before.log` and `after.log` from the actual commands and replies
in the index receipts; it does not run a second suite.

### Space and retention

Approximate sizes for the historical extract, **not** peak space requirements:

| Artifact | Size | What to keep |
| --- | ---: | --- |
| Original `.osm.pbf` | 41 MiB | Raw OSM nodes, way references and relations. Keep it to reproduce conversion or change shape policy. |
| `corpus/` | 473 MiB | Flattened GeoJSON Text Sequence, manifest and ledgers. Keep it to rebuild without converting; the manifest records the PBF header and digests. |
| `index/` | 680 MiB | Historical v1 index, before repeated names. Keep the **whole directory**, including the ingest receipt, to search. |

Allow several GiB extra for the temporary SQLite join, overlapping segments
during merging and Rust builds. Search does not need the PBF or corpus once
the build succeeds. Keep the small manifests, ledgers, logs and summary for
provenance. Discard the feature stream only if you can reconvert or no longer
need to rebuild. A new download cannot replace a discarded snapshot.

### If a stage fails

Inspect the last log printed by the driver and, for export errors,
`corpus/osmium.log`. The default command never reuses a destination.
If ingest finished but the run was interrupted during or after compaction,
keep both original binaries in `target/release` and run:

```sh
python3 crates/named-places/scripts/quickstart.py "$pbf" "$out" --resume-merge
```

This checks the original PBF, corpus and ingest evidence and [retries
compaction](#resume-a-merge) in place, without rebuilding. It refuses a
completed run. Prior logs are preserved; the summary reports timings only
for the retry, not an estimate of the interrupted work.

To start over after conversion, the driver can verify and copy the
existing corpus rather than convert again:

```sh
python3 crates/named-places/scripts/quickstart.py "$pbf" "${out}-retry" --from-corpus "$out/corpus"
```

If the corpus is incomplete or corrupt, omit `--from-corpus`. For interrupted
ingest, [manual resume](#resume-a-manual-ingest) can instead keep the
committed prefix in place. Never append by guessing a source offset.
A completed ingest is not proof that merging and the reopened checks succeeded.

## Manual build

To run individual stages instead of the driver, use the same `pbf` and a fresh
`out`. To recover manually from a completed conversion, skip the converter
and supply a new index directory to `build`.

```sh
cargo build --locked --release --bin named-places --bin merge --target-dir target
python3 crates/named-places/scripts/geofabrik.py "$pbf" "$out/corpus"
target/release/named-places build --input "$out/corpus" --dir "$out/index" \
    --batch-size 50000 --batch-bytes 33554432
```

### Resume a manual ingest

Keep the **exact** `named-places` executable used to start the build. For a
long run copy it out of Cargo's target directory before starting. A rebuild,
even from the same source, might produce a different binary. For example,
after the manual build command above is interrupted, if its binary is
still in place:

```sh
target/release/named-places build --resume \
    --input "$out/corpus" --dir "$out/index" \
    --batch-size 50000 --batch-bytes 33554432
```

Use the original manifest, feature stream and limits. This option resumes
**ingest**, not PBF conversion, compaction or the quickstart driver. It does
not copy the corpus. If no initial tagged commit was published, start a fresh
index. Older completed indexes can still be searched and merged, not resumed.

The writer commits the byte boundary, source identity, counts and digests
with the data in Tantivy's metadata. Under the exclusive writer lock, resume
checks the schema, spatial and row components, file checksums, document counts and
last indexed source line. It reads and transforms the committed source prefix
again to verify its digest, ordering and batch boundaries, **without indexing
those rows again**. This costs a sequential replay. It never trusts a
`batches.jsonl` tail or a buffered file position.

A tagged partial index cannot be searched or merged. After the final commit,
the same command can regenerate a missing receipt or logical batch ledger
**before sealing**. A conflicting receipt is an error. Segment inventories
describe the original completed ingest; one batch can flush several segments.
This supports ordinary process interruption with one writer, not power-loss
recovery or repair of an index modified by other tools. Do not run resume
against a merged or edited index. Run the checks below separately.

## Query, compact, repeat

Each search reopens the index. The first JSON line reports candidate and
returned counts; subsequent lines contain the stored hits. Use `--count`
to count verified matches without rendering hits. A fuzzy count still checks
stored aliases. These queries use the same Riffle language inside `$query`. Single quotes protect the dollar
signs and preserve backslashes.

```sh
places() { target/release/named-places search --dir "$out/index" "$@"; }

places --query 'shape:polygon AND tags.leisure:park AND name:"Riverside Park" AND geometry:$within(200ft, $query(shape:line AND tags.waterway:river AND name:"James River"))'

places --query 'shape:polygon AND tags.leisure:park AND
    label:$fuzzy("Riversdie Park") AND
    geometry:$within(200ft, $query(
        shape:line AND tags.waterway:river AND label:$fuzzy("Jmaes River")
    ))'

places --query 'shape:point AND tags.place:town AND geometry:$within(1km, $query(shape:line AND tags.highway:motorway AND route_ref:"I 90"))'

places --query 'tags.gnis\:feature_id:"1257409"'
places --query 'tags.place:town AND label:$fuzzy("Pine Rigde") AND geometry:$intersects(-103 42.7, -102 42.7, -102 43.3, -103 43.3)'

target/release/merge --dir "$out/index" --target 1 --segments 4 --threads 1
# Repeat the searches above, comparing complete hits, not internal addresses.
```

On the historical South Dakota snapshot:

* The first two searches return `osm:w570064954` (area `a1140129908`) once,
  with river witnesses `w324923313` and `w219666055`. Change 200ft to 80ft:
  none; 90ft: one. At 200ft Big Sioux River gives `a956703268` and
  `a1678768300`; Missouri River gives none. Without the spatial restriction
  there are four matching park polygons: a three-candidate bound refuses.
* The road search gives Wall, Murdo, Summerset and Kennebec. At 1010m it
  adds Plankinton. Adding `population:>1000 AND` at 1km leaves Summerset.
  On motorway lines `tags.ref:"I 90"` matches 354 ways, `route_ref:"I 90"`
  matches 676. Ways are not aggregated into logical routes.
* The final two searches retrieve that same James River park by GNIS ID
  and Pine Ridge (`osm:n30049581`) by misspelling within a rectangle.

### Resume a merge

For a tagged build, keep `merge` and its sibling `named-places` executable
together. Rerun the same merge command after interruption:

```sh
target/release/merge --dir "$out/index" --target 1 --segments 4 --threads 1
```

Under the writer lock, `merge` checks ingest evidence and the original
segment inventory. It runs the profile with fresh readers, writes
`pre-merge.json` and atomically commits a `sealed_for_merge` payload without
adding documents. The seal binds the exact EOF payload, ingest receipt,
initial segment set, profile, replies, both executable digests, target,
group size and thread count. Never replace the binaries or edit the evidence
to get past a mismatch. An untagged index still uses plain generic merging.

Each group publishes independently, preserving the seal. Restart plans from
the surviving segments, **not** a round number. Optional `--rounds N` limits
this invocation only; zero seals without merging. A successful limited run
need not have reached the target. Each completed round records its observed
input and output segment-set digests, counts, parameters and elapsed time
in `merge-round-<input digest>.json`. An interruption may leave a gap.
At the target, `merge` verifies the live population and absence of deletes,
reopens for every command, and publishes `merge-complete.json` only if exit
statuses, stdout and stderr match the sealed replies. A retry can recover a
missing endpoint, never invent a missing sealed baseline or overwrite
conflicting evidence.

The exact argument vectors are in `pre-merge.json` (run from the index
directory, using `--dir .`). Each v2 profile keeps the v1 commands in order
and appends a sample and count for `names:$exists(language:lkt AND value:"Wazíbló")`.
That gives the historical South Dakota snapshot 29 commands instead of 27.
Michigan PBF SHA-256
`d31dce2defeab1ea3f9b1d4b499faf3e2474b814810e47797bce6deef938a1f0`
selects four population counts, three exact source-ID lists and one expected
refusal. With the `places` function above:

```sh
places --query 'shape:point AND tags.place:city AND label:$fuzzy("Detriot")' --max-candidates 103 --limit 11
places --query 'shape:point AND tags.place:town AND geometry:$within(1km, $query(shape:line AND tags.highway:motorway AND route_ref:"I 75"))' --max-candidates 103 --limit 11
grand='shape:polygon AND tags.leisure:park AND label:$fuzzy("Riversdie Park") AND geometry:$within(200ft, $query(shape:line AND tags.waterway:river AND label:$fuzzy("Grrand River")))'
places --query "$grand" --max-candidates 103 --limit 11
places --query "$grand" --max-candidates 102  # expected refusal: 103 inner candidates
```

The first returns Detroit (`osm:n18994998`), the second ten towns and the
third three parks (`osm:w32728596`, `osm:w493609623`, `osm:w53332627`).

## United States result

Riffle indexed 191,930,881 documents in 3,900 segments. Six merge rounds
left one segment and a larger index (about 170 GiB). All twelve replies
from the [US profile](../crates/named-places/src/merge/profile.rs) matched byte for byte
before and after merging. Two examples:

* `shape:point AND tags.place:city AND label:$fuzzy("San Fransisco")` with
  `--max-candidates 2` returned San Francisco (`osm:n26819236`) followed by
  South San Francisco (`osm:n150938939`). With `--max-candidates 1`,
  Riffle refused the search rather than returning just the first city.
* Which `place=town` points lie within 1 km of an I-75 motorway line?
  The US run repeated the Michigan query above, adding a geodesic fence
  to **both** the town points and the motorway lines inside `$query`:
  `geometry:$intersects(-90.5 41.5, -82 41.5, -82 48.5, -90.5 48.5)`.
  It returned the same ten town IDs. The fence is not a state boundary,
  and ten is not a national count.

This is a historical result, not a second quickstart. The pinned snapshot
`us-251112.osm.pbf` (2025-11-12T21:21:02Z, SHA-256
`e87f626315abd5218113af495838480aeb74af03566c3d6969036506858686e8`)
was unavailable for download as of December 26, 2026. Geofabrik's US
extract changes over time; a new digest selects the generic profile,
not this answer key.

The quickstart's 32 MiB batch limit also caps each record. The largest
converted record was 49,755,776 bytes, so the successful [manual
build](#manual-build) used 64 MiB (`--batch-size 50000 --batch-bytes 67108864`).

## What the converter does

`osm-shape-v1` accepts one positive, unique node/way/relation ID in sorted
type and numeric order. OPL supplies original string tags and references;
Osmium supplies geometry by `type_id` without injecting attributes into tags.
An on-disk SQLite join in the destination reconciles those streams. Untagged
objects support geometry construction but never become documents. Space is
needed for the temporary database in addition to the final output. Only one
object at a time is decoded; neither step builds a statewide in-memory ID set.

* Nodes are points. An open way can only be a line: even `area=yes` does not
  authorize closing it. Such conflicts are counted. For **closed** ways,
  `area=yes/no` wins. See [the complete table](../crates/named-places/scripts/geofabrik.py):
  buildings, parks, land use and water generally select areas; highway, rail,
  barrier and flowing water generally select lines, with value-specific
  exceptions. Mixed evidence selects a line; unknown closed ways default to a
  line. A missing chosen polygon is an exception, never a fallback hit.
* Boundary and multipolygon relations require complete direct way geometry.
  Nested area members are not silently ignored. Non-area relations, missing
  members, missing representations and malformed geometry go to
  `exceptions.jsonl`. Geometry checks cover coordinate ranges, distinct
  points and closed rings, not a separate topology proof. No clipping,
  repairing or inferring state boundaries from other objects.
* A source ID such as `osm:w570064954` identifies the OSM entity. The
  representation is `nN`, `wN`, or `aN` (twice a way ID, twice a relation ID
  plus one). The dataset combines namespace, policy and the complete SHA-256
  digests of PBF and feature stream. Metadata never replaces a tag named
  `type`, `id`, etc. The one-based source ordinal counts all OSM objects;
  export ordinal counts Osmium output and source line counts admitted records.
* `features.geojsonseq` is RS + one UTF-8 GeoJSON Feature + LF per record,
  with original tags in `properties` and provenance in `source`. The manifest
  records header, digests, versions, shape decisions, omissions and known
  relation-type recovery. Other differences retain both maps in
  `tag-differences.jsonl`. The builder checks order, IDs, framing, count and
  digest. A single record exceeding the byte limit fails. At EOF `batches.jsonl`
  records deterministic logical batch boundaries and digests;
  `corpus-ingest.json` binds the EOF checkpoint, ledger and **initial** segments. A failed build is not searchable through this CLI.

## Query fields

`tags` is one raw-tokenized, indexed and stored JSON object. Values are
strings even for dates, booleans and numbers. Escape literal dots as in
`tags.x\.y:"Case"`. Use exact predicates, not fast-field existence queries.
An empty key is indexed at the root: `tags:"Case"` matches only that key,
not every tag. Keys and query paths cannot contain U+0000 (NUL) or U+0001
(path separator). These characters remain valid in tag values.

For a literal backslash in a key, write **four backslashes in the query**.
The field grammar turns four into two, then the JSON path parser turns
two into one. With only one or two backslashes before a letter, the
query matches the key without the backslash. A literal dot still needs
just one preceding backslash.
In a shell, single quotes preserve the query text:

```sh
places --query 'tags.a\\\\b:Case'   # key a\b
places --query 'tags.a\\b:Case'     # key ab, not a\b
places --query 'tags.a\.b:Case'     # key a.b
places --query 'tags.a\\\\\.b:Case' # key a\.b
```

Build and prefix replay reject a tag value over 65,526 UTF-8 bytes rather
than indexing a truncated value. This applies to names too because every
name is also stored in `tags`.

`route_ref` splits only `ref` on semicolons, trims, removes blanks and
deduplicates. `population` (people) and `admin_level` (OSM level) promote
only nonempty ASCII decimals fitting u64. Failures are counted; raw values
are never replaced. `geometry` indexes the same exported GeoJSON stored as
`source_geometry`, on the sphere.

`name` is exact primary text. `label` indexes exact nonblank values from
`name`, `official_name`, `short_name`, `loc_name`, `alt_name`, `name:alt` and
localized `name:*`. The language hint is syntactic (2–3 ASCII letters,
optional hyphenated 1–8 character alphanumeric subtags), not a language
registry. Keys and language hints are returned from the original tags.
`name:etymology:wikidata` is not a label. Free text uses `name_text`;
`name_folded` adds ASCII folding.

### Repeated names

Fresh builds use declaration v2. Each selected label also supplies a row
in `names` with its exact `key`, optional `language` and original `value`.
Features without labels supply no rows. If a feature exceeds the row
admission limits, both build and replay stop at that source line.
These examples use the
[query helper above](#query-compact-repeat):

```sh
places --query 'names:$exists(language:lkt AND value:"Wazíbló")'
places --query 'names:$exists(language:en AND value:"Wazíbló")'
places --query 'names:$exists(language:en) AND names:$exists(value:"Wazíbló")'
places --query 'tags.place:town AND label:$fuzzy("Pine Rigde") AND names:$exists(language:lkt) AND geometry:$intersects(-103 42.7, -102 42.7, -102 43.3, -103 43.3)'
```

In the five-record replay, Pine Ridge (`osm:n30049581`) matches the first
and third queries, not the second. Its Lakota name is `Wazíbló`; its English
name is `Pine Ridge`. One [`$exists` call](exists.md) requires a single row.

The final query finds the town inside a spherical polygon despite the typo.
The fuzzy witness is `Pine Ridge`; the Lakota label is a separate requirement
on the same feature. Without `tags.place:town`, the historical South Dakota
snapshot also returns two areas. Hits show labels from the original tags.

Completed v1 indexes retain the original searches. They reject `names:$exists`
rather than reporting zero matches. Rebuild into a new directory to add rows;
neither resume nor merge changes the declaration. Use the original binaries
to continue an existing seal. The checkpoint format remains
`riffle.named-places/1:`; v2 adds a `rows` block beside `spatial` and binds
the schema digest in the merge profile without changing its source probes.

## Fuzzy membership and ranking

Use `label:$fuzzy("Riversdie Park")`, not `name:$fuzzy(...)`: a registered
family includes aliases; `name` is primary text only. For example
`label:"Wazíbló"` finds Pine Ridge; `name:"Wazíbló"` does not. A single
quoted argument is required. No query-supplied edits, prefix mode or caps.
The simple tokenizer accepts 1–32 query tokens, each at most 255 UTF-8 bytes
before lowercasing. Tokens of 1–2, 3–5 and 6+ characters permit 0, 1 and 2
edits respectively, including adjacent transpositions (Damerau OSA).

Each document scope (root or `$query`, not parentheses) permits one
standalone or required positive call. Use explicit `AND`. Optional siblings
on its path, negating or boosting the call or an enclosing group, duplicates
and field-group ownership are unsupported. Exact disjunctions as required
siblings, exact exclusions and positive or negative joins remain legal.
Validation precedes simplification. A malformed extension is fatal even
under exclusion; lenient diagnostics do not make a partial query executable.

`--max-candidates` (default 10,000) applies independently to each scope's
**live posting candidates**, across all segments after the same-scope
filter, joins and exclusions. It limits stored-label verification, not
term expansion, join probes or total memory. Equality passes; overflow in
any scope fails the whole search, never just that Boolean branch.
One stored alias under one analyzer (canonical or ASCII-folded) must
witness all query tokens. A candidate need not pass verification.

The following counts are for the historical South Dakota snapshot only:

* The doubly misspelled query above needs 45 inner candidates even though
  only two river ways witness the park. Bound 44 fails. With an exact
  river name, bound 1 suffices for the joined outer park.
* `shape:line AND label:$fuzzy("Interstate Highway")` has 33 candidates but
  no verified hits. Words split between Purple Heart Memorial Highway and
  Interstate 90 do not count. A 1km park join to those lines gives zero,
  its negative gives 660, and both fail at bound 32.

Inner scopes supply unordered verified membership, never top-k. Only the
root may order fuzzy hits by edits, canonical before folded, extra tokens,
label length, lowercase label, then stable source ID. `--limit` truncates
that final ordering, not the population. `--max-results` separately bounds
ordinary root retrieval (default 10,000); `--count` bypasses retrieval only.
The older `--fuzzy` option still works for typed outer ranking but cannot be
combined with a parsed root fuzzy call.

For Rust callers, register the tokenizers on the index and call
`QueryParser::register_fuzzy(fields, max_candidates)` with explicit posting,
stored label and identity fields. Tantivy's ordinary `set_field_fuzzy`
setting does not register a label family. Use `parse_plan` (or
`build_plan_from_user_input_ast`) for `QueryPlan::Fuzzy(plan)` and
`plan.search(&searcher, limit)` for ranked hits. `parse_query` and
`QueryPlan::into_query` expose only membership: use an unscored collector
such as Count or DocSetCollector. A scored or searcher-less fuzzy weight
is an error. Ordinary roots with fuzzy inner joins retain ordinary scores.
Use `set_scope_filter` for an exact application predicate in **every**
scope; wrapping the compiled query afterward cannot constrain inner
populations or their candidate counts.

## Replay and provenance

The South Dakota PBF dated 2025-10-10T20:20:41Z (SHA-256
`f108a6f65c5162016e58c10e494f990753a4e53ad00442facbeb86d9df5272e5`)
produced 1,225,614 documents from 1,227,914 tagged objects. Exceptions:
2,173 non-area relations, 119 incomplete member ways (including the state
boundary relation), one nested area and seven missing polygons. The six
errors reported by Osmium alone are **not** an omission count. The build
above produced 26 segments, compacted to 7, 2, then 1.

```sh
python3 -B crates/named-places/tests/quickstart.py  # no download, tools or statewide build
python3 -B crates/named-places/tests/geofabrik.py
cargo test --locked --test named_places
# Build and test both programs as a single package, including recovery tests.
cargo test --locked -p named-places
# Optional; historical digest only. Makes a disposable copy beside the index.
RIFFLE_SD_INDEX="$out/index" cargo test --locked --release --test named_places \
    statewide -- --ignored
# Optional; reads an already sealed and compacted historical Michigan index.
RIFFLE_MI_INDEX="$mi/index" cargo test --locked --release --test named_places \
    michigan_profile -- --ignored
```

[The replay](../crates/named-places/tests/fixtures/riverside.jsonl) is five records from this
extract, with framing added by the test: Pine Ridge, two parks and the two
James River ways. It is not the corpus. The composition and historical
scale tests keep their own [copy](../tests/fixtures/riverside.jsonl). Data © [OpenStreetMap
contributors](https://www.openstreetmap.org/copyright), ODbL, via Geofabrik.
