"""Stream a sorted OSM snapshot and its Osmium geometries into a Riffle corpus."""

import argparse
import collections
import contextlib
import hashlib
import json
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile

# This table chooses a representation, never which subjects are interesting.
# Change the policy name when changing the reading of a source object.
POLICY = "osm-shape-v1"
AREAS = {
    "building", "building:part", "landuse", "leisure", "amenity", "shop",
    "tourism", "office", "water", "place", "boundary", "area:highway",
}
AREA_VALUES = {
    "natural": {"water", "wood", "wetland", "scrub", "grassland", "beach",
                "heath", "sand", "bare_rock", "glacier", "bay", "scree"},
    "waterway": {"riverbank", "dock", "boatyard"},
    "aeroway": {"apron", "aerodrome", "hangar", "terminal", "helipad"},
    "highway": {"services", "rest_area"},
    "railway": {"station", "platform", "turntable"},
    "power": {"plant", "substation", "generator"},
    "man_made": {"pier", "silo", "storage_tank", "water_tower", "works"},
    "public_transport": {"platform", "station"},
}
LINES = {"highway", "waterway", "railway", "barrier", "aerialway"}
LINE_VALUES = {
    "natural": {"coastline", "cliff", "ridge", "tree_row"},
    "power": {"line", "minor_line", "cable"},
    "aeroway": {"runway", "taxiway"},
    "man_made": {"pipeline", "embankment", "cutline"},
}


def way_policy(tags, closed):
    if not closed:
        return "line", "open_way"
    if tags.get("area") in ("yes", "no"):
        return ("polygon" if tags["area"] == "yes" else "line"), "area=" + tags["area"]
    area = any(v != "no" and (k in AREAS or v in AREA_VALUES.get(k, ()))
               for k, v in tags.items())
    line = any(v != "no" and ((k in LINES and v not in AREA_VALUES.get(k, ()))
                               or v in LINE_VALUES.get(k, ())) for k, v in tags.items())
    if line:
        return "line", "mixed_linear" if area else "linear_tag"
    return ("polygon", "area_tag") if area else ("line", "fallback_line")


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"),
                      sort_keys=True, allow_nan=False)


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def osmium(*args, **options):
    """Never accept a prefix produced by a failed subprocess."""
    with subprocess.Popen(["osmium", *args], stdout=subprocess.PIPE, **options) as proc:
        with proc.stdout:
            yield from proc.stdout
        if proc.wait():
            raise subprocess.CalledProcessError(proc.returncode, proc.args)


def unescape(text):
    # OPL uses delimited Unicode code points, not URL-encoded UTF-8 bytes.
    return re.sub(r"%([0-9a-fA-F]+)%", lambda m: chr(int(m[1], 16)), text)


def parse_tags(text):
    tags = {}
    for item in text.split(","):
        key, value = map(unescape, item.split("=", 1))
        if key in tags:
            raise ValueError(f"duplicate OSM tag {key!r}")
        tags[key] = value
    return tags


def relation_error(db, tags, members):
    if tags.get("type") not in ("boundary", "multipolygon"):
        return "non_area_relation", None
    for member in members.split(","):
        ref, _, role = member.partition("@")
        if ref.startswith("w"):
            row = db.execute("SELECT complete FROM ways WHERE id=?", (int(ref[1:]),)).fetchone()
            if not row or not row[0]:
                return "incomplete_member_way", ref
        elif ref.startswith("r") and role in ("", "inner", "outer"):
            return "nested_area_member", ref
    return None, None


def read_source(db, path, counts):
    # Only the current object is in Python. Keep untagged construction IDs on
    # disk too: a relation can refer to an otherwise invisible outer ring.
    db.executescript("""
        CREATE TABLE nodes(id INTEGER PRIMARY KEY);
        CREATE TABLE ways(id INTEGER PRIMARY KEY, complete INTEGER NOT NULL);
        CREATE TABLE entities(ordinal INTEGER PRIMARY KEY, entity TEXT, tags TEXT,
                              representation TEXT, decision TEXT, reason TEXT, member TEXT);
    """)
    previous = (-1, 0)
    for ordinal, line in enumerate(osmium("cat", "-f", "opl", path), 1):
        entity = line.split(b" ", 1)[0].decode("ascii")
        kind, number = entity[0], int(entity[1:])
        key = ("nwr".index(kind), number)
        if key <= previous or number <= 0:
            raise ValueError(f"expected sorted, unique, positive OSM IDs at {entity}")
        previous = key
        counts["objects"] += 1
        _, marker, fields = line.partition(b" T")
        raw_tags, _, tail = fields.rstrip(b"\n").partition(b" ")
        if not marker or not tail.startswith({"n": b"x", "w": b"N", "r": b"M"}[kind]):
            raise ValueError(f"unexpected OPL layout at {entity}")
        reason = member = None
        if kind == "n":
            db.execute("INSERT INTO nodes VALUES (?)", (number,))
        elif kind == "w":
            refs = tail.removeprefix(b"N").split(b",") if tail != b"N" else []
            member = next((ref.decode() for ref in refs
                           if not db.execute("SELECT 1 FROM nodes WHERE id=?",
                                             (int(ref[1:]),)).fetchone()), None)
            if member:
                reason = "missing_way_node"
            elif len(set(refs)) < 2:
                reason = "degenerate_way"
            db.execute("INSERT INTO ways VALUES (?,?)", (number, reason is None))
        if not raw_tags:
            counts["untagged"] += 1
            continue

        tags = parse_tags(raw_tags.decode("utf-8"))
        if kind == "n":
            representation, decision = entity, "node"
        elif kind == "w":
            closed = len(refs) > 1 and refs[0] == refs[-1]
            if not closed and tags.get("area") in ("yes", "no"):
                counts["open_area_" + tags["area"]] += 1
            shape, decision = way_policy(tags, closed)
            representation = f"a{2 * number}" if shape == "polygon" else entity
        else:
            reason, member = relation_error(db, tags, tail.decode().removeprefix("M"))
            representation, decision = f"a{2 * number + 1}", "relation"
        db.execute("INSERT INTO entities VALUES (?,?,?,?,?,?,?)",
                   (ordinal, entity, encode(tags), representation, decision, reason, member))
        counts["tagged"] += 1
    db.commit()


def read_export(db, path, destination, counts):
    # type_id alone is sufficient. Adding @type and @id would shadow real tags.
    db.execute("CREATE TABLE shapes(id TEXT PRIMARY KEY, ordinal INTEGER, feature BLOB) WITHOUT ROWID")
    with (destination / "osmium.log").open("xb") as log:
        rows = osmium("export", "-u", "type_id", "-i", "sparse_file_array",
                      "-f", "geojsonseq", "-e", "-v", path, stderr=log)
        for ordinal, line in enumerate(rows, 1):
            if not line.startswith(b"\x1e") or not line.endswith(b"\n"):
                raise ValueError(f"invalid GeoJSONSeq framing at export {ordinal}")
            record = line[1:-1]
            feature = json.loads(record)
            db.execute("INSERT INTO shapes VALUES (?,?,?)", (feature["id"], ordinal, record))
            counts["exported"] += 1
    db.commit()


def valid_geometry(geometry, shape):
    def point(p):
        return len(p) == 2 and -180 <= p[0] <= 180 and -90 <= p[1] <= 90

    def ring(points):
        return (len(points) >= 4 and points[0] == points[-1]
                and all(map(point, points)) and len(set(map(tuple, points))) >= 3)

    if not geometry:
        return False
    coords = geometry["coordinates"]
    kind = geometry["type"]
    if shape == "point":
        return kind == "Point" and point(coords)
    if shape == "line":
        return (kind == "LineString" and all(map(point, coords))
                and any(p != coords[0] for p in coords[1:]))
    return (kind == "MultiPolygon" and bool(coords)
            and all(poly and all(map(ring, poly)) for poly in coords))


def emit(db, destination, counts):
    decisions = collections.Counter()
    exceptions = collections.Counter()
    shapes = collections.Counter()
    query = """
        SELECT e.ordinal, e.entity, e.tags, e.representation, e.decision, e.reason, e.member,
               s.ordinal, s.feature
          FROM entities e LEFT JOIN shapes s ON e.representation = s.id
         ORDER BY e.ordinal
    """
    with ((destination / "features.geojsonseq").open("xb") as output,
          (destination / "exceptions.jsonl").open("xb") as rejected,
          (destination / "tag-differences.jsonl").open("xb") as differences):
        for ordinal, entity, raw, rid, decision, reason, member, position, record in db.execute(query):
            decisions[decision] += 1
            metadata = dict(entity=entity, ordinal=ordinal, decision=decision)
            shape = {"n": "point", "w": "line", "a": "polygon"}[rid[0]]
            tags = json.loads(raw)
            if record is not None:
                counts["selected_exports"] += 1
                feature = json.loads(record)
                if not reason and not valid_geometry(feature["geometry"], shape):
                    reason = "invalid_geometry"
            elif not reason:
                reason = "missing_" + shape
            if reason:
                exceptions[reason] += 1
                rejected.write((encode(dict(metadata, reason=reason, member=member, tags=tags,
                                            export_ordinal=position)) + "\n").encode())
                continue

            properties = feature.get("properties") or {}
            if properties != tags:
                if entity.startswith("r") and {**properties, "type": tags["type"]} == tags and "type" not in properties:
                    counts["relation_type_removed"] += 1
                else:
                    counts["other_tag_changes"] += 1
                    differences.write((encode(dict(metadata, source=tags, exported=properties))
                                       + "\n").encode())
            feature["properties"] = tags
            feature["source"] = dict(metadata, export_ordinal=position)
            output.write(b"\x1e" + encode(feature).encode("utf-8") + b"\n")
            shapes[shape] += 1
    counts["admitted"] = sum(shapes.values())
    counts["rejected"] = sum(exceptions.values())
    counts["unselected_exports"] = counts["exported"] - counts["selected_exports"]
    if counts["tagged"] != counts["admitted"] + counts["rejected"]:
        raise ValueError("incomplete source ledger")
    return dict(decisions=decisions, exceptions=exceptions, shapes=shapes, counts=counts)


def convert(source, destination):
    source = source.resolve(strict=True)
    info = json.loads(subprocess.check_output(["osmium", "fileinfo", "-j", source]))
    if info["header"]["with_history"]:
        raise ValueError("expected a snapshot, not OSM history")
    version = subprocess.check_output(["osmium", "--version"], text=True).splitlines()[:2]
    checksum = digest(source)
    destination.mkdir(parents=True)
    counts = collections.Counter()
    with tempfile.TemporaryDirectory(dir=destination) as work:
        with contextlib.closing(sqlite3.connect(Path(work) / "ledger.sqlite")) as db:
            db.execute("PRAGMA cache_size = -32768")
            print("Reading original tags and membership", flush=True)
            read_source(db, source, counts)
            print("Assembling geometry", flush=True)
            read_export(db, source, destination, counts)
            print("Reconciling representations", flush=True)
            report = emit(db, destination, counts)
    if digest(source) != checksum:
        raise ValueError("source changed during conversion")
    files = {name: digest(destination / name) for name in
             ("features.geojsonseq", "exceptions.jsonl", "tag-differences.jsonl", "osmium.log")}
    dataset = f"osm:{POLICY}:{checksum}:{files['features.geojsonseq']}"
    report.update(policy=POLICY, dataset=dataset, osmium=version, source=info,
                  source_sha256=checksum, files=files)
    # Only the completed conversion has a manifest.
    temporary = destination / "manifest.partial"
    temporary.write_text(json.dumps(report, sort_keys=True, indent=2) + "\n", encoding="utf-8")
    temporary.rename(destination / "manifest.json")
    print(encode(counts))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("destination", type=Path, help="new corpus directory")
    args = parser.parse_args()
    convert(args.source, args.destination)
