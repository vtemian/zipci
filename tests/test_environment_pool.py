"""Exercise the actual socket helper with a private Git tree and a fake recipe."""
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "environment_pool.py"


class Pool(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.repo, self.recipe, self.pool = [self.root / p for p in ("repo", "recipe", "pool")]
        for path in (self.repo, self.recipe, self.pool):
            path.mkdir(mode=0o700)
        self.config = self.root / "config"
        self.config.write_text(json.dumps({
            "repo": str(self.repo), "pool": str(self.pool), "recipe": str(self.recipe),
            "inputs": ["*.lock"], "profiles": ["test"], "versions": {"python": ["3.12", "3.13"]},
        }))
        self.config.chmod(0o600)
        if os.geteuid() == 0:
            self.root.chmod(0o711)
            self.repo.chmod(0o755)
            config = json.loads(self.config.read_text())
            self.config.write_text(json.dumps({**config, "reader": "nobody"}))
        self.builder = self.recipe / "build"
        self.builder.write_text("""#!/bin/sh
set -eu
mkdir -p "$1/guest/test"
cat "$1/source/dependencies.lock" > "$1/guest/test/profile.toml"
""")
        self.builder.chmod(0o700)
        self.git("init", "-q")
        self.lock = self.repo / "dependencies.lock"
        self.lock.write_text("first")
        self.commit()

    def git(self, *args):
        return subprocess.check_output(["git", "-c", "user.name=CI", "-c",
                                        "user.email=ci@example.org", *args],
                                       cwd=self.repo, text=True).strip()

    def commit(self):
        self.git("add", ".")
        self.git("commit", "-qm", "test")
        self.sha = self.git("rev-parse", "HEAD")

    def get(self, version="3.12", error=None):
        data = {"schema": 1, "commit": self.sha, "environment": {"python": version}}
        out = subprocess.run([sys.executable, "-IB", SCRIPT, self.config], input=json.dumps(data),
                             text=True, capture_output=True, check=False)
        if error:
            self.assertNotEqual(out.returncode, 0)
            self.assertIn(error, out.stderr)
            self.assertEqual(out.stdout, "")
            return
        self.assertEqual(out.returncode, 0, out.stderr)
        result = json.loads(out.stdout)
        self.assertEqual(result["commit"], self.sha)
        return Path(result["profile"])

    def test_reject_unsafe_operator_paths_and_missing_profiles(self):
        self.root.chmod(0o777)
        self.get(error="unsafe ancestor")
        self.root.chmod(0o700)
        config = json.loads(self.config.read_text())
        self.config.write_text(json.dumps({**config, "profiles": []}))
        self.get(error="invalid profile list")
        self.config.write_text(json.dumps({**config, "profiles": [".."]}))
        self.get(error="invalid profile list")
        self.assertEqual(list(self.pool.iterdir()), [])

    def test_limits_apply_before_eof(self):
        read = runpy.run_path(str(SCRIPT))["bounded_read"]
        reader, writer = os.pipe()
        with os.fdopen(reader, "rb"), os.fdopen(writer, "wb"):
            os.write(writer, b"abcd")
            with self.assertRaisesRegex(ValueError, "input too large"):
                read(reader, 3, 1)
            with self.assertRaisesRegex(ValueError, "read timed out"):
                read(reader, 3, 0.02)

    def test_select_by_content(self):
        first = self.get()
        (self.repo / "code").write_text("new")
        self.commit()
        self.lock.write_text("second")
        self.assertEqual(first, self.get())
        self.commit()
        second = self.get()
        self.assertNotEqual(first, second)
        self.assertEqual(second.read_text(), "second")
        third = self.get("3.13")
        self.assertNotEqual(third, second)
        self.builder.write_text(self.builder.read_text() + "# new recipe\n")
        self.assertNotEqual(third, self.get("3.13"))
        self.assertEqual(first.read_text(), "first")

    def test_fail_closed(self):
        profile = self.get()
        self.get("3.11", error="unsupported environment")
        profile.write_text("changed")
        self.get(error="profile has changed")
        self.builder.write_text("#!/bin/sh\nexit 1\n")
        self.get(error="non-zero exit")
        self.assertEqual(len(list(self.pool.glob("*.json"))), 1)
        self.lock.unlink()
        self.lock.symlink_to("/etc/passwd")
        self.commit()
        self.get(error="unsafe input")
        self.sha = "0" * 40
        self.get(error="not the tracked tip")


if __name__ == "__main__":
    unittest.main()
