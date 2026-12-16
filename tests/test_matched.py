"""Offline checks for examples/matched. No cloud credentials or KVM required."""
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = ROOT / "examples/matched"


def sha(data):
    return hashlib.sha256(data).hexdigest()


class Matched(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.example = self.root / "example"
        shutil.copytree(EXAMPLE, self.example)
        # Portable tests always run the real suites, using a disposable toolchain pin.
        self.toolchain = self.example / "toolchain.json"
        self.toolchain.write_text(json.dumps({
            "implementation": sys.implementation.name, "version": platform.python_version(),
        }))

    def run_script(self, script, *args, success=True, **extra):
        result = subprocess.run(
            [sys.executable, "-IB", self.example / script, *args],
            cwd=self.root, capture_output=True, timeout=60, text=True,
            env={**os.environ, "MATCHED_TRIAL": "trial-1", **extra},
        )
        self.assertEqual(result.returncode == 0, success, result.stderr)
        if success:
            return json.loads(result.stdout)

    def test_scoped_suites_verify_real_results_and_import_evidence(self):
        digests = {}
        for suite in ("codec", "records"):
            output = self.root / "run-1" / suite
            item = self.run_script("run.py", suite, ZIPCI_OUT=output)
            self.assertEqual(item["suite"], suite)
            self.assertEqual(
                self.run_script("run.py", suite, "--verify", ZIPCI_OUT=output), item,
            )
            data = (output / "result.json").read_bytes()
            # Independent reproduction of the single-file artifact framing.
            digests[suite] = sha(
                b"\x0b\x00\x00\x00\x00\x00\x00\x00result.json"
                + len(data).to_bytes(8, "little") + b"\x00" + data
            )
        aggregate = sha(json.dumps(digests, sort_keys=True, separators=(",", ":")).encode())
        local = {
            "version": 1, "provider": "zipci", "toolchain_sha256": sha(self.toolchain.read_bytes()),
            "workload_sha256": "c" * 64, "samples": [],
        }
        evidence = {"provider": "github-actions", "hardware": "fixture", "samples": []}
        for i, (phase, hits) in enumerate((
            ("cold", []), ("change-1", ["records"]), ("warm", ["codec", "records"]),
        ), 1):
            if i > 1:
                shutil.copytree(self.root / "run-1", self.root / f"run-{i}")
            base = {"trial": 1, "commit": ("a" if i == 1 else "b") * 40, "passed": True, "phase": phase}
            jobs = {k: {"status": "hit" if k in hits else "executed"} for k in digests}
            local["samples"].append({**base, "output_sha256": aggregate, "jobs": jobs})
            evidence["samples"].append({
                **base, "run_id": f"run-{i}", "scope": "trial-1", "hits": hits, "wall_ms": 125,
            })
        report, metadata = self.root / "zip.json", self.root / "metadata.json"
        report.write_text(json.dumps(local))

        def collect(ok=True):
            metadata.write_text(json.dumps(evidence))
            return self.run_script("collect.py", report, metadata, success=ok)

        for provider in ("github-actions", "rwx"):
            evidence["provider"] = provider
            result = collect()
            self.assertEqual(result["provider"], provider)
            self.assertEqual([x["output_sha256"] for x in result["samples"]], [aggregate] * 3)
        warm = evidence["samples"][2]
        for field, invalid in (
            ("scope", "trial-2"), ("commit", "d" * 40), ("run_id", "run-1"),
            ("run_id", "../run-3"), ("wall_ms", -1), ("hits", []), ("passed", False),
        ):
            original = warm[field]
            warm[field] = invalid
            collect(False)
            warm[field] = original
        output = self.root / "run-3" / "records"
        record = output / "result.json"
        record.write_text(json.dumps({**json.loads(record.read_text()), "sha256": "1" * 64}))
        self.run_script("run.py", "records", "--verify", ZIPCI_OUT=output, success=False)
        collect(False)

    def test_refuses_wrong_toolchain_and_invalid_scope(self):
        self.run_script("run.py", "codec", MATCHED_TRIAL="", ZIPCI_OUT=self.root, success=False)
        self.toolchain.write_text("{}")
        self.run_script("run.py", "codec", ZIPCI_OUT=self.root, success=False)
        self.assertFalse((self.root / "result.json").exists())

    def test_provider_inputs_match(self):
        pipeline = tomllib.loads((EXAMPLE / "zipci.toml").read_text())
        rwx = (ROOT / ".rwx/matched.yml").read_text()
        github = (ROOT / ".github/workflows/matched.yml").read_text()
        self.assertEqual(json.loads((EXAMPLE / "toolchain.json").read_text()), {
            "implementation": "cpython", "version": "3.12.3",
        })
        self.assertIn("workflow_dispatch:", github)
        self.assertIn("matched-v1-${{ inputs.trial }}", github)
        self.assertIn("format('examples/matched/{0}.py', matrix.suite)", github)
        self.assertEqual(rwx.count("MATCHED_TRIAL: ${{ init.trial }}"), 2)
        self.assertEqual(set(pipeline["jobs"]), {"codec", "records"})
        for suite, job in pipeline["jobs"].items():
            task = rwx.split(f"  - key: {suite}\n")[1].split("\n  - key:")[0]
            paths = [line.strip()[2:] for line in task.splitlines() if line.strip().startswith("- examples/")]
            self.assertEqual(paths, job["inputs"])
            self.assertTrue(job["cache"])
            self.assertIn(f"run: {job['command']}\n", task)
            self.assertIn(job["command"].removesuffix(suite) + "$" + "{{ matrix.suite }}", github)


if __name__ == "__main__":
    unittest.main()
