# Composing closed indexes

Use `riffle::composition` when independent candidates must be searched together.
Build the candidates with the same schema, index settings and
[plugin declaration](exists.md#one-plugin-declaration-per-index). For example,
with the `plugins` factory from that example and two closed indexes:

```rust
use riffle::composition::{compose, validate, Layout};
use tantivy::IndexSettings;

let sources = [parks, rivers];
let settings = IndexSettings::default(); // or the exact settings used to build
compose(&sources, &joined, &schema, &settings, plugins, Layout::Direct)?;
let index = riffle::open_index_with_plugins(&joined, plugins)?;

// Independent one-segment control from the original candidates.
compose(&sources, &compact, &schema, &settings, plugins, Layout::Rewrite)?;
validate(&compact, plugins)?; // also available separately for closed candidates
```

The factory may be called multiple times. Registration order may vary, but the
persisted custom extension sets must agree. The application still registers
its tokenizers on each index before indexing or querying. Composition doesn't
deduplicate documents or check application identities.

* **Direct** keeps every segment UUID and every component byte. It reads one
  complete file at a time, including the footer, and uses the destination's
  managed `atomic_write`. After copying, it schedules destination-owned segment
  metadata and commits once with automatic merges disabled. A delete opstamp
  is local to its original index: importing one can skip a later delete. Even
  a zero-count delete record prevents direct import.
* **Rewrite** uses Tantivy's `merge_indices` on the sources themselves. It
  rewrites their live documents to one new segment (fewer than 2³¹ documents).
  Use this first on a candidate with deletes, then import the result directly.

Both require unique segment UUIDs, at least one live document per source, and
writable lock files. Keep closed candidates writable: Tantivy may create a
missing lock file even on validation. Each source writer lock stays held
from before open until the operation finishes. No source writer is created.

Put the destination in an existing directory outside the inputs and
reserve its name exclusively.
Riffle checks absence before work and again before rename, not atomically
against competing creators. It allocates nothing there until all inputs pass.
It syncs and reopens a private sibling, checks the full inventory, layout and
live count, then renames it. On build failure the error names the retained
sibling. This is not generation management or a crash-recovery protocol.

## What validation proves

`validate` accepts a structurally valid empty index; `compose` does not.
Both take the same nonblocking writer lock. Use a dedicated directory
with no retired files or application sidecars. The managed set must be
exactly `meta.json` and all active built-in and persisted custom components,
including real delete bitsets. On disk only `.managed.json` and Tantivy's
two lock files are allowed in addition. Missing, unmanaged, damaged and
unexpected files are separate failures. Tantivy's `Index::validate_checksum`
alone can miss an active file omitted from the managed set.

Every component must be a regular file with a compatible footer and a valid
checksum. That is not a format check. In addition to segment and store
readers, Riffle requires the registered spatial and Raddle readers where
declared. A Raddle file copied under another segment's UUID passes its
checksum but fails reader construction. Spatial construction checks member
presence and layouts, not every cell or edge. There is no generic parser
for other application plugins.

Merge runs collection before `merge().wait()` returns. Registered
[Raddle](validated-bundle.md) and [spatial](retained-sphere.md) readers
capture all eight custom components between them. An old Searcher can run
its **first** row query, spatial predicate and mixed join after the source
paths have disappeared. The tests check this in RAM and on disk. A separate,
unregistered disk reader fails to open the retired spatial paths.

**Quiesce unregistered readers and readers with legacy plugins** before
retiring files they still open by name. A directory's weak mmap cache can
mask a missing file; postponing explicit GC alone is not sufficient.

## Cross-candidate replay

```sh
cargo test --locked --offline --test composition -- --nocapture
```

The checked-in [South Dakota witnesses](named-places.md) are OpenStreetMap
data © OpenStreetMap contributors (ODbL), via Geofabrik. Two park polygons
carry seven tag rows. Two river ways carry valid zero-row groups. Neither
index alone answers:

```text
tags:$exists(key:leisure AND value:park) AND
label:$fuzzy("Riversdie Park") AND
geometry:$within(200ft, $query(label:$fuzzy("Jmaes River")))
```

With a bound of two, both layouts return `osm:w570064954`. A bound of one
refuses the two inner candidates. The exact reverse join finds
`osm:w219666055` and `osm:w324923313` at 200 ft, just `osm:w324923313` at
90 ft, and neither at 80 ft. The test renames the originals and opens each
output in a fresh process with the plugin order reversed. It checks source
IDs and stored geometry, not segment ordinals or document addresses.

The printed validation time includes a standalone full pass. The separate
per-segment samples time just one additional `GroupReader::open` each, not
query execution or bundle validation. Each row scorer borrows the retained
structure with its own snapshot and row domain. Four parents cannot
establish statewide validation cost, repeated query cost, memory or merge
throughput.
