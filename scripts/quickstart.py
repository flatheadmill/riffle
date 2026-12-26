#!/usr/bin/env python3
"""Convert a local Geofabrik snapshot, build and check a compact named-places index."""

import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import time


ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / "target"
PLACES = TARGET / "release/named-places"
MERGE = TARGET / "release/merge"
BATCH_SIZE = 50_000
BATCH_BYTES = 32 * 1024 * 1024
SD = "f108a6f65c5162016e58c10e494f990753a4e53ad00442facbeb86d9df5272e5"
FILES = ("features.geojsonseq", "exceptions.jsonl", "tag-differences.jsonl", "osmium.log")

PARK = "shape:polygon AND tags.leisure:park"
RIVER = 'shape:line AND tags.waterway:river AND name:"James River"'
HIGHWAY = 'shape:line AND tags.highway:motorway AND route_ref:"I 90"'
TOWNS = f"shape:point AND tags.place:town AND geometry:$within(1km, $query({HIGHWAY}))"
PINE = ('tags.place:town AND label:$fuzzy("Pine Rigde") AND '
        'geometry:$intersects(-103 42.7, -102 42.7, -102 43.3, -103 43.3)')
JOIN = (PARK + ' AND label:$fuzzy("Riversdie Park") AND geometry:$within(200ft, '
        '$query(shape:line AND tags.waterway:river AND label:$fuzzy("Jmaes River")))')


def require(condition, message):
    if not condition:
        raise ValueError(message)


def shell(args):
    return shlex.join(map(str, args))


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def search(index, query, *options):
    return [PLACES, "search", "--dir", index, "--query", query, *options]


def examples(out):
    return "\n".join(shell(search(out / "index", q)) for q in (JOIN, TOWNS, PINE))


def continuation(pbf, out):
    if (out / "complete.json").is_file():
        return "Search the completed index:\n" + examples(out)
    out = out.absolute()
    retry = Path(str(out) + "-retry")
    number = 1
    while os.path.lexists(retry):
        number += 1
        retry = Path(f"{out}-retry{number}")
    command = [sys.executable, Path(__file__).resolve(), pbf, retry]
    if (out / "corpus/manifest.json").is_file():
        command.extend(["--from-corpus", out / "corpus"])
    return "After fixing the cause, use a fresh destination:\n" + shell(command)


def preflight(pbf, out):
    require(sys.version_info >= (3, 11), "Python 3.11 or newer is required")
    if os.path.lexists(out):
        raise ValueError(f"destination already exists: {out}\n{continuation(pbf, out)}")
    out = out.resolve()
    require(not out.is_relative_to(ROOT) and not any((p / ".git").exists() for p in out.parents),
            "choose a new destination outside any Git worktree")
    pbf = pbf.resolve(strict=True)
    require(pbf.is_file() and pbf.name.endswith(".osm.pbf") and pbf.stat().st_size,
            f"expected a nonempty local .osm.pbf file: {pbf}")
    for tool in ("cargo", "osmium"):
        require(shutil.which(tool), f"{tool} is required on PATH")
        subprocess.run([tool, "--version"], cwd=ROOT, check=True, stdout=subprocess.DEVNULL)
    info = json.loads(subprocess.check_output(["osmium", "fileinfo", "-j", pbf]))
    require(info["file"]["format"] == "PBF" and info["header"]["with_history"] is False,
            "expected a PBF snapshot, not OSM history")
    return pbf, out, digest(pbf)


def verify_corpus(corpus, checksum):
    manifest = json.loads((corpus / "manifest.json").read_bytes())
    files = manifest["files"]
    require(manifest["source_sha256"] == checksum and manifest["policy"] == "osm-shape-v1"
            and manifest["source"]["header"]["with_history"] is False
            and manifest["dataset"] == f"osm:osm-shape-v1:{checksum}:{files['features.geojsonseq']}",
            "corpus does not match this PBF and policy")
    for name in FILES:
        require(digest(corpus / name) == files[name], f"corpus digest mismatch: {name}")
    counts = manifest["counts"]
    require(counts["objects"] == counts["tagged"] + counts.get("untagged", 0)
            and counts["tagged"] == counts["admitted"] + counts["rejected"]
            and counts["rejected"] == sum(manifest["exceptions"].values()),
            "inconsistent conversion ledger")
    shapes = manifest["shapes"]
    require(shapes.keys() == {"point", "line", "polygon"} and min(shapes.values()) > 0
            and sum(shapes.values()) == counts["admitted"], "expected points, lines and polygons")
    if checksum == SD:
        require(counts["admitted"] == 1_225_614, "unexpected South Dakota population")
    return manifest


def verify_ingest(out, manifest):
    index = out / "index"
    receipt = json.loads((index / "corpus-ingest.json").read_bytes())
    totals = receipt["totals"]
    require(receipt["conversion"] == manifest
            and receipt["manifest_sha256"] == digest(out / "corpus/manifest.json")
            and receipt["batches_sha256"] == digest(index / "batches.jsonl")
            and receipt["batch_size"] == BATCH_SIZE and receipt["batch_bytes"] == BATCH_BYTES
            and totals["dataset"] == manifest["dataset"]
            and totals["committed"] == manifest["counts"]["admitted"],
            "ingest receipt does not match the corpus and batch limits")
    committed = 0
    with (index / "batches.jsonl").open("rb") as batches:
        for line in batches:
            batch = json.loads(line)
            committed += batch["documents"]
            require(0 < batch["documents"] <= BATCH_SIZE and 0 < batch["bytes"] <= BATCH_BYTES
                    and batch["through_line"] == committed, "invalid ingest batch")
    require(committed == totals["committed"], "incomplete batch ledger")
    return totals


def verify_segments(index, segments, committed):
    # The ingest receipt describes the initial segments, even after compaction.
    current = json.loads((index / "meta.json").read_bytes())["segments"]
    require(len(current) == segments and sum(s["max_doc"] for s in current) == committed,
            f"expected {segments} segments holding {committed} documents")


def smoke(index, manifest, log):
    """Every command opens a new reader. Compare complete replies, not segment addresses."""
    answers = []

    def ask(query, *options, refusal=False):
        command = search(index, query, *options)
        print("$", shell(command), file=log, flush=True)
        result = subprocess.run(command, capture_output=True, text=True, encoding="utf-8")
        print(result.stdout, result.stderr, sep="", end="", file=log)
        if refusal:
            require(result.returncode == 1 and not result.stdout and "4 candidates" in result.stderr,
                    "expected refusal of four candidates at bound three")
            return
        result.check_returncode()
        answers.append(result.stdout)
        return result.stdout

    def count(query, expected):
        require(int(ask(query, "--count")) == expected, f"unexpected count for {query}")

    def hits(query, expected=None):
        header, *rows = [json.loads(line) for line in ask(query).split("\n") if line]
        ids = [row["representation_id"] for row in rows]
        require(header["candidates"] >= header["returned"] == len(rows) == len(set(ids))
                and all(row["dataset"] == manifest["dataset"] for row in rows),
                f"inconsistent hits for {query}")
        if expected is not None:
            require(ids == expected, f"{query}: expected {expected}, got {ids}")
        else:
            verified = int(ask(query, "--count"))
            require(len(rows) == min(10, verified) and verified <= header["candidates"],
                    f"count and returned hits disagree for {query}")

    count("*", manifest["counts"]["admitted"])
    for shape, n in manifest["shapes"].items():
        count("shape:" + shape, n)
    if manifest["source_sha256"] != SD:
        for query in (JOIN, TOWNS, PINE):
            hits(query)
        return answers

    james = ["a1140129908"]
    exact = PARK + ' AND name:"Riverside Park"'
    within = f"{exact} AND geometry:$within(200ft, $query({RIVER}))"
    hits(JOIN, james)
    parks = ["a31376889", "a956703268", *james, "a1678768300"]
    hits(exact, parks)
    hits(PARK + ' AND label:$fuzzy("Riversdie Park")', parks)
    hits("tags.type:multipolygon AND " + exact, ["a31376889"])
    ask(PARK + ' AND label:$fuzzy("Riversdie Park")', "--max-candidates", "3", refusal=True)
    hits(within, james)
    hits(within.replace("200ft", "80ft"), [])
    hits(within.replace("200ft", "90ft"), james)
    hits(within.replace("James River", "Big Sioux River"), ["a956703268", "a1678768300"])
    hits(within.replace("James River", "Missouri River"), [])
    hits(r'tags.gnis\:feature_id:"1257409"', james)
    hits(RIVER + " AND geometry:$within(200ft, $query(representation_id:a1140129908))",
         ["w219666055", "w324923313"])
    witness = "representation_id:w219666055 AND geometry:$intersects"
    hits(witness + "(-98.19865 44.36055, -98.19840 44.36055, -98.19840 44.36065, -98.19865 44.36065)",
         ["w219666055"])
    touch = witness + "(-98.199 44.3608167, -98.1986432 44.3608167, -98.1986432 44.361, -98.199 44.361)"
    hits(touch, ["w219666055"])
    hits(touch.replace("44.3608167", "44.360817"), [])
    towns = ["n151563083", "n151586613", "n151607884", "n151913130"]
    hits(TOWNS, towns)
    hits(TOWNS.replace("1km", "1010m"), ["n151349585", *towns])
    hits("population:>1000 AND " + TOWNS, ["n151607884"])
    count(HIGHWAY, 676)
    count(HIGHWAY.replace("route_ref", "tags.ref"), 354)
    hits('source_id:"osm:w110477624" AND route_ref:"US 16 Truck" AND '
         'tags.ref:"I 90;US 14;US 16 Truck;SD 79"', ["w110477624"])
    hits(PINE, ["n30049581"])
    hits('label:"Wazíbló" AND tags.place:town', ["n30049581"])
    return answers


def quickstart(pbf, out, reuse=None):
    pbf, out, checksum = preflight(pbf, out)
    corpus, index = out / "corpus", out / "index"
    if reuse:
        verify_corpus(reuse, checksum)
    out.mkdir(parents=True)
    seconds = {}

    @contextlib.contextmanager
    def stage(name):
        path = out / (name + ".log")
        print(f"{name}: {path}", flush=True)
        start = time.monotonic()
        with path.open("x", encoding="utf-8") as log:
            yield log
        seconds[name] = round(time.monotonic() - start, 3)

    def run(name, command):
        with stage(name) as log:
            print("$", shell(command), file=log, flush=True)
            subprocess.run(command, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT, check=True)

    try:
        run("build", ["cargo", "build", "--locked", "--release", "--bin", "named-places",
                      "--bin", "merge", "--target-dir", TARGET])
        if reuse:
            with stage("copy") as log:
                print(f"Copying verified corpus from {reuse}", file=log)
                corpus.mkdir()
                for file in (*FILES, "manifest.json"):
                    with (reuse / file).open("rb") as src, (corpus / file).open("xb") as dst:
                        shutil.copyfileobj(src, dst)
        else:
            run("convert", [sys.executable, ROOT / "scripts/geofabrik.py", pbf, corpus])
        manifest = verify_corpus(corpus, checksum)
        run("ingest", [PLACES, "build", "--input", corpus, "--dir", index,
                       "--batch-size", str(BATCH_SIZE), "--batch-bytes", str(BATCH_BYTES)])
        totals = verify_ingest(out, manifest)
        verify_segments(index, totals["segments"], totals["committed"])
        with stage("before") as log:
            before = smoke(index, manifest, log)
        run("merge", [MERGE, "--dir", index, "--target", "1", "--segments", "4", "--threads", "1"])
        verify_segments(index, 1, totals["committed"])
        with stage("after") as log:
            require(smoke(index, manifest, log) == before, "search results changed during compaction")
        result = dict(source_sha256=checksum, dataset=manifest["dataset"],
                      historical_south_dakota=checksum == SD, committed=totals["committed"],
                      initial_segments=totals["segments"], final_segments=1, seconds=seconds)
        with (out / "complete.partial").open("x", encoding="utf-8") as summary:
            print(json.dumps(result, indent=2), file=summary)
        (out / "complete.partial").rename(out / "complete.json")
    except (Exception, KeyboardInterrupt):
        print(f"Incomplete run; inspect {out}\n{continuation(pbf, out)}", file=sys.stderr)
        raise
    checks = "historical South Dakota" if checksum == SD else "snapshot consistency"
    print(f"Verified {totals['committed']:,} documents in one segment ({checks} checks).")
    print(f"See {out / 'complete.json'}. Try these searches:")
    print(examples(out))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pbf", type=Path, help="local sorted .osm.pbf snapshot")
    parser.add_argument("out", type=Path, help="new directory outside Git")
    parser.add_argument("--from-corpus", type=Path, help="copy a completed conversion of this PBF")
    args = parser.parse_args()
    try:
        quickstart(args.pbf, args.out, args.from_corpus)
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
        sys.exit(f"quickstart: {error}")


if __name__ == "__main__":
    main()
