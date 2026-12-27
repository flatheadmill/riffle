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
import tempfile
import time


PACKAGE = Path(__file__).resolve().parents[1]
ROOT = PACKAGE.parents[1]
TARGET = ROOT / "target"
PLACES = TARGET / "release/named-places"
MERGE = TARGET / "release/merge"
BATCH_SIZE = 50_000
BATCH_BYTES = 32 * 1024 * 1024
SD = "f108a6f65c5162016e58c10e494f990753a4e53ad00442facbeb86d9df5272e5"
FILES = ("features.geojsonseq", "exceptions.jsonl", "tag-differences.jsonl", "osmium.log")

PARK = "shape:polygon AND tags.leisure:park"
PREFIX = "riffle.named-places/1:"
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
    result = json.loads((out / "complete.json").read_bytes())
    if result.get("profile") == "michigan-251010":
        queries = ('shape:point AND tags.place:city AND label:$fuzzy("Detriot")',
                   TOWNS.replace("I 90", "I 75"), JOIN.replace("Jmaes River", "Grrand River"))
        return "\n".join(shell(search(out / "index", q, "--max-candidates", "103", "--limit", "11"))
                         for q in queries)
    return "\n".join(shell(search(out / "index", q)) for q in (JOIN, TOWNS, PINE))


def continuation(pbf, out):
    if (out / "complete.json").is_file():
        return "Search the completed index:\n" + examples(out)
    out = out.absolute()
    if (out / "index/corpus-ingest.json").is_file():
        command = [sys.executable, Path(__file__).resolve(), pbf, out, "--resume-merge"]
        return "Retry compaction with the original binaries:\n" + shell(command)
    retry = Path(str(out) + "-retry")
    number = 1
    while os.path.lexists(retry):
        number += 1
        retry = Path(f"{out}-retry{number}")
    command = [sys.executable, Path(__file__).resolve(), pbf, retry]
    if (out / "corpus/manifest.json").is_file():
        command.extend(["--from-corpus", out / "corpus"])
    return "After fixing the cause, use a fresh destination:\n" + shell(command)


def preflight(pbf, out, resume=False):
    require(sys.version_info >= (3, 11), "Python 3.11 or newer is required")
    if resume:
        require(out.is_dir() and not os.path.lexists(out / "complete.json")
                and (out / "index/corpus-ingest.json").is_file(),
                "expected an incomplete run with completed ingest")
    elif os.path.lexists(out):
        raise ValueError(f"destination already exists: {out}\n{continuation(pbf, out)}")
    out = out.resolve()
    require(not out.is_relative_to(ROOT) and not any((p / ".git").exists() for p in (out, *out.parents)),
            "choose a new destination outside any Git worktree")
    pbf = pbf.resolve(strict=True)
    require(pbf.is_file() and pbf.name.endswith(".osm.pbf") and pbf.stat().st_size,
            f"expected a nonempty local .osm.pbf file: {pbf}")
    if resume:
        return pbf, out, digest(pbf)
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


def publish(path, text):
    data = text.encode()
    with tempfile.NamedTemporaryFile(dir=path.parent) as tmp:
        tmp.write(data)
        tmp.flush()
        try:
            os.link(tmp.name, path)
        except FileExistsError:
            require(path.read_bytes() == data, f"conflicting evidence: {path}")


def checkpoint(index):
    payload = json.loads((index / "meta.json").read_bytes()).get("payload") or ""
    require(payload.startswith(PREFIX), "expected a tagged ingest")
    return payload, json.loads(payload.removeprefix(PREFIX))


def evidence(out, manifest):
    """Render the actual commands and replies observed by merge under its writer lock."""
    index = out / "index"
    payload, seal = checkpoint(index)
    before = json.loads((index / "pre-merge.json").read_bytes())
    endpoint = json.loads((index / "merge-complete.json").read_bytes())
    binding = before["binding"]
    require(seal["phase"] == "sealed_for_merge"
            and binding == seal["binding"] == endpoint["binding"]
            and binding["dataset"] == manifest["dataset"]
            and binding["ingest_sha256"] == digest(index / "corpus-ingest.json")
            and seal["before_sha256"] == endpoint["before_sha256"] == digest(index / "pre-merge.json")
            and endpoint["seal_sha256"] == hashlib.sha256(payload.encode()).hexdigest()
            and endpoint["final_segments"] == 1, "inconsistent merge endpoint")
    require(before["answers"] and before["answers"] == endpoint["answers"],
            "search results changed during compaction")
    profile = before["profile"]
    for name, record in [("before", before), ("after", endpoint)]:
        lines = []
        for probe, reply in zip(profile["probes"], record["answers"], strict=True):
            args = probe["args"]
            require(args[:3] == ["search", "--dir", "."], "unexpected search command")
            command = shell([PLACES, "search", "--dir", index, *args[3:]])
            lines.extend(("$ " + command + "\n", reply["stdout"], reply["stderr"]))
        publish(out / (name + ".log"), "".join(lines))
    return dict(profile=profile["name"], seal_sha256=endpoint["seal_sha256"],
                endpoint_sha256=digest(index / "merge-complete.json"))


def quickstart(pbf, out, reuse=None, resume=False):
    pbf, out, checksum = preflight(pbf, out, resume)
    corpus, index = out / "corpus", out / "index"
    if reuse:
        verify_corpus(reuse, checksum)
    if not resume:
        out.mkdir(parents=True)
    seconds = {}

    @contextlib.contextmanager
    def stage(name):
        path = out / (name + ".log")
        if resume:
            attempt = 1
            while os.path.lexists(path):
                path = out / f"{name}-retry-{attempt}.log"
                attempt += 1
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
        if not resume:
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
                run("convert", [sys.executable, PACKAGE / "scripts/geofabrik.py", pbf, corpus])
        manifest = verify_corpus(corpus, checksum)
        if not resume:
            run("ingest", [PLACES, "build", "--input", corpus, "--dir", index,
                           "--batch-size", str(BATCH_SIZE), "--batch-bytes", str(BATCH_BYTES)])
        totals = verify_ingest(out, manifest)
        if not resume:
            verify_segments(index, totals["segments"], totals["committed"])
        checkpoint(index)
        run("merge", [MERGE, "--dir", index, "--target", "1", "--segments", "4", "--threads", "1"])
        verify_segments(index, 1, totals["committed"])
        result = dict(source_sha256=checksum, dataset=manifest["dataset"],
                      historical_south_dakota=checksum == SD, committed=totals["committed"],
                      initial_segments=totals["segments"], final_segments=1, seconds=seconds,
                      resumed_merge=resume, **evidence(out, manifest))
        publish(out / "complete.json", json.dumps(result, indent=2) + "\n")
    except (Exception, KeyboardInterrupt):
        print(f"Incomplete run; inspect {out}\n{continuation(pbf, out)}", file=sys.stderr)
        raise
    checks = result["profile"]
    print(f"Verified {totals['committed']:,} documents in one segment ({checks} checks).")
    print(f"See {out / 'complete.json'}. Try these searches:")
    print(examples(out))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pbf", type=Path, help="local sorted .osm.pbf snapshot")
    parser.add_argument("out", type=Path, help="directory outside Git; new unless resuming")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--resume-merge", action="store_true", help="retry merge of an incomplete run in place")
    mode.add_argument("--from-corpus", type=Path, help="copy a completed conversion of this PBF")
    args = parser.parse_args()
    try:
        quickstart(args.pbf, args.out, args.from_corpus, args.resume_merge)
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
        sys.exit(f"quickstart: {error}")


if __name__ == "__main__":
    main()
