"""Cheap quickstart contract tests: no Cargo, osmium, downloads or retained index."""

import contextlib
import importlib.util
import io
import json
from pathlib import Path
import shlex
import subprocess
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "quickstart", Path(__file__).resolve().parents[1] / "scripts/quickstart.py"
)
qs = importlib.util.module_from_spec(spec)
spec.loader.exec_module(qs)


class Quickstart(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.pbf = self.root / "today's snapshot.osm.pbf"
        self.pbf.write_bytes(b"not the historical extract")
        self.out = self.root / "run one"

    def test_dependencies_and_snapshot_checked_before_creating_output(self):
        with patch.object(qs.sys, "version_info", (3, 10)):
            with self.assertRaisesRegex(ValueError, "3.11"):
                qs.quickstart(self.pbf, self.out)
        with patch.object(qs.subprocess, "run"), patch.object(qs.shutil, "which") as which:
            for missing in ("cargo", "osmium"):
                which.side_effect = lambda name: name != missing
                with self.assertRaisesRegex(ValueError, missing):
                    qs.quickstart(self.pbf, self.out)
            which.side_effect = None
            for fmt, history in [("XML", False), ("PBF", True)]:
                info = {"file": {"format": fmt}, "header": {"with_history": history}}
                with patch.object(qs.subprocess, "check_output", return_value=json.dumps(info)):
                    with self.assertRaisesRegex(ValueError, "snapshot"):
                        qs.quickstart(self.pbf, self.out)
        self.pbf.write_bytes(b"")
        with self.assertRaisesRegex(ValueError, "nonempty"):
            qs.quickstart(self.pbf, self.out)
        self.assertFalse(self.out.exists())

    def test_no_overwrite_or_git_output_even_through_symlink(self):
        repo = self.root / "repo"
        repo.mkdir()
        (repo / ".git").touch()  # Linked worktrees have a file, not a directory.
        self.out.symlink_to(repo)
        with self.assertRaisesRegex(ValueError, "outside"):
            qs.quickstart(self.pbf, self.out / "subdir/index")
        self.assertFalse((repo / "subdir").exists())
        for path in (self.pbf, self.out):
            with self.assertRaisesRegex(ValueError, "already exists"):
                qs.quickstart(self.pbf, path)
        self.assertEqual(self.pbf.read_bytes(), b"not the historical extract")

    def test_failed_conversion_retains_log_and_stops(self):
        def fail(command, **kwargs):
            if command[1] == Path(__file__).resolve().parents[1] / "scripts/geofabrik.py":
                print("conversion failed", file=kwargs["stdout"])
                raise subprocess.CalledProcessError(9, command)

        with patch.object(qs, "preflight", return_value=(self.pbf, self.out, qs.digest(self.pbf))), \
                patch.object(qs.subprocess, "run", side_effect=fail) as run, \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(subprocess.CalledProcessError) as caught:
                qs.quickstart(self.pbf, self.out)
        self.assertEqual(caught.exception.returncode, 9)
        build, convert = [call.args[0] for call in run.call_args_list]
        workspace = Path(__file__).resolve().parents[3]
        self.assertEqual(run.call_args_list[0].kwargs["cwd"], workspace)
        self.assertEqual(build, ["cargo", "build", "--locked", "--release",
                                 "--bin", "named-places", "--bin", "merge",
                                 "--target-dir", workspace / "target"])
        self.assertEqual(qs.PLACES, workspace / "target/release/named-places")
        self.assertEqual(qs.MERGE, workspace / "target/release/merge")
        self.assertEqual(convert[2:], [self.pbf, self.out / "corpus"])
        self.assertIn("conversion failed", (self.out / "convert.log").read_text())
        self.assertFalse((self.out / "complete.json").exists())
        self.assertFalse((self.out / "index").exists())

    def corpus(self):
        corpus = self.root / "converted data"
        corpus.mkdir()
        for name in qs.FILES:
            (corpus / name).touch()
        files = {name: qs.digest(corpus / name) for name in qs.FILES}
        sha = qs.digest(self.pbf)
        manifest = dict(source_sha256=sha, files=files, policy="osm-shape-v1",
                        dataset=f"osm:osm-shape-v1:{sha}:{files['features.geojsonseq']}",
                        source={"header": {"with_history": False}},
                        counts=dict(objects=4, tagged=4, rejected=1, admitted=3),
                        shapes=dict(point=1, line=1, polygon=1), exceptions=dict(missing=1))
        (corpus / "manifest.json").write_text(json.dumps(manifest))
        return corpus, manifest

    def test_reject_mismatched_source_ledger_or_files(self):
        corpus, manifest = self.corpus()
        with self.assertRaisesRegex(ValueError, "does not match"):
            qs.verify_corpus(corpus, qs.SD)
        manifest["counts"]["admitted"] += 1
        (corpus / "manifest.json").write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "ledger"):
            qs.verify_corpus(corpus, qs.digest(self.pbf))
        (corpus / "features.geojsonseq").write_bytes(b"corrupt")
        with self.assertRaisesRegex(ValueError, "digest"):
            qs.verify_corpus(corpus, qs.digest(self.pbf))

    def test_historical_count_is_gated_by_digest(self):
        corpus, manifest = self.corpus()
        qs.verify_corpus(corpus, manifest["source_sha256"])
        manifest["dataset"] = manifest["dataset"].replace(manifest["source_sha256"], qs.SD)
        manifest["source_sha256"] = qs.SD
        (corpus / "manifest.json").write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "South Dakota population"):
            qs.verify_corpus(corpus, qs.SD)

    def endpoint(self, manifest, mismatch=False):
        index = self.out / "index"
        binding = dict(dataset=manifest["dataset"], ingest_sha256=qs.digest(index / "corpus-ingest.json"))
        probe = dict(args=qs.search(".", qs.JOIN)[1:])
        answers = [dict(status=0, stdout="reply\n", stderr="")]
        before = dict(binding=binding, answers=answers, profile=dict(name="snapshot", probes=[probe]))
        (index / "pre-merge.json").write_text(json.dumps(before))
        sha = qs.digest(index / "pre-merge.json")
        seal = dict(phase="sealed_for_merge", binding=binding, before_sha256=sha)
        payload = qs.PREFIX + json.dumps(seal)
        meta = dict(payload=payload, segments=[dict(max_doc=3)])
        (index / "meta.json").write_text(json.dumps(meta))
        endpoint = dict(answers=[] if mismatch else answers, binding=binding, before_sha256=sha,
                        seal_sha256=qs.hashlib.sha256(payload.encode()).hexdigest(), final_segments=1)
        (index / "merge-complete.json").write_text(json.dumps(endpoint))

    def test_reopen_disagreement_does_not_mark_completion(self):
        _, manifest = self.corpus()
        index = self.out / "index"
        index.mkdir(parents=True)
        (index / "corpus-ingest.json").touch()
        self.endpoint(manifest, mismatch=True)
        with (
            patch.object(qs.subprocess, "run"),
            patch.object(qs, "verify_corpus", return_value=manifest),
            patch.object(qs, "verify_ingest", return_value=dict(segments=2, committed=3)),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()),
            self.assertRaisesRegex(ValueError, "changed during compaction"),
        ):
            qs.quickstart(self.pbf, self.out, resume=True)
        self.assertFalse((self.out / "complete.json").exists())

    def test_resuming_never_adopts_an_untagged_index(self):
        corpus, _ = self.corpus()
        index = self.out / "index"
        index.mkdir(parents=True)
        corpus.rename(self.out / "corpus")
        (index / "corpus-ingest.json").touch()
        (index / "meta.json").write_text('{"segments":[]}')
        with (
            patch.object(qs, "verify_ingest", return_value=dict(segments=2, committed=3)),
            patch.object(qs.subprocess, "run") as runner,
            contextlib.redirect_stderr(io.StringIO()),
            self.assertRaisesRegex(ValueError, "tagged ingest"),
        ):
            qs.quickstart(self.pbf, self.out, resume=True)
        runner.assert_not_called()
        self.assertFalse((self.out / "complete.json").exists())

    def test_other_snapshot_build_and_reopen(self):
        corpus, manifest = self.corpus()
        index = self.out / "index"
        calls = []

        def run(args, **kwargs):
            calls.append(args)
            if args[0] == qs.PLACES and args[1] == "build":
                index.mkdir()
                batches = index / "batches.jsonl"
                batches.write_text('{"documents":3,"bytes":100,"through_line":3}\n')
                receipt = dict(conversion=manifest, batch_size=50000, batch_bytes=33554432,
                               manifest_sha256=qs.digest(corpus / "manifest.json"),
                               batches_sha256=qs.digest(batches),
                               totals=dict(committed=3, dataset=manifest["dataset"], segments=2))
                (index / "corpus-ingest.json").write_text(json.dumps(receipt))
                meta = dict(segments=[dict(max_doc=1), dict(max_doc=2)], payload=qs.PREFIX + '{}')
                (index / "meta.json").write_text(json.dumps(meta))
            elif args[0] == qs.MERGE:
                self.endpoint(manifest)

        with patch.object(qs, "preflight", return_value=(self.pbf, self.out, qs.digest(self.pbf))), \
                patch.object(qs.subprocess, "run", side_effect=run), \
                contextlib.redirect_stdout(io.StringIO()):
            qs.quickstart(self.pbf, self.out, corpus)
        self.assertEqual(calls[1], [qs.PLACES, "build", "--input", self.out / "corpus", "--dir",
                                   index, "--batch-size", "50000", "--batch-bytes", "33554432"])
        merge = [qs.MERGE, "--dir", index, "--target", "1", "--segments", "4", "--threads", "1"]
        self.assertEqual(calls[2:], [merge])
        for name in ("before.log", "after.log"):
            self.assertEqual((self.out / name).read_text(),
                             "$ " + qs.shell(qs.search(index, qs.JOIN)) + "\nreply\n")
        complete = json.loads((self.out / "complete.json").read_bytes())
        self.assertFalse(complete["historical_south_dakota"])
        self.assertEqual(complete["final_segments"], 1)
        again = qs.continuation(self.pbf, self.out).splitlines()[1]
        self.assertEqual(shlex.split(again), list(map(str, qs.search(index, qs.JOIN))))
        (self.out / "complete.json").unlink()
        retry = shlex.split(qs.continuation(self.pbf, self.out).splitlines()[1])
        self.assertEqual(retry[2:], [str(self.pbf), str(self.out), "--resume-merge"])
        with patch.object(qs.subprocess, "run") as runner, contextlib.redirect_stdout(io.StringIO()):
            qs.quickstart(self.pbf, self.out, resume=True)
            self.assertEqual([call.args[0] for call in runner.call_args_list], [merge])
        self.assertTrue((self.out / "merge-retry-1.log").exists())
        result = json.loads((self.out / "complete.json").read_bytes())
        self.assertTrue(result["resumed_merge"])
        self.assertEqual(list(result["seconds"]), ["merge"])
        with self.assertRaisesRegex(ValueError, "incomplete run"):
            qs.quickstart(self.pbf, self.out, resume=True)


if __name__ == "__main__":
    unittest.main()
