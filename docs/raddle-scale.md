# South Dakota: the cost of opening a repeated group

The timings here describe the `2540963` baseline. Registered segment
readers now validate Raddle during construction. See the [retained bundle
comparison](validated-bundle.md) to measure that change without rebuilding.

This is a replay of the **historical** `south-dakota-251010` conversion, not
a recipe for a moving download. It uses all 1,225,614 features, not a sample.
Source: © OpenStreetMap contributors (ODbL), via Geofabrik. See
[named places](named-places.md) for conversion and attribution.

## Reproduce

Run the feature-enabled tests without the historical data:

```sh
cargo test --locked --offline --workspace --features raddle-scale
```

Use an existing local conversion of that snapshot and a fresh experiment
directory **outside** the conversion. Allow space for both segment layouts
at once (at least 2 GB free for this run).

The standalone `raddle-scale` binary replaces the former `named-places
raddle-scale` subcommand. It freezes the strict document projection and
label rules from `6971590`, not the engine. Replay uses the current
tokenizers, readers and query code. The historical profile stores the map
as `properties` **without** JSON postings and indexes `tags` as a Raddle
group with two string fields, one row per property. The ordinary quickstart
still uses indexed JSON `tags` and has no scale subcommand.

```sh
set -e
cargo build --release --locked --offline --features raddle-scale --bin raddle-scale
# Set INPUT to the directory containing manifest.json and features.geojsonseq.
# Set RUN to an absent path whose parent exists.
for phase in build before merge after replay; do
    target/release/raddle-scale "$phase" --input "$INPUT" --dir "$RUN"
done
```

Run each command separately, with no competing readers or writers. Use
the original build executable for `before`, `merge` and `after`. Only
`replay` and [`compare`](validated-bundle.md#reproduce) can use a new
executable on a completed run. This is a one-shot experiment:
preserve a failed run and restart in a fresh directory, not a partial resume.
Do not use the spatial-only merge command on this profile.

* **Build** checks the manifest and framed stream SHA-256, census, admission
  limits and source oracles before allocating the index. It rechecks each
  batch while feeding a single 128,000,000-byte writer with automatic merges
  disabled. Each commit covers at most 50,000 features and 32 MiB of framed
  input. The EOF payload binds the source scan, batch ranges, hashes and
  declaration. `receipt.json` records the original metadata digest, executable,
  and physical segment populations per logical batch. The counts need not
  be equal: writer memory pressure can flush extra segments.
* **Before** and **after** validate and query in fresh processes. Only the
  Tantivy files live under `index/`. Sidecars `before.json`, `merge.json` and
  `after.json` each name the preceding file's digest. Each layout uses the
  same plugin order for timed queries and checks the answers again with the
  order reversed.
* **Merge** rewrites every segment in one operation, checks explicit GC for
  failures and checks every retired file against disk and the managed list.
  It does not issue a trailing commit that could clear the payload.
* **Replay** repeats the source scan, checks the evidence chain and compacted
  inventory, and requires both saved layouts to have exactly the same query
  names and answers as the fresh run.
  Save the reported `after.json` digest independently. A new build has new
  segment IDs and timings; compare with the anchor below only when replaying
  that particular run. The chain cannot authenticate its own last file.

## What changes the answer

The map scan finds 830 parents with `amenity=school` and 839 with an
`amenity` key plus a `school` value anywhere. Search must reproduce both
sets of stable IDs and their exact nine-parent difference.
All 1,155 key counts are also verified by projecting typed key matches with
one group open per segment. For the large `power=pole` set the comparison
uses the SHA-256 of sorted stable IDs, each followed by LF, rather than
repeating 567,863 IDs in JSON. The original Riverside/James River mixed query
still checks `osm:w570064954` and its exact stored source geometry.

The new inner population is 676 line features matching:

```text
shape:line AND tags:$exists(key:highway AND value:motorway) AND route_ref:"I 90"
```

The oracle reads source maps, splits `ref` on semicolons, and measures
source points and ring/line edges against those ways. It uses a local
equirectangular projection at each path's latitude with a 6,371 km radius,
not the Sphere index. It checks both vertex-to-edge directions and proper
crossings. This is a near-threshold check of this snapshot, not a general
polygon distance implementation. Only distances under 2.5 km are needed;
millimetres in the receipt are rounded estimates, not a precision claim.

* Within 450 m, the single school row finds 10; separate scopes find 12.
  The extra two are `osm:w172454823` and `osm:w247163397`. The farthest
  inside and nearest outside are approximately 395 m and 497 m.
* For `Elementray`, the oracle uses the frozen `labels()` to select source
  labels. A separate ASCII single-token edit calculation finds 155 parents.
  The run checks the entire statewide fuzzy ID set. Within 640 m there are
  13: six with `amenity=school`, seven without. Five of the seven have
  `building=school`. The corresponding cut lies between approximately 586 m
  and 706 m.

The 450 m queries and Riverside are executable text. The four 640 m controls
use a typed `SpatialExecutor` with the verified fuzzy/row predicate as the
outer query and the motorway predicate as the inner query. Root fuzzy text
alone does **not** restrict the spatial outer population; with only a negative
row predicate or no row predicate the text join would walk the whole state.
The controls establish membership, not elapsed time for those text forms.
The fuzzy candidate cap is 10,000. No query hit the cap or used top-k
truncation.

## Full run, December 26, 2026

The 495,049,504-byte stream produced 2,531,010 rows. The 1,155 distinct keys
and 100,278 distinct values occupied 19,467,438 and 19,591,161 raw UTF-8
bytes respectively, counting all occurrences. The largest parent had 47
rows. Maximum encoded size was 2,611 of 262,144 bytes and maximum decoded
admission cost was 14,620 of 524,288. Even after compaction the largest
of the parent, row, term and posting counts was 5,062,020 postings, leaving
4,289,905,275 below `u32::MAX`. Of 640,035 parents with `power`, 567,863
matched the exact pole pair.

| Phase | Wall seconds | Peak RSS in bytes |
| --- | ---: | ---: |
| Source preflight | 3.481 | 37,421,056 |
| Ingest through writer shutdown and sync | 43.970 | 746,160,128 |
| Single merge, including source group validation and collection of retired files | 8.415 | 811,663,360 |

RSS is the macOS process high-water mark, not a heap measurement or a writer
budget. The preflight value is the reading just before ingest. The ingest
and merge peaks were already reached before their respective final
validations. Here the 26 batches produced 26 segments. The merge retired
all 364 components; explicit GC took 0.057 ms, with zero further deletions
and zero failures. The compacted segment has 14 components.

### File lengths in bytes

| Component | 26 segments | 1 segment |
| --- | ---: | ---: |
| Raddle, total | 128,181,688 | 125,517,235 |
| `rcol` | 84,628,029 | 84,617,303 |
| `rowp` | 10,128,554 | 10,124,214 |
| `rpar` | 4,907,081 | 4,902,634 |
| `rpost` | 20,252,805 | 20,248,261 |
| `rterm` | 8,265,219 | 5,624,823 |
| Sphere, total | 407,786,509 | 495,087,251 |
| `cells` | 148,953,700 | 213,765,405 |
| `docids` | 15,499,547 | 37,992,505 |
| `edges` | 243,333,262 | 243,329,341 |
| Built-ins, total | 218,750,564 | 219,202,628 |
| `fast` | 3,774 | 146 |
| `fieldnorm` | 19,615,654 | 19,610,048 |
| `idx` | 18,411,699 | 20,466,965 |
| `pos` | 4,840 | 195 |
| `store` | 161,420,876 | 161,421,886 |
| `term` | 19,293,721 | 17,703,388 |
| Metadata and locks | 23,203 | 5,981 |
| **Total** | **754,741,964** | **839,813,095** |

The Raddle bundle shrank. Growth in Sphere's `cells` and `docids` more
than offset that saving. This is not a size or ingest comparison against
the quickstart: that profile also has JSON postings.

### Warm measurements

A full validation primes the files before a second, timed validation.
Index open (including receipt checks and searcher creation) and a separate
checksum pass each run once. After the all-key audit and a priming group
pass, we time group construction separately from two indexed equalities,
row intersection and projection on that open reader. Group figures are
medians of three sums across all segments.

| Operation (ms) | 26 segments | 1 segment |
| --- | ---: | ---: |
| Complete validation, including checksums | 216.351 | 218.682 |
| Index and searcher open | 3.147 | 0.671 |
| Checksums alone | 106.901 | 114.273 |
| `GroupReader::open` | 90.097 | 107.159 |
| Already-open school match | 0.143 | 0.082 |
| Already-open pole match | 3.401 | 3.400 |

Each query is primed by verifying all IDs (by a count for poles, whose
IDs are checked separately). We time three `searcher.search` calls with
`Count`, including weight creation, scoring and lazy opens but not parsing
or fetching stored documents. The group-open counter is process-wide. Its
deltas are exact per query here because the measurement phases run searches
on a single thread with no concurrent opens. Both layouts time Raddle first
in plugin registration order.
Columns are independent medians; timings from different passes are not
additive.

| Query | Hits | 26 segments: ms / opens | 1 segment: ms / opens |
| --- | ---: | ---: | ---: |
| School, same row | 830 | 91.693 / 26 | 105.903 / 1 |
| School, separate scopes | 839 | 184.066 / 52 | 209.777 / 2 |
| Separate excluding same | 9 | 283.957 / 69 | 315.124 / 3 |
| Pole, same row | 567,863 | 97.550 / 26 | 110.826 / 1 |
| Riverside text | 1 | 2,031.543 / 30 | 296.881 / 2 |
| I-90, same row, 450 m text | 10 | 2,004.084 / 63 | 375.131 / 3 |
| I-90, separate, 450 m text | 12 | 2,197.837 / 115 | 594.015 / 5 |
| Typed fuzzy + amenity, 640 m | 6 | 366.121 / 27 | 228.960 / 2 |
| Typed fuzzy + building, 640 m | 5 | 249.973 / 27 | 220.382 / 2 |
| Typed fuzzy without amenity row, 640 m | 7 | 261.433 / 27 | 222.050 / 2 |
| Typed fuzzy alone, 640 m | 13 | 444.742 / 11 | 137.673 / 1 |

| Text join CPU (ms) | 26 segments: user / system | 1 segment: user / system |
| --- | ---: | ---: |
| Riverside | 614.229 / 1,366.945 | 269.900 / 18.738 |
| I-90, same row, 450 m | 705.191 / 1,250.432 | 341.022 / 23.538 |
| I-90, separate, 450 m | 870.480 / 1,276.799 | 543.053 / 34.108 |

In the text joins the planner copies each required outer `$exists` into the
spatial join and keeps it in the enclosing Boolean query. The two evaluations
explain the compacted I-90 counts: two outer opens plus one inner for the
same-row case, four outer plus one inner for separate scopes. Retaining a
validated bundle would avoid repeat validation, not duplicate evaluation.

The drop in system time is consistent with fewer spatial mappings. This
experiment does not isolate their cost. Two layouts are not a scaling curve,
and two indexed strings say nothing about numeric children or range scans.

### Decision

The test was whether opening the group takes more than half the warm
compacted time for one `$exists`. It does, even for the pole posting list.
Opening and validating the five-file, 125.5 MB bundle appears to account for
essentially the entire compacted school `$exists` query. The independent
medians are not additive: a separately timed open can slightly exceed the
query that includes it. This is a warm baseline, not a cold-cache estimate.

The smallest follow-up to test is retaining one validated immutable bundle
and its file slices for the lifetime of a segment reader. Keep live-document
filtering per scorer, never cache by segment UUID alone, and repeat these
measurements before touching the file format. This run changes neither
reader lifetime nor planning.

### Retained run identifiers (SHA-256)

* Manifest: `4da9bd55b24269ef3d049f654e47e7857b76503d0a207dd34aae756c0c2e8242`
* Stream: `fa99b9ea46bd10bd4e6ca8d544b6175c194a176ecee57dc626467ed3f2242df9`
* Measured executable: `df63452959598a93b7743cef53433f6ed64c5313c2f0aed22508f14e39ffa4db`
* Sorted pole IDs: `c282663647c8d44a81cdd6d90c4e96dd1073376f535183cca5a27b9ae88d24fc`
* `after.json`: `1b5a94d96ee739cac771752bb6b77228478637803b39e07fb47d0c0d5ab8f8aa`
