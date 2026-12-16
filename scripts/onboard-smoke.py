#!/usr/bin/env python3
"""Exercise the public client against a trusted, prepared test worker."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

WORKFLOW = """on: push
jobs:
  web:
    runs-on: ubuntu-latest
    services:
      postgres: {image: "postgres:16"}
      redis: {image: "redis:7"}
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with: {python-version: "3.12"}
      - uses: actions/setup-node@v4
        with: {node-version: "22"}
      - uses: astral-sh/setup-uv@v6
        with: {version: "0.8.22"}
      - run: |
          test "$(redis-cli incr jobs)" = 1
          test "$(psql -Atc 'SELECT 42')" = 42
          node -e 'if (2 + 2 !== 4) process.exit(1)'
          python -m pip install -r requirements.txt
          python -c 'import idna; assert idna.__version__ == "3.10"'
  native:
    runs-on: ubuntu-latest
    services:
      redis: {image: "redis:7"}
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-go@v5
        with: {go-version: "1.22"}
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with: {toolchain: "1.91"}
      - run: |
          test "$(redis-cli incr jobs)" = 1
          rustc hello.rs -o hello
          test "$(./hello)" = "ready"
          test "$(go run hello.go)" = "ready"
"""
LOCK = "idna==3.10 --hash=sha256:946d195a0d259cbba61165e88e65941f16e9b36ea6ddb97f00452bae8b1287d3\n"


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", required=True, help="trusted SSH worker alias")
    parser.add_argument("--program", default="/usr/bin/zipci")
    parser.add_argument("--zipci", default="zipci")
    parser.add_argument("--preview", action="store_true", help="no SSH or VM execution")
    args = parser.parse_args()
    binary = shutil.which(args.zipci)
    require(binary, "ZipCI executable not found")
    cli = str(Path(binary).resolve())
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder)
        repo = root / "repo"
        workflow = Path(".github/workflows/test.yml")
        (repo / workflow.parent).mkdir(parents=True)
        (repo / workflow).write_text(WORKFLOW)
        (repo / "requirements.txt").write_text(LOCK)
        (repo / "hello.go").write_text('package main\nimport "fmt"\nfunc main(){fmt.Println("ready")}\n')
        (repo / "hello.rs").write_text('fn main(){println!("ready");}\n')
        environment = dict(os.environ, HOME=str(root), GIT_CONFIG_NOSYSTEM="1")
        for key in list(environment):
            if key.startswith("GIT_") and key != "GIT_CONFIG_NOSYSTEM":
                del environment[key]

        def execute(*words):
            return subprocess.check_output(words, cwd=repo, env=environment, timeout=3600)

        def client(action, *words):
            return json.loads(execute(cli, "client", action, *words, "--json"))

        execute("git", "init", "-q")
        execute("git", "add", ".")
        execute("git", "-c", "user.name=Smoke", "-c", "user.email=smoke@example.invalid",
                "commit", "-qm", "fixture")
        cache = ["--cache-job", "native", "--cache-job", "web"]
        options = ["--host", args.host, "--program", args.program, "--dependencies", *cache]
        preview = client("onboard", "--dry-run", *options)
        tools = ["go", "node", "postgres", "python", "redis", "rust", "uv"]
        require(preview["environment"]["tools"] == tools, "missing tools in preview")
        require(not (repo / "zipci.toml").exists(), "preview wrote the pipeline")
        if args.preview:
            print(json.dumps(preview["environment"], sort_keys=True))
            return
        first = client("onboard", "--verify", *options)
        require(first["status"] == "worker_verified", "worker inventory incomplete")
        again = client("onboard", "--host", args.host, "--program", args.program, "--dependencies")
        require(again["connection"] == first["connection"] and
                again["environment"]["worker"]["created"] is False, "snapshot was not reused")
        parity = client("migration", "--workflow", workflow, "--pipeline", "zipci.toml",
                        "--environment", *cache)
        require(parity["status"] == "matches", "workflow conversion drifted")
        reports = []
        for expected in [2, 0]:
            result = client("run", "--connection", first["connection"], "--jobs", "2",
                            "--pipeline", "zipci.toml")
            require(result["passed"] and result["executed"] == expected and
                    result["hits"] == 2 - expected, "unexpected execution or cache result")
            reports.append({k: result[k] for k in ("elapsed_ms", "executed", "hits")})
        print(json.dumps({"ok": True, "environment": first["environment"]["resolved"],
                          "reused": True, "parity": parity["status"], "runs": reports}))


if __name__ == "__main__":
    main()
