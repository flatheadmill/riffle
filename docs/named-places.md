# Named places: a South Dakota corpus

Which Riverside Park is within 200 feet of the James River? The example now
indexes the **whole tagged geometric population** of a sorted OSM snapshot.
Names, parks, rivers and towns are search predicates, not conversion filters.
This replaces the old city/town/village FeatureCollection and `--name --bbox`
example. Old indexes need rebuilding.

## Build

Use Python 3.11+ (standard library), osmium-tool (tested with 1.19.1,
libosmium 2.23.1) and the locked Rust dependencies. Keep the extract, working
space and index outside Git. Both destinations must be new directories. For a
different snapshot, substitute another [Geofabrik
extract](https://download.geofabrik.de/north-america/us/south-dakota.html);
a moving `latest` URL does not reproduce the results below.

```sh
pbf="$HOME/code/geofabrik/south-dakota-251010.osm.pbf"
out="$HOME/code/keep/projects/riffle/corpus/south-dakota-251010"
cargo build --locked --release --bin named-places --bin merge
python3 scripts/geofabrik.py "$pbf" "$out/corpus"
target/release/named-places build --input "$out/corpus" --dir "$out/index" \
    --batch-size 50000 --batch-bytes 33554432
```

## Query, compact, repeat

Each search reopens the index. The first JSON line reports candidate and
returned counts; subsequent lines contain the stored hits. Use `--count`
for a parsed query without fetching documents. The following are ordinary
Riffle queries, including inside `$query`. Single quotes protect the dollar
signs and preserve backslashes.

```sh
places() { target/release/named-places search --dir "$out/index" "$@"; }

places --query 'shape:polygon AND tags.leisure:park AND name:"Riverside Park" AND geometry:$within(200ft, $query(shape:line AND tags.waterway:river AND name:"James River"))'

places --query 'shape:polygon AND tags.leisure:park AND geometry:$within(200ft, $query(shape:line AND tags.waterway:river AND name:"James River"))' \
    --fuzzy 'Riversdie Park' --max-candidates 1

places --query 'shape:point AND tags.place:town AND geometry:$within(1km, $query(shape:line AND tags.highway:motorway AND route_ref:"I 90"))'

places --query 'tags.gnis\:feature_id:"1257409"'
places --query 'tags.place:town AND geometry:$intersects(-103 42.7, -102 42.7, -102 43.3, -103 43.3)' \
    --fuzzy 'Pine Rigde'

target/release/merge --dir "$out/index" --target 1 --segments 4 --threads 1
# Repeat the searches above, comparing complete hits, not internal addresses.
```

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
  `area=yes/no` wins. See [the complete table](../scripts/geofabrik.py):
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
  digest. A single record exceeding the byte limit fails. `batches.jsonl`
  records commit boundaries; `corpus-ingest.json` records completion and
  **initial** segments. A failed build is not searchable through this CLI.

## Query fields

`tags` is one raw-tokenized, indexed and stored JSON object. Values are
strings even for dates, booleans and numbers. Escape literal dots as in
`tags.x\.y:"Case"`. Use exact predicates, not fast-field existence queries.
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

`--fuzzy` is the typed outer-label operation, not yet a `$fuzzy` grammar
clause. It intersects the parsed query with lowercase or ASCII-folded
token matches. Tokens of length 1–2, 3–5 and 6+ allow 0, 1 and 2 edits
respectively, including adjacent swaps. The candidate bound (default
10,000) precedes fetching, ranking and `--limit`. It includes possible
cross-alias matches; one label must independently witness all tokens to
be returned. Stable source ID breaks ties, never segment address.

## Replay and provenance

The 2025-10-10T20:20:41Z PBF (SHA-256
`f108a6f65c5162016e58c10e494f990753a4e53ad00442facbeb86d9df5272e5`)
produced 1,225,614 documents from 1,227,914 tagged objects. Exceptions:
2,173 non-area relations, 119 incomplete member ways (including the state
boundary relation), one nested area and seven missing polygons. The six
errors reported by Osmium alone are **not** an omission count. The build
above produced 26 segments, compacted to 7, 2, then 1.

```sh
python3 -B tests/geofabrik.py
cargo test --locked --test named_places
# Optional; makes a disposable copy beside the index.
RIFFLE_SD_INDEX="$out/index" cargo test --locked --release --test named_places \
    statewide_witness_deletion -- --ignored
```

[The replay](../tests/fixtures/riverside.jsonl) is five records from this
extract, with framing added by the test: Pine Ridge, two parks and the two
James River ways. It is not the corpus. Data © [OpenStreetMap
contributors](https://www.openstreetmap.org/copyright), ODbL, via Geofabrik.
