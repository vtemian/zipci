#!/usr/bin/env python3
"""Exercise a trusted worker pool with a disposable repository and cache."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

PIPELINE = """
[jobs.example]
inputs = []
command = 'cat "$ZIPCI_TEST" > "$ZIPCI_OUT/value"'
cache = true
discover = {dir="checks", suffix=".txt"}

[jobs.join]
inputs = []
needs = ["example"]
command = 'cat "$ZIPCI_DEPS"/example__*/value | sort > "$ZIPCI_OUT/summary"'
cache = true
"""


def check(condition, message):
    if not condition:
        raise SystemExit(message)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workers", required=True, help="trusted worker inventory")
    parser.add_argument("--profile", required=True, help="matching coordinator manifest")
    parser.add_argument("--zipci", default="zipci")
    args = parser.parse_args()
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
    with tempfile.TemporaryDirectory(prefix="zipci-workers-") as tmp:
        root = Path(tmp)
        repo = root / "repo"
        tests = repo / "checks"
        tests.mkdir(parents=True)
        (repo / "zipci.toml").write_text(PIPELINE)
        (tests / "a.txt").write_text("one\n")
        (tests / "b.txt").write_text("two\n")

        def git(*argv):
            subprocess.run(["git", "-C", repo, "-c", "core.hooksPath=/dev/null",
                            "-c", "user.name=ZipCI", "-c", "user.email=smoke@example.invalid",
                            "-c", "commit.gpgSign=false", *argv], env=env, check=True)

        def run(label, expected, contents):
            report = root / f"{label}.json"
            artifacts = root / label
            subprocess.run([args.zipci, "run", "--repo", repo, "--state", root / "state",
                            "--workers", args.workers, "--profile", args.profile,
                            "--artifacts", artifacts, "--report", report],
                           env=env, check=True)
            data = json.loads(report.read_bytes())
            jobs = data["jobs"]
            members = data["suites"]["example"]
            check(len(members) == 2 and set(members + ["join"]) == set(jobs),
                  f"{label} unexpected suite expansion")
            check(data["passed"] and data["executed"] == expected
                  and data["hits"] == 3 - expected, f"{label} wrong cache counts")
            ran = [j for j in jobs.values() if j["status"] == "executed"]
            check(len(ran) == expected and all(j.get("worker") for j in ran),
                  f"{label} missing worker assignments")
            check((artifacts / "join/summary").read_text() == contents,
                  f"{label} unexpected combined output")
            print(label, data["hits"], "hits, workers", [j["worker"] for j in ran])

        git("init", "-q")
        git("add", "zipci.toml", "checks")
        git("commit", "-qm", "Create two checks")
        run("cold", 3, "one\ntwo\n")
        run("warm", 0, "one\ntwo\n")
        (tests / "a.txt").write_text("new\n")
        git("commit", "-qam", "Edit one check")
        run("changed", 2, "new\ntwo\n")


if __name__ == "__main__":
    main()
