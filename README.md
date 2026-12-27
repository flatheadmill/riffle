# Riffle

Riffle supplies spatial indexing, queries and joins through Tantivy's segment
plugin and query interfaces.

## Named places quickstart

Which Riverside Park is within 200 feet of the James River, even if you
misspell both names? Start with a local [South Dakota OSM
extract](https://download.geofabrik.de/north-america/us/south-dakota-latest.osm.pbf),
Python 3.11+, osmium-tool and Rust with Cargo. From this checkout, choose a
**new directory outside Git**:

```sh
python3 crates/named-places/scripts/quickstart.py "$HOME/Downloads/south-dakota-latest.osm.pbf" "$HOME/riffle-sd"
```

This builds the release binaries, converts the snapshot, indexes it in bounded
batches and checks searches before and after compaction. Copy the printed
search commands to explore the result. The download changes over time; the
South Dakota answer key applies only to the retained 2025 snapshot. See
[named places: quickstart, disk use and recovery](docs/named-places.md#quickstart).

In a separate [United States build](docs/named-places.md#united-states-result)
with 191,930,881 documents, merging 3,900 segments into one preserved all
twelve search replies byte for byte.

## Repeated rows

New Named Places indexes support
`names:$exists(language:lkt AND value:"Wazíbló")`. The language and exact
value must come from **one row**. Two `$exists` calls can match different
rows. [Combine a language filter with a fuzzy name and a spherical
polygon](docs/named-places.md#repeated-names).
See [exact same-row membership](docs/exists.md) for the typed API and
combined Raddle/S2 fixture. The quickstart's `tags` field is ordinary JSON.
The separate [South Dakota scale experiment](docs/raddle-scale.md) indexes
all 2,531,010 properties as Raddle rows and measures validation, group open,
row matching and mixed queries before and after compaction. See
[reader-owned Raddle bundles](docs/validated-bundle.md) for the retained
index comparison and the cost of reloading readers. The [spatial reader
comparison](docs/retained-sphere.md) separates capturing the three files
from reusing their field directories.

## Dependencies

The current dependencies use fixed Git revisions. Tantivy and `tantivy-common`
come from the same revision; `tantivy-spatial` comes from a separate revision of
the same repository. Use `Cargo.lock` and `cargo build --locked` to retain the
resolved dependency graph.

Applications that depend on Riffle must add this temporary patch to their own
workspace root `Cargo.toml`:

```toml
[patch.crates-io]
tantivy-common = { git = "https://github.com/flatheadmill/tantivy.git", rev = "a6a086c8cc703fecdee09d4c480a5a734c77e96c" }
```

Cargo ignores patches in dependencies. This patch makes the spatial crate use
the same common types as Tantivy and Riffle. An application that also depends on
Tantivy directly must use the same URL and revision shown above. Matching only
the package version does not preserve Rust type identity across sources.

The spatial and opaque index helpers register only the spatial plugin.
For a combined index, pass [one application-owned plugin
factory](docs/exists.md#one-plugin-declaration-per-index) to
`create_index_with_plugins` and `open_index_with_plugins`. The spatial
query and join interfaces are in `riffle::query`.

To search independently built candidates together, see [composing closed
indexes](docs/composition.md) for byte-preserving imports, rewriting merges,
validation and reader lifetimes during collection.
