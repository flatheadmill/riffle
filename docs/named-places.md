# Named places quickstart

This example builds a persistent Riffle index from the public OpenStreetMap
extracts published by [Geofabrik](https://download.geofabrik.de/). It keeps
stable OSM object identities, creates bounded immutable segments, compacts them
deliberately, and combines bounded fuzzy name matching with an exact spherical
spatial predicate.

The data is © OpenStreetMap contributors and is available under the Open
Database License. Geofabrik's download service supplies the regional extract.
Do not check the downloaded PBF, generated GeoJSON, or index directory into
Git.

South Dakota is a convenient first run: the source download is small while its
city, town, and village features exercise points, lines, and polygons.

```sh
mkdir -p build/named-places
curl -L \
  https://download.geofabrik.de/north-america/us/south-dakota-latest.osm.pbf \
  -o build/named-places/south-dakota.osm.pbf

scripts/geofabrik_places.sh \
  build/named-places/south-dakota.osm.pbf \
  build/named-places/south-dakota.geojson \
  https://download.geofabrik.de/north-america/us/south-dakota-latest.osm.pbf
```

The script selects `place=city`, `place=town`, and `place=village`. Osmium also
retains the referenced objects required to construct their geometries. Export
uses `type_id`, producing stable identities such as `n30049581`. The adjacent
`south-dakota.geojson.source.json` records the source URL and digest, output
digest, filter, and PBF metadata so a run can be identified even though the
`latest` download changes over time.

Build with a deliberately small batch to demonstrate multiple immutable
segments:

```sh
cargo run --release --bin named-places -- build \
  --input build/named-places/south-dakota.geojson \
  --dir build/named-places/index \
  --dataset geofabrik-south-dakota \
  --batch-size 100
```

Compact those segments through Riffle's existing deliberate merge tool:

```sh
cargo run --release --bin merge -- \
  --dir build/named-places/index \
  --target 1 \
  --segments 4
```

Search for a misspelled Pine Ridge within a rectangle that excludes the rest of
the state:

```sh
cargo run --release --bin named-places -- search \
  --dir build/named-places/index \
  --name 'Pine Rigde' \
  --bbox -103 42.7 -102 43.3
```

The first output record reports the complete spatially eligible fuzzy candidate
count. Each following record includes the stable source and dataset identities,
edit distance, stored properties, and stored source geometry. If the eligible
candidate population exceeds `--max-candidates`, Riffle refuses the query
instead of ranking an arbitrary prefix.

The command currently embodies application pressure inside the Riffle package:
schema construction, document admission, writer control, collection, and stored
document decoding still name Tantivy internally. Completing this example will
show which of those mechanics belongs in Riffle's reusable application boundary;
the CLI itself already exposes only the focused build and search operations.
