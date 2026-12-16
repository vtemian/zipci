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
          npm ci --ignore-scripts
          node -e 'if (!require("is-number")(42)) process.exit(1)'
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
          test "$(cargo run --locked --offline)" = "42"
          test "$(go run -mod=readonly hello.go)" = "ready"
"""
LOCK = "idna==3.10 --hash=sha256:946d195a0d259cbba61165e88e65941f16e9b36ea6ddb97f00452bae8b1287d3\n"


def lockfiles(repo):
    # The worker may fetch only these public, digest-pinned dependencies.
    (repo / "requirements.txt").write_text(LOCK)
    (repo / "go.mod").write_text("module example.invalid/test\n\ngo 1.22\n\nrequire golang.org/x/text v0.21.0\n")
    (repo / "go.sum").write_text(
        "golang.org/x/text v0.21.0 h1:zyQAAkrwaneQ066sspRyJaG9VNi/YJ1NfzcGB3hZ/qo=\n"
        "golang.org/x/text v0.21.0/go.mod h1:4IBbMaMmOPCJ8SecivzSH54+73PCFmPWxNTLm+vZkEQ=\n"
    )
    (repo / "hello.go").write_text(
        'package main\nimport "fmt"\nimport "golang.org/x/text/unicode/norm"\n'
        'func main(){fmt.Println(norm.NFC.String("ready"))}\n'
    )
    (repo / "Cargo.toml").write_text("""[package]
name = "fixture"
version = "0.1.0"
edition = "2021"
[dependencies]
itoa = "=1.0.19"
""")
    (repo / "Cargo.lock").write_text("""version = 4

[[package]]
name = "fixture"
version = "0.1.0"
dependencies = ["itoa"]

[[package]]
name = "itoa"
version = "1.0.19"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "3bd1574e617a9a6c1f8f8181bd7e841e1f20e4277607ef28945765188d6284d4"
""")
    (repo / "src").mkdir()
    (repo / "src/main.rs").write_text('fn main(){println!("{}", itoa::Buffer::new().format(42));}\n')
    package = {"name": "fixture", "version": "0.1.0", "dependencies": {"is-number": "7.0.0"}}
    dependency = {
        "version": "7.0.0",
        "resolved": "https://registry.npmjs.org/is-number/-/is-number-7.0.0.tgz",
        "integrity": "sha512-41Cifkg6e8TylSpdtTpeLVMqvSBEVzTttHvERD741+pnZ8ANv0004MRL43QKPDlK9cGvNp6NZWZUBlbGXYxxng==",
    }
    (repo / "package.json").write_text(json.dumps(package))
    (repo / "package-lock.json").write_text(json.dumps({
        "name": "fixture", "version": "0.1.0", "lockfileVersion": 3,
        "packages": {"": package, "node_modules/is-number": dependency},
    }))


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
        lockfiles(repo)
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
        require(len(preview["environment"]["lock_sha256"]) == 4, "expected four lockfiles")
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
