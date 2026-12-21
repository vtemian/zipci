"""A local foreground command, a real job failure and an interrupted launcher."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def test(binary, root):
    config = root / "repo.toml"
    config.write_text(f"""record_only=true
repo="demo/app"
branch="main"
listen="127.0.0.1:0"
state="{root}/state"
retention_attempts=1
""")
    config.chmod(0o600)
    env = dict(os.environ, GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0="safe.directory",
               GIT_CONFIG_VALUE_0=str(root), GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
    opts = dict(cwd=root, env=env)

    def git(*args):
        return subprocess.check_output(["git", "-c", "user.name=Test", "-c", "core.hooksPath=/dev/null",
                                        "-c", "user.email=test@example.invalid", *args], **opts).decode().strip()

    git("init", "--quiet", "-b", "main")
    (root / "zipci.toml").write_text('[jobs.sample]\ncommand="true"\ninputs=[]\n')
    git("add", "zipci.toml")
    git("commit", "-qm", "test")
    sha = git("rev-parse", "HEAD")
    (root / "profile").write_text(f"id='{'a' * 64}'\nfirecracker='absent'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n")

    def cli(action, *args, code=0):
        proc = subprocess.run([binary, "server", "github", action, "--config", config, *args],
                              **opts, capture_output=True, timeout=10)
        assert proc.returncode == code, proc.stderr
        if proc.stdout:
            return json.loads(proc.stdout)

    def detail(i):
        return cli("history", "--json", "--id", str(i))

    run = ["--sha", sha, "--"]
    cli("record", "--sha", "bad", "--", "true", code=1)
    cli("record", "--recover", *run, "true", code=1)
    cli("record", *run, "/bin/sh", "-ec",
        'test "$GIT_CONFIG_VALUE_0" = "$PWD"; echo hello; echo "$1" >&2; exit 7',
        "test", "--literal argument", code=7)
    assert detail(1)["phase"] == "failure"
    logs = cli("logs", "--id", "1", "--job", "@runner", "--json")
    assert logs["done"] and logs["text"] == "hello\n--literal argument\n"
    cli("record", *run, binary, "run", "--repo", root, "--rev", sha,
        "--profile", "profile", "--state", "cache", code=1)
    assert detail(1)["data_expired"] and not (root / "state/attempts/1").exists()
    assert detail(2)["jobs"][0]["status"] == "failed"
    assert "job sample" in cli("logs", "--id", "2", "--job", "sample", "--json")["text"]
    cli("record", *run, "true")
    assert detail(3)["phase"] == "success"
    cli("rerun", "--id", "3", code=1)

    script = """import time, pathlib
pathlib.Path('active').touch()
for _ in range(500):
    if pathlib.Path('done').exists(): break
    time.sleep(.02)
"""
    with subprocess.Popen([binary, "server", "github", "record", "--config", config,
                           *run, sys.executable, "-Ic", script], **opts) as child:
        try:
            for _ in range(250):
                if (root / "active").exists():
                    break
                time.sleep(.02)
            assert (root / "active").exists()
            child.kill()
            child.wait()
            cli("record", "--recover", code=1)
            assert detail(4)["phase"] == "running"
        finally:
            (root / "done").touch()
    for _ in range(100):
        try:
            cli("record", "--recover")
            break
        except AssertionError:
            time.sleep(.02)
    assert detail(4)["phase"] == "error"
    cli("record", "--recover")
    runs = cli("history", "--json")["runs"]
    assert len(runs) == 4 and all(r["finished"] and not r["status_pending"]
                                  and not r["status_sent"] for r in runs)


with tempfile.TemporaryDirectory() as tmp:
    test(Path(sys.argv[1]).resolve(), Path(tmp).resolve())
