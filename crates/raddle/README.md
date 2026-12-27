# Raddle

Raddle preserves observations inside one repeated group and projects matching
observations back to Tantivy parent documents. It is a leaf library in Riffle's
workspace, using Tantivy's pinned public pluggable interface.

```rust
use std::sync::Arc;
use raddle::{Child, Group, GroupReader, RaddlePlugin};
use tantivy::{Index, IndexWriter, TantivyDocument};
use tantivy::schema::Schema;

# fn main() -> tantivy::Result<()> {
let mut builder = Schema::builder();
Group::add_to_schema(&mut builder, "observations", [
    Child::u64(3, "year"),
    Child::string(9, "crop", true),
])?;
let schema = builder.build();
let group = Group::from_schema(&schema)?;
assert_eq!(group.field(), schema.get_field("observations")?);
let year = group.u64_field("year")?;
let crop = group.indexed_string_field("crop")?;
let plugin = RaddlePlugin::new(&schema)?; // Validate before creating the index.
let index = Index::builder().schema(schema)
    .register_plugin(Arc::new(plugin)).create_in_ram()?;

let mut row = group.row();
row.set_u64(year, 2020)?;
row.set_str(crop, "red")?;
let mut document = TantivyDocument::new();
group.attach(&mut document, [row])?;
let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
writer.add_document(document)?;
writer.commit()?;

let index_reader = index.reader()?;
let searcher = index_reader.searcher();
let reader = GroupReader::open(&searcher.segment_readers()[0])?;
let witnesses = reader.range(year, 2020..=2020)?
    .intersect(&reader.equal(crop, "red")?)?;
assert_eq!(reader.project(&witnesses)?, [0]);
# Ok(())
# }
```

The reader borrows the supplied `SegmentReader`, including its alive snapshot and
any custom alive restriction. Row matches contain observation IDs, not parent
DocIds. Intersections and projections reject a different reader instance, even
when it has the same segment ID. `not_exists` complements projected witnesses in
the live parent universe, preserving empty-group parents.

`Group::optional_from_schema` returns `None` only if the schema has no Raddle
field. A malformed declaration or a second group is an error. If a group is
present, include `RaddlePlugin::EXTENSIONS` when checking the expected set of
component names against the persisted extensions before registration.

Use `Group::field` to check a requested group name against the schema.
`string_field` accepts unindexed strings for ingestion;
`indexed_string_field` requires an indexed string for exact equality, even
before there are segments. `GroupReader::equal` still checks the handle.

Child handles carry the group-schema digest. Missing children, a present zero,
a present empty string, an empty observation and an empty parent are distinct
where the v0 model permits them. Child IDs must increase; names must be unique
and nonempty. Explicit null, multiple groups, analyzed text, scoring and a query
language are outside this API. The row transport used by `attach` is private.

`attach` checks types, duplicate children, schema ownership and admission before
changing the document. It rejects a second group attachment. Both attachment and
raw producer ingestion use a 256 KiB encoded limit and a 512 KiB decoded-cost
limit per parent. The portable cost formula is 72 bytes per observation, plus
32 times its schema child count, plus 64 per supplied scalar, plus twice the
UTF-8 string lengths. This includes an allowance for the decoded adapter and
dense cells; it is not an allocator or resident-memory limit.

Worker memory, cumulative counts and I/O can still fail after admission. Vec
capacity growth depends on earlier parents; Tantivy checks aggregate memory
after an entire input batch. `IndexWriter::run` batches therefore do not gain a
per-document memory guarantee. A malformed raw `add_custom` producer can poison
the worker. On failure, the prior commit survives: drop the failed writer and
create a fresh writer. Attachment does not make arbitrary later document edits
safe.

Registration is fixed at index creation. Reopen an index, then register its exact
original plugin set before writing, merging or garbage collection. A combined
spatial/Raddle index must start with both plugins; an existing spatial-only
index cannot gain Raddle by registration alone. Riffle's existing spatial-only
helpers retain that contract. The combined S2 test lives in Riffle's root
`tests/raddle_spatial.rs`, with no dependency from this crate back to Riffle.
Registered readers pin all five components during segment capture and validate
the bundle once before publishing the reader, outside the metadata lock.
Reader clones share it. Each `GroupReader::open` borrows that structure but
retains its own row domain and the supplied segment's alive snapshot. Merge
borrows full source bundles and uses the engine's document mapping, not a
query's live rows. A missing or incompatible registered state is an error.

Read-only decoding **without** registration remains available: each open
reads and validates the files by name. Only a registered reader can rely
on the captured files after collection. Mappings may keep storage allocated
after the corresponding paths are unlinked.

The experimental uncompressed v0 format keeps `rpar`, `rowp`, `rcol`, `rterm`
and `rpost`, the `raddle-experiment-v0` type name and the accepted schema digest.
Opening a new segment reader validates all bytes and posting/column relationships.
Reloading an index currently reconstructs every reader, even for unchanged
segments, so its cost scales with the full data. Merge replays the public
parent schedule and stores one target base per source parent; it does not
allocate a global observation
permutation. Instrumentation aggregates writer-local peaks at flush rather than
locking shared statistics on each document.

Run `cargo test --offline -p raddle` and
`cargo test --offline --test raddle_spatial` from the workspace root. The explicit
retained-data and measurement commands are recorded in Athenaeum Raddle Level
003. See `PROVENANCE.md` for the accepted source and old-executable golden files.
