"""CLI smoke tests for the optional static input comparison."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

TOOL = Path(__file__).resolve().parents[1] / "scripts" / "compare-inputs.py"


class Compare(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root / "source"
        self.repo.mkdir()
        self.before = self.root / "before.toml"
        self.after = self.root / "after.toml"
        self.before.write_text('[jobs.build]\ncommand="false"\ninputs=["."]\n')
        self.after.write_text('[jobs.build]\ncommand="false"\ninputs=["src","src/a"]\n'
                              '[jobs.empty]\ncommand="false"\ninputs=[]\n')
        self.git("init", "-q", "-b", "main")
        (self.repo / "src").mkdir()
        (self.repo / "src/a").write_text("a")
        self.commit()

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
             "-c", "commit.gpgSign=false", "-c", "core.hooksPath=/dev/null", *args],
            cwd=self.repo, env=dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1"),
        )

    def commit(self):
        self.git("add", ".")
        self.git("commit", "--allow-empty", "-qm", "test")

    def compare(self, *args, success=True):
        result = subprocess.run(
            [sys.executable, TOOL, self.before, self.after, "--repo", self.repo, *args],
            capture_output=True, text=True,
        )
        self.assertEqual(result.returncode == 0, success, result.stderr)
        if success:
            return json.loads(result.stdout)

    def test_literal_boundaries_rename_and_empty_commit(self):
        (self.repo / "src-other").write_text("b")
        self.commit()
        self.git("mv", "src/a", "moved\nname")
        self.commit()
        (self.repo / "src").mkdir(exist_ok=True)
        (self.repo / "src/a").write_text("new")
        (self.repo / "src/b").write_text("other")
        self.commit()
        self.commit()
        info = self.compare("--details")
        self.assertEqual(info["first_parent_changes"], 4)
        self.assertEqual(info["baseline"]["changes_touching_all"], 3)
        self.assertEqual(info["candidate"]["by_job"], {"build": 2, "empty": 0})
        self.assertEqual(len(info["changes"]), 4)
        self.assertEqual(self.compare("--prefix", "build", "--count", "2")
                         ["candidate"]["changes_touching_all"], 1)
        self.assertEqual(self.git("status", "--porcelain"), b"")

    def test_first_parent_merge_and_mode(self):
        self.git("checkout", "-qb", "side")
        (self.repo / "src/a").chmod(0o755)
        self.git("update-index", "--chmod=+x", "src/a")
        self.git("commit", "-qm", "executable")
        self.git("checkout", "-q", "main")
        self.git("merge", "--no-ff", "-qm", "merge", "side")
        result = self.compare()
        self.assertEqual(result["first_parent_changes"], 1)
        self.assertEqual(result["candidate"]["by_job"]["build"], 1)

    def test_yaml_default_scope(self):
        try:
            import yaml  # noqa: F401
        except ImportError:
            self.skipTest("PyYAML is optional")
        self.after = self.root / "pipeline.yml"
        self.after.write_text("tasks: {test: {run: 'false'}}")
        (self.repo / "other").write_text("new")
        self.commit()
        self.assertEqual(self.compare()["candidate"]["by_job"], {"test": 1})

    def test_invalid_inputs_and_history(self):
        self.compare(success=False)
        self.commit()
        self.compare("--count", "0", success=False)
        self.compare("--prefix", "missing", success=False)
        self.after.write_text('[jobs.bad]\ncommand="x"\ninputs=["../escape"]\n')
        self.compare(success=False)


if __name__ == "__main__":
    unittest.main()
