"""Run with Python 3.11+ and PyYAML from the project root."""
from pathlib import Path
import subprocess
import sys
import tomllib
import unittest


IMPORTER = Path(__file__).resolve().parents[1] / "scripts" / "import-actions.py"
FLOW = """
on: push
jobs:
  compile:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: make
  publish:
    runs-on: ubuntu-latest
    needs: compile
    steps:
      - run: echo example
"""


class ImportTest(unittest.TestCase):
    def invoke(self, *args):
        return subprocess.run([sys.executable, str(IMPORTER), "-", *args],
                              input=FLOW, text=True, capture_output=True)

    def test_scopes_and_opt_in(self):
        result = self.invoke("--input", "compile=src", "--input", "compile=Makefile",
                             "--cache-job", "compile")
        self.assertEqual(result.returncode, 0, result.stderr)
        jobs = tomllib.loads(result.stdout)["jobs"]
        self.assertEqual(jobs["compile"]["inputs"], ["Makefile", "src"])
        self.assertTrue(jobs["compile"]["cache"])
        self.assertEqual(jobs["publish"]["needs"], ["compile"])
        self.assertEqual(jobs["publish"]["inputs"], ["."])
        self.assertFalse(jobs["publish"]["cache"])

    def test_rejects_bad_job_or_path(self):
        for flag, value in (("--cache-job", "typo"), ("--input", "typo=src"),
                            ("--input", "compile=../secret"), ("--input", "compile=")):
            with self.subTest(value=value):
                result = self.invoke(flag, value)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
