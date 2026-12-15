"""Black-box benchmark tests using local Git and a standalone fake ZipCI CLI."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

TOOL = Path(__file__).resolve().parents[1] / "scripts" / "benchmark.py"
FAKE = r'''#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
action = sys.argv[1]
args = dict(zip(sys.argv[2::2], sys.argv[3::2]))
root = Path(__file__).resolve().parent
assert Path(args["--repo"]).resolve() == root / "test repo"
commit = args["--rev"]
assert commit in (os.environ["BASE"], os.environ["NEXT"])
count = 2 if commit == os.environ["BASE"] else 3
if "--pipeline" in args:
    assert Path(args["--pipeline"]).read_text() == "fixture"
    assert args["--target"] == "private-job"
if action == "check":
    print(count, "jobs valid for", commit)
    sys.exit(0)
assert action == "run"
assert Path(args["--profile"]).read_text() == "private-profile"
if "--pipeline" in args:
    assert Path(args["--profiles"]).is_dir() and Path(args["--bundles"]).is_dir()
    assert args["--jobs"] == "4"
    assert args["--workers"] == "worker inventory"
    assert args["--observer"] == "observer binary"
assert "--shared-cache" not in args
state, report = Path(args["--state"]), Path(args["--report"])
assert state.is_dir() and not state.stat().st_mode & 0o077
assert report.parent == state.parent and not report.exists()
seq = state / "calls"
n = int(seq.read_text()) + 1 if seq.exists() else 1
seq.write_text(str(n))
print("private-log", file=sys.stderr)
print("private-log")
hits = 0 if n == 1 else 2
jobs = {f"private-job-{i}": {"status": "hit" if i < hits else "executed"} for i in range(count)}
data = dict(commit=commit, hits=hits, executed=count-hits, passed=True, jobs=jobs, elapsed_ms=n)
mode = os.environ.get("TEST_MODE")
if mode == "verdict": data["passed"] = False
if mode == "wrong-commit": data["commit"] = os.environ["BASE"]
if mode == "counts": data["executed"] += 1
if mode == "partial": data["jobs"].popitem()
if mode == "job-error": jobs["private-job-0"]["status"] = "failed"
if mode == "duration": data["elapsed_ms"] = True
if mode == "missing": sys.exit(0)
report.write_text("invalid" if mode == "invalid" else json.dumps(data))
sys.exit(int(mode == "exit"))
'''


class Benchmark(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root / "test repo"
        self.repo.mkdir()
        self.exe = self.root / "fake zipci"
        self.exe.write_text(FAKE)
        self.exe.chmod(0o700)
        (self.root / "test profile").write_text("private-profile")
        (self.root / "pipeline file").write_text("fixture")
        (self.root / "scratch").mkdir()
        self.env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                        TMPDIR=str(self.root / "scratch"))
        self.git("init", "-q")
        for label in ("BASE", "NEXT"):
            self.git("commit", "--allow-empty", "-qm", label)
            self.env[label] = self.git("rev-parse", "HEAD")

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
             "-c", "commit.gpgSign=false", "-c", "core.hooksPath=/dev/null", *args],
            cwd=self.repo, env=self.env, text=True,
        ).strip()

    def invoke(self, *args, mode="", success=True):
        result = subprocess.run(
            [sys.executable, TOOL, "--zipci", self.exe, "--repo", self.repo,
             "--profile", "test profile", "--rev", "HEAD~1", *args],
            cwd=self.root, env=dict(self.env, TEST_MODE=mode), capture_output=True, text=True,
        )
        self.assertEqual(result.returncode == 0, success, result.stderr)
        self.assertNotIn("private-", result.stdout + result.stderr)
        self.assertNotIn(str(self.root), result.stdout)
        self.assertEqual(list((self.root / "scratch").iterdir()), [])
        if success:
            return json.loads(result.stdout)
        self.assertEqual(result.stdout, "")
        if mode:
            self.assertIn("run exited" if mode == "exit" else "report", result.stderr)

    def test_baseline_repeats_and_ordered_changes(self):
        out = self.invoke("--pipeline", "pipeline file", "--target", "private-job",
                          "--jobs", "4", "--workers", "worker inventory", "--observer", "observer binary", "--profiles", ".", "--bundles", str(self.root),
                          "--repeats", "2", "--change", "HEAD", "--change", "HEAD~1")
        rows = out["samples"]
        self.assertEqual([x["phase"] for x in rows],
                         ["baseline", "repeat", "repeat", "change", "change"])
        self.assertEqual([x["jobs"] for x in rows], [2, 2, 2, 3, 2])
        self.assertEqual([x["executed"] for x in rows], [2, 0, 0, 1, 0])
        self.assertEqual(rows[3]["commit"], self.env["NEXT"])
        self.assertTrue(all(x["wall_ms"] > 0 for x in rows))
        self.assertEqual(out["medians"]["repeat"]["elapsed_ms"], 2.5)
        self.assertEqual(out["medians"]["change"]["hits"], 2)

    def test_invalid_or_failed_runs_do_not_publish_partial_samples(self):
        for mode in ("missing", "exit", "invalid", "counts", "verdict", "partial", "job-error",
                     "wrong-commit", "duration"):
            with self.subTest(mode=mode):
                self.invoke("--repeats", "1", "--change", "HEAD", mode=mode, success=False)

    def test_bad_revision_or_arguments(self):
        for args in (("--change", "unknown"), ("--jobs", "0"), ("--repeats", "-1")):
            with self.subTest(args=args):
                self.invoke(*args, success=False)


if __name__ == "__main__":
    unittest.main()
