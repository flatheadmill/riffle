#!/bin/sh
set -eu

if [ "$#" -ne 3 ]; then
    echo "usage: $0 SOURCE.osm.pbf OUTPUT.geojson SOURCE_URL" >&2
    exit 64
fi

source_pbf=$1
output=$2
source_url=$3

for command in osmium python3 shasum; do
    command -v "$command" >/dev/null 2>&1 || {
        echo "required command not found: $command" >&2
        exit 69
    }
done
if [ ! -f "$source_pbf" ]; then
    echo "source does not exist: $source_pbf" >&2
    exit 66
fi
if [ -e "$output" ] || [ -e "$output.source.json" ]; then
    echo "output already exists: $output" >&2
    exit 73
fi

temporary=$(mktemp -d "${TMPDIR:-/tmp}/riffle-geofabrik.XXXXXX")
trap 'rm -rf "$temporary"' EXIT HUP INT TERM

osmium tags-filter "$source_pbf" \
    nwr/place=city nwr/place=town nwr/place=village \
    -o "$temporary/places.osm.pbf"
osmium export -u type_id "$temporary/places.osm.pbf" \
    -o "$temporary/places.geojson"
osmium fileinfo -j "$source_pbf" > "$temporary/fileinfo.json"

source_sha=$(shasum -a 256 "$source_pbf" | awk '{print $1}')
output_sha=$(shasum -a 256 "$temporary/places.geojson" | awk '{print $1}')
python3 - "$source_pbf" "$source_url" "$source_sha" "$output_sha" \
    "$temporary/fileinfo.json" "$temporary/source.json" <<'PY'
import json
import os
import sys

source, url, source_sha, output_sha, fileinfo_path, destination = sys.argv[1:]
with open(fileinfo_path, encoding="utf-8") as stream:
    fileinfo = json.load(stream)
record = {
    "version": 1,
    "source_file": os.path.basename(source),
    "source_url": url,
    "source_sha256": source_sha,
    "output_sha256": output_sha,
    "filter": [
        "nwr/place=city",
        "nwr/place=town",
        "nwr/place=village",
    ],
    "export_unique_id": "type_id",
    "fileinfo": fileinfo,
}
with open(destination, "w", encoding="utf-8") as stream:
    json.dump(record, stream, indent=2, sort_keys=True)
    stream.write("\n")
PY

mv "$temporary/places.geojson" "$output"
mv "$temporary/source.json" "$output.source.json"
printf '%s\n' "wrote $output" "wrote $output.source.json"
