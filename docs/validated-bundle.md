# One validated Raddle bundle per segment reader

On the [historical South Dakota profile](raddle-scale.md), a warm school
lookup on an existing Searcher fell from 105.903 ms to about 45 µs. The
structural check now takes place when the segment reader is constructed,
not when a scorer opens a group. Creating the reader still took 102.763 ms.
This favors reusing a Searcher, not opening a new one for each query.
For orientation, the baseline index open plus one school query was about
106.6 ms, versus about 103.3 ms after retention. Those independent warm
figures suggest little benefit for a process that opens once, queries once
and exits; the large gain belongs to repeated queries on one Searcher.

## Which state is shared?

Tantivy's custom plugin hook has two steps:

1. During normal index-reader construction, capture the plugin's files
   while the metadata lock protects segment discovery and file acquisition.
   Raddle requires all five files. The host retains their raw slices and
   gives the plugin handles to the same bytes.
2. Release the metadata lock, then finish the plugin readers **before**
   publishing the new Searcher. Raddle checks the schema, headers,
   ownership, columns, terms and postings. An invalid component fails
   construction. Use manual reload to receive the error; automatic reload
   logs the error and keeps serving the previous Searcher.

Direct segment opens, including custom alive sets and merge sources, run
both steps inline under the caller's existing lifecycle rules. The five
extensions identify one immutable state on that segment reader. Clones
share it. A fresh reader validates again, even for the same segment UUID.
There is no cross-index lookup or way for an application to supply a
different bundle to a scorer.

An opted-in plugin must capture every declared component it will later read,
or deliberately leave that component absent. A retained owner never falls
back to the directory for an omitted file. Finishing currently runs serially
across segments after capture; parallel validation is a possible later
optimization, not part of this contract.

`GroupReader::open` borrows this structure but creates a separate row
domain. Two wrappers over the same bytes cannot mix row matches. Each
scorer applies its own alive snapshot, including caller restrictions.
Merge borrows the unfiltered source bundles and follows Tantivy's document
mapping. The leaf's `merge_aux_peak` estimates new scratch space, not
resident memory; `mapped_source_bytes` counts source file bytes separately.

With registration, an unqueried old Searcher can still use Raddle after
merge and collection. Unlinking paths need not reclaim storage until
the mappings drop. Unregistered read-only decoding still opens by name
and validates on every call. A wrong or absent state for a registered
owner is an error, not an excuse to use that path. In the comparison below,
spatial components still opened by name. [Retained spatial
readers](retained-sphere.md) now protect those three files too. Each
plugin's own space accounting uses its captured files; this says nothing
about unrelated plugins or aggregate accounting.

## Reproduce

The fixture tests do not need any external data. The isolated counter test
checks concurrent scorers, a delete and append, a same-UUID copy with a
checksum-valid foreign component, a failed reload, a successful merge and
an uncached read. The composition test checks the first Raddle and spatial
queries on an old Searcher **after** file collection. An independently
opened unregistered reader supplies the by-name control.

```sh
cargo test --locked --offline -p raddle --features measure
cargo test --locked --offline --features raddle-scale \
    --test validated_bundle --test composition --test exists --test raddle_spatial
```

For a full measurement set `INPUT` to the original conversion directory and
`RUN` to the **completed** [scale experiment](raddle-scale.md#reproduce),
not its `index/` subdirectory. Use an otherwise idle machine and a new
output file outside both directories. No original binary is required.

```sh
set -eC
cargo build --release --locked --offline --features raddle-scale --bin raddle-scale
target/release/raddle-scale compare --input "$INPUT" --dir "$RUN" \
    > compare.json 2> compare.log
```

For the historical revisions measured here and in the [spatial
comparison](retained-sphere.md), build `--bin named-places` instead and
use `target/release/named-places raddle-scale compare` with the same flags.
The split changes the executable, not the archived digests.

`compare` rescans the source, validates the compacted index, checks the
receipt chain and both saved answer sets, and times only the surviving
layout. It does not rebuild, merge or rewrite the evidence. Check
`verified` and compare `after_sha256` with the independent anchor for that
run. A new measurement will have a new digest.

## Retained comparison

Riffle `ea86c77`, Tantivy `a6a086c8c`, same compacted files and IDs as the
`2540963` baseline. The new run verified 13 queries in both plugin orders,
all 1,155 key projections, the sorted pole-ID digest and the Riverside
geometry. The 26 original segments had already been collected.

Warm wall times below are medians of three searches with `Count` after
priming. They include scorer construction, not parsing or stored-ID
retrieval. Each process runs one search at a time. The process-wide counters
recorded **zero** structural validations during the key audit, group probes
and timed query suite, and zero unregistered opens. Group wrapper counts per
query did not change.

| Query | Parents | Baseline ms | Retained ms | Wrappers |
| --- | ---: | ---: | ---: | ---: |
| School, one row | 830 | 105.903 | 0.045 | 1 |
| School, separate scopes | 839 | 209.777 | 0.087 | 2 |
| Separate excluding same | 9 | 315.124 | 0.124 | 3 |
| Power pole, one row | 567,863 | 110.826 | 4.296 | 1 |
| Riverside text | 1 | 296.881 | 83.384 | 2 |
| I-90, one row, 450 m text | 10 | 375.131 | 72.864 | 3 |
| I-90, separate, 450 m text | 12 | 594.015 | 61.936 | 5 |

These are independent samples, not a claim about the relative speed of
the two joins. Text joins still evaluate required outer row filters both
inside the join and in the enclosing Boolean query. The four 640 m controls
remain typed joins, not timings of equivalent text.

The complete warm validation pass took 211.327 ms; a separate checksum pass
took 105.624 ms. Opening the index, checking the receipt and obtaining the
initial Searcher took 103.255 ms **including** 102.763 ms for manual reader
construction. An explicit reload with no changes took 93.172 ms. Each
constructed one new segment reader and performed one structural validation.
A reload currently reconstructs all searchable segments, so frequent
refreshes can still pay for scanning the whole corpus. Commits that apply
deletes also construct temporary segment readers and pay the same eager
validation for each touched segment. These construction and reload figures
are warm: the compacted reader validates the full 125.5 MB Raddle bundle, so
cold-cache construction is bounded by reading those files. The comparison
process peaked at 628,817,920 resident bytes, including source checks, ID
retrieval, mapped data and overlapping readers, not just retained state.

A separate warm group open measured 167 ns, near timer overhead. Already-open
equality, intersection and projection took 0.045 ms for schools and 3.025 ms
for poles. These measurements are independent, not additive.

Retained SHA-256 identifiers:

* Baseline `after.json`: `1b5a94d96ee739cac771752bb6b77228478637803b39e07fb47d0c0d5ab8f8aa`
* Comparison executable: `bf55288701e6a85364d6e77b71a73eaba4b3288b405b25b8cdf2f891387f0263`
* Comparison JSON: `da36776100c09d211684e6220e15917992aa76f7eab8db47d6554a7d7b7a999e`
