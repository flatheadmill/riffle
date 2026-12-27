# Spatial readers after collection

A registered Riffle reader captures `.cells`, `.edges` and `.docids` together.
Before publishing a Searcher it decodes each composite directory once and
keeps three byte handles per declared sphere or plane field. A field with no
values still needs all three members. The schema determines the surface;
edge bytes alone cannot distinguish sphere from plane.

Construction checks cell and edge footers and directory extents, and
requires a nonempty document sidecar for nonempty cells. This is not a
scan of the contents. A failed check now prevents publication even for a
text query. Failed reload leaves the previous Searcher usable. Queries
still construct lightweight slice readers and repeat footer checks.

Clones share the field map, not match sets. Merge uses the source views
with Tantivy's document mapping and alive sets. Reload, delete application
and merge pay construction costs for each new segment reader. Unregistered
read-only access still opens by name; a registered owner with missing or
incompatible state never takes this path. See [collection](composition.md)
for the lifetime of old Searchers.

## What changed on the sealed South Dakota index?

Each run used the same compacted segment (1,225,614 parents), Tantivy
`a6a086c8c` and the [retained Raddle bundle](validated-bundle.md). The
three stages were spatial opens by name (`ea86c77`), captured files with
per-access composite decoding (`8541c7f`), then the retained field map
(`6580fec`). All 13 queries matched the saved IDs or digest in both plugin
orders, including the Riverside geometry check. All 1,155 key projections
and the inventory matched. The original 26 segments were already gone.

Warm wall times in milliseconds, median of three `Count` searches after
priming. Parsing and ID verification are outside the timers. The last
column counts **composite directories decoded per search** at the capture
stage; with the map every entry was zero.

| Query | Hits | By name | Capture | Map | Capture decodes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Riverside text | 1 | 83.384 | 80.994 | 77.930 | 2,922 |
| I-90 one row, 450 m text | 10 | 72.864 | 56.925 | 55.070 | 2,493 |
| I-90 separate scopes, 450 m text | 12 | 61.936 | 56.119 | 56.924 | 2,520 |
| Amenity, 640 m typed | 6 | 18.478 | 16.648 | 15.209 | 306 |
| Building, 640 m typed | 5 | 11.790 | 10.388 | 9.797 | 147 |
| Excluded, 640 m typed | 7 | 12.228 | 11.426 | 9.753 | 165 |
| All fuzzy matches, 640 m typed | 13 | 28.916 | 25.971 | 26.033 | 468 |

Capture eliminated by-name spatial opens during search. The map eliminated
all 36,084 remaining composite decodes across verification and timed
searches on the initial Searcher. The map **did not uniformly improve
timings**: separate scopes and the last typed control were slightly slower
than capture alone. Riverside median system time fell from 5,650 to 838
to 824 µs. The join still clones its inner filter inside the probe loop.

| Warm operation | By name | Capture | Map |
| --- | ---: | ---: | ---: |
| Initial reader, ms | 102.763 | 101.957 | 102.728 |
| Unchanged reload, ms | 93.172 | 98.263 | 95.658 |
| Process peak RSS, bytes | 628,817,920 | 926,285,824 | 926,203,904 |

Each construction or reload in the last two runs captured three components,
decoded three directories and finished one spatial state. Timings include
Raddle validation. Both later runs had already reached their respective
RSS peaks before reload, with no higher reading while old and new readers
overlapped. These are cumulative process high-water marks, including source
checks, ID retrieval and mapped pages, **not** retained heap sizes or a
measurement of the incremental cost of a second reader.

## Reproduce

```sh
cargo test --locked --offline --features raddle-scale \
    --test retained_spatial --test composition
```

The isolated two-source merge includes a source with no survivors. It went
from ten composite decodes to six (source construction only), with no
by-name opens. To replay the surviving layout, follow the
[comparison instructions](validated-bundle.md#reproduce) at each revision
using fresh output paths outside the sealed run.

Retained paths relative to `keep/projects/riffle/`, with SHA-256:

* `raddle-scale/i90/south-dakota-251010/after.json`: `1b5a94d96ee739cac771752bb6b77228478637803b39e07fb47d0c0d5ab8f8aa`
* `validated-bundle/compare.json`: `da36776100c09d211684e6220e15917992aa76f7eab8db47d6554a7d7b7a999e`
* `retained-sphere/capture.json`: `e4c2eab643de9503395ba9e2bf2d0ed7f34783a20db364435604be2deb7ba9db`
* `retained-sphere/fields.json`: `423083690c56d0d6f5e74ba0aedc823771926f9d119472d5f558754f92a4ba99`
