# Exact membership from one repeated row

A feature with rows `(amenity,cafe)` and `(name,school)` has the key
`amenity` and a value `school`, but no **one row** with both. Use one
`riffle::query::ExistsPlan` for the correlated test. Riffle's `QueryParser`
resolves each `$exists` call to one such plan before opening any segments.

```text
tags:$exists(key:amenity AND value:school)
tags:$exists(key:amenity) AND tags:$exists(value:school)
```

Only the second query matches the split rows above. The field before
`$exists(` must explicitly name a Raddle group, not a JSON field or a
field group. Inside the call, write one or more indexed string equalities
separated by `AND`. Values use ordinary bare or quoted literal escapes,
then compare exactly, without tokenization or folding. Quote spaces,
keywords and operator-like values, e.g. `value:"high school"`, `value:'OR'`
or `value:"*"`. The empty string `""` is a value, not a missing child.
There is no row-level OR, negation, nesting, presence or range syntax.
Even identical calls remain separate clauses and can contribute separate
parent scores. Repeated matching rows within a call cannot.

Combine the **parents** with ordinary queries, for example
`* AND -tags:$exists(key:amenity AND value:school)`. A required call
filters the candidates counted against a sibling `$fuzzy` bound. A call
beside a spatial join filters the outer documents; put it inside `$query`
to filter the inner ones. Malformed or unresolved calls fail the entire
query, including under exclusion.

The equivalent typed queries implement Tantivy `Query`:

```rust
use riffle::query::{ExistsPlan, RowPredicate};
use tantivy::collector::DocSetCollector;
use tantivy::query::BooleanQuery;

// Given a Searcher on the combined schema below:
let key = RowPredicate::equal("key", "amenity");
let value = RowPredicate::equal("value", "school");
let same = ExistsPlan::resolve(searcher.schema(), "tags", [key.clone(), value.clone()])?;
let parents = searcher.search(&same, &DocSetCollector)?;

// Deliberately different: two scopes, two projections, then parent intersection.
let separate = BooleanQuery::intersection(vec![
    Box::new(ExistsPlan::resolve(searcher.schema(), "tags", [key])?),
    Box::new(ExistsPlan::resolve(searcher.schema(), "tags", [value])?),
]);
```

Each plan names a group and a nonempty conjunction of local children.
`RowPredicate::equal` tests exact, case-sensitive UTF-8 on an indexed
string. Unsigned ranges are available only through the typed API:
`RowPredicate::u64_range("year", 2019, 2021)` includes both endpoints.
Resolution checks the bounds before converting to u64. Empty formulas,
unknown groups or children, unindexed strings, wrong scalar types, inverted
bounds and overflow are errors, even if there are no segments. Missing is
neither zero nor an empty string. There is no implicit parent-field lookup.

Resolution binds typed handles once. The plan retains its group and
predicates for inspection and explanation. Each scorer opens one
`GroupReader` on the caller's actual segment and alive snapshot, intersects
row matches in that reader, and projects once. Only exact, sorted unique
live **parent** IDs enter the constant scorer. Multiple witnesses never
raise the score. Membership scores 1.0 before any uniform multiplier
supplied by Tantivy; the node has no boost option. A parent exclusion
belongs outside the node; parents with
empty groups or empty rows remain in the live universe. No row OR, row
negation, ranking, approximation or cutoff is implemented.

## A repeated group in a consumer declaration

For a spatial index with fuzzy labels and one group of exact strings, use
`riffle::consumer`. The declaration chooses the plugins. Child order is part
of the schema; resolve the children once from the completed declaration.

```rust
use riffle::consumer::Declaration;

let mut builder = Declaration::builder();
builder.labels("id", "label", "terms", "folded")?;
let geometry = builder.sphere("geometry")?;
builder.repeated_strings("names", &["language", "value"])?;
let declaration = builder.build()?;
let names = declaration.group().unwrap();
let language = names.child("language")?;
let value = names.child("value")?;

let mut record = declaration.record("a")?;
record.geojson(&geometry, br#"{"type":"Point","coordinates":[0,0]}"#)?;
record.label("Île Verte")?;
let mut row = names.row();
row.text(&language, "fr")?;
row.text(&value, "Île Verte")?;
record.rows(vec![row])?;
```

Attach all rows at once or skip `rows` for an empty group. Omitting a cell
is different from setting it to `""`. The row does not supply a fuzzy label:
`record.label` supplies it separately. The query
`names:$exists(language:fr AND value:"Île Verte")` requires one witness;
adding a fuzzy predicate tests the parent, not that particular row.

`consumer::inspect` checks the committed schema and extension set before
attaching plugins. Use `Inspection::select` to choose exactly one known
declaration together with its handles, then `snapshot` to open readers.
Inspection does not verify component contents.

## One plugin declaration per index

An application such as Arpent owns the plugin choice. Use the same
schema-aware factory for creation and every reopen, including maintenance.
For a schema with Sphere geometry and one Raddle group:

```rust
use std::sync::Arc;
use raddle::RaddlePlugin;
use tantivy::{schema::Schema, SegmentPlugin};

fn plugins(schema: &Schema) -> tantivy::Result<Vec<Arc<dyn SegmentPlugin>>> {
    Ok(vec![riffle::spatial_plugin(), Arc::new(RaddlePlugin::new(schema)?)])
}

let index = riffle::create_index_with_plugins(&path, schema, plugins)?;
// ... write and commit ...
drop(index);
let reopened = riffle::open_index_with_plugins(&path, plugins)?;
```

For tests, use `create_index_in_ram_with_plugins(schema, plugins)`.
Creation passes the requested schema; reopen passes the stored schema.
A factory error stops the operation. Riffle registers plugins in the
returned order. Tantivy persists custom file extensions, not plugin
implementations. Their **set** must match, regardless of order. There is
no runtime discovery. Changing that set requires a new index, even before
the first segment.

Riffle rejects a mismatch before returning a handle. This also applies to
`open_index` and `open_opaque_index`: they now refuse combined or plain
Tantivy indexes at open, not just at writer creation. Raw
`Index::open_in_dir` bypasses this check. Tantivy validates writer creation,
but reading component files does not require registration. Do not use a
raw handle for application queries or merges. Matching extension names
does not verify file formats or register custom tokenizers.

## Combined fixture

The [profile](../tests/exists_tags.rs) creates a **new disposable index** with
`source_id` (stored exact string), `geometry` (spatial Sphere), and one
Raddle group `tags` containing `Child::string(1, "key", true)` and
`Child::string(2, "value", true)`. Every source property becomes one row.
A normal OSM map can be queried directly; this is a correlation oracle,
not a proposed replacement for named-places.

The [shared declaration](../tests/common/mod.rs) exercises both creation
orders and reverses registration on reopen. The test checks stable IDs
against direct source-map lookups after append, deletion, merge and garbage
collection, including spatial intersection, both sides of a spatial join
and parent exclusion. It verifies that the merged components survive and
the retired components are gone.

Do not add Raddle to an existing spatial index or open a combined index
with Riffle's spatial-only helpers. The merge CLI uses `consumer::Maintenance`
to reopen both spatial-only and combined indexes.

```sh
cargo test --locked --offline --release --test index_identity --test exists --test exists_tags --test raddle_spatial -- --nocapture
# Optional: directory containing the historical SD features.geojsonseq.
RIFFLE_SD_CORPUS="$out/corpus" cargo test --locked --offline --release --test exists_tags -- --ignored --nocapture
cargo tree --locked --offline --workspace -i tantivy
```

The [eight features](../tests/fixtures/school-tags.jsonl) are lines
10256, 10258, 10263, 797371, 797372, 834378, 839222 and 901377 of the
[historical South Dakota conversion](named-places.md#replay-and-provenance),
with the record separator removed. Data © [OpenStreetMap contributors](https://www.openstreetmap.org/copyright),
ODbL, via Geofabrik. In particular, `osm:w172454823` has
`amenity=kindergarten` and `building=school`; `osm:w236026202` has
`amenity=library` and `operator:type=school`. Both match only the separate
scopes. Synthetic parents additionally pin a true match, split witnesses,
an empty group, an empty row and two identical matches.

The optional profile scans all 1,225,614 source records, verifies the stream
digest and selects the 1,339 with **any** property equal to `school`.
Before synthetic controls and deletion, 830 satisfy the same-row predicate;
839 satisfy the separate scopes. The tests emit the exact initial oracle
and per-stage counts. `open_ns` is one separate timed `GroupReader::open`
per segment. This now borrows the structure validated when the registered
segment reader was constructed. Structural row counts include deleted parents
until merge. Each scorer applies the supplied reader's alive snapshot, never
a cached set of parents.

## v0 boundary

The [Raddle leaf](../crates/raddle/README.md) owns row transport, schema
validation, typed handles, file validation and row operations. Riffle compares
`Group::field()` with the requested schema field and resolves equality with
`Group::indexed_string_field`. Neither check needs a segment or knowledge of
v0 custom-field metadata. Ingestion can still use `Group::string_field` for
unindexed strings, which `GroupReader::equal` rejects.
The adapter never decodes Raddle file bytes or interprets row IDs.
