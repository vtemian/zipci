"""Offline end-to-end test. Usage: python3 tests/github_cli.py /path/to/zipci"""
import argparse
import contextlib
import hashlib
import hmac
import http.client
import http.server
import json
import os
from pathlib import Path
import secrets
import select
import shutil
import subprocess
import sys
import tempfile
import threading
import time


def wait_for(predicate):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if result := predicate():
            return result
        time.sleep(0.06)
    raise AssertionError("timed out waiting for the worker")


def adapters(root, port):
    # No production URL or protocol override. Replace only the command-line
    # transports. All Git operations use a real repository with networking off.
    bin_dir = root / "bin"
    bin_dir.mkdir()
    preamble = f"""#!{sys.executable} -I
from pathlib import Path
import os, sys
root = Path({str(root)!r})
args = sys.argv[1:]
if "GH_TOKEN" in os.environ or "GITHUB_TOKEN" in os.environ:
    (root / "leaked").touch()
    sys.exit(1)
"""
    (bin_dir / "git").write_text(preamble + f"""
import time
if "ls-remote" in args:
    assert args[-2:] == ["git@github.com:demo/app.git", "refs/heads/main"]
    assert "StrictHostKeyChecking=yes" in os.environ["GIT_SSH_COMMAND"]
    args[-2] = str(root / "repo")
if "fetch" in args:
    assert args[-2] == "git@github.com:demo/app.git"
    assert args[-1] in ("+refs/heads/main:refs/zipci/incoming", "+refs/pull/7/head:refs/zipci/incoming")
    args[-2] = str(root / "repo")
    with (root / "fetches").open("a") as f:
        print("fetch", file=f)
    if (root / "hold").exists():
        (root / "started").write_text(str(os.getpid()))
        time.sleep(30)
os.environ["GIT_ALLOW_PROTOCOL"] = "file"
os.execv({shutil.which("git")!r}, ["git", *args])
""")
    (bin_dir / "curl").write_text(preamble + f"""
assert args[0] == "--disable" and args[args.index("--config")+1] == "-" and "-L" not in args
assert args[args.index("--proto")+1] == "=https"
assert args[-1].startswith("https://api.github.com/repos/demo/app")
for name in ("token", "admin", "secret"):
    assert all((root / name).read_text().strip() not in a for a in args)
# Use the actual curl config parser and HTTP body transport against loopback.
args[args.index("--proto")+1] = "=http"
args[-1] = "http://127.0.0.1:{port}" + args[-1][len("https://api.github.com"):]
os.execv({shutil.which("curl")!r}, ["curl", *args])
""")
    for path in bin_dir.iterdir():
        path.chmod(0o700)
    return dict(os.environ, PATH=str(bin_dir) + os.pathsep + os.environ["PATH"],
                GH_TOKEN="canary", GITHUB_TOKEN="canary")


def test(binary, root, kvm_profile=None):
    key, token = secrets.token_hex(32), secrets.token_hex(24)
    repo, config = root / "repo", root / "github.toml"
    profile, state = root / "profile", root / "state"
    state.mkdir(mode=0o700)
    repo.mkdir()

    def git(*args):
        return subprocess.check_output(
            ["git", "-c", "user.email=test@example.invalid", "-c", "user.name=Test",
             "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgSign=false", *args],
            cwd=repo, text=True, env=dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull,
                                         GIT_CONFIG_NOSYSTEM="1", GIT_ALLOW_PROTOCOL="file")
        ).strip()

    git("init", "--quiet", "-b", "main")
    command = ("test -c /dev/null && echo guest-ready" if kvm_profile
               else f"touch {root}/should-not-execute")
    (repo / "zipci.toml").write_text(
        f'[jobs.sample]\ncommand="{command}"\ninputs=[]\ncache=true\n'
    )
    if not kvm_profile:
        with (repo / "zipci.toml").open("a") as pipeline:
            pipeline.write("[jobs.verify]\ncommand='true'\ninputs=[]\nneeds=['sample']\ncache=true\n")
            pipeline.write("[jobs.other]\ncommand='true'\ninputs=[]\ncache=true\n")
    git("add", "zipci.toml")
    git("commit", "-qm", "test")
    sha = git("rev-parse", "HEAD")
    git("update-ref", "refs/pull/7/head", sha)
    profile.write_text(f"id='{'a' * 64}'\nfirecracker='absent'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n")
    profile.chmod(0o600)
    def seed(scope):
        cache = state / "caches" / scope
        # The second plan resolves the job waiting for the producer digest.
        for _ in range(2):
            plan = json.loads(subprocess.check_output(
                [binary, "plan", "--repo", repo, "--profile", profile, "--state", cache]
            ))
            for job in plan["jobs"].values():
                if job["status"] == "miss":
                    obj = cache / "objects" / job["key"]
                    (obj / "outputs").mkdir(parents=True)
                    (obj / "digest").write_text(hashlib.sha256(b"").hexdigest())

    if kvm_profile:
        profile = kvm_profile
    else:
        seed("push")
    admin = secrets.token_hex(24)
    hooks = []
    for name, value in [("secret", key), ("token", token), ("admin", admin)]:
        path = root / name
        path.write_text(value + "\n")
        path.chmod(0o600)

    statuses, seen, rejected = [], [], []
    identity = {"full_name": "demo/app"}
    push = dict(repository=identity, ref="refs/heads/main", after=sha, deleted=False,
                handler="touch should-not-execute", repository_url="file:///ignored")
    pr = dict(number=7, state="open", draft=False, base=dict(ref="main", repo=identity),
              head=dict(sha=sha, repo=identity))
    approval = dict(id=99, commit_id=sha, user=dict(id=42), state="approved")
    event = dict(action="submitted", repository=identity, pull_request=pr, review=approval)
    live = dict(approval, state="APPROVED")

    class Api(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def reply(self, body, status):
            expected = admin if self.path.startswith("/repos/demo/app/hooks") else token
            assert self.headers["Authorization"] == f"Bearer {expected}"
            self.send_response(status)
            self.end_headers()
            self.wfile.write(json.dumps(body).encode())

        def do_GET(self):
            if self.path == "/repos/demo/app":
                return self.reply(identity, 200)
            if self.path == "/repos/demo/app/hooks?per_page=100&page=1":
                return self.reply(hooks, 200)
            seen.append(self.path)
            if (root / "outage").exists():
                return self.reply({}, 503)
            self.reply({"/repos/demo/app/pulls/7": pr,
                        "/repos/demo/app/pulls/7/reviews/99": live}[self.path], 200)

        def do_POST(self):
            data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path == "/repos/demo/app/hooks":
                assert not hooks
                assert data["config"] == {"url": "https://ci.example.org/github", "content_type": "json",
                                          "insecure_ssl": "0", "secret": key}
                assert data["events"] == ["push", "pull_request_review"]
                hooks.append(dict(data, id=22))
                return self.reply(hooks[0], 201)
            assert self.path == f"/repos/demo/app/statuses/{sha}"
            statuses.append((data["context"], data["state"]))
            if data["state"] == "pending" and (root / "dismiss-pending").exists():
                live["state"] = "DISMISSED"
            if data["state"] == "success" and (root / "reject-terminal").exists():
                rejected.append(data["description"])
                return self.reply({}, 503)
            self.reply({}, 201)

    def cli(action, *args, fail=False, environ=None):
        result = subprocess.run([binary, "server", "github", action, "--config", config,
                                 "--json", *map(str, args)], text=True, capture_output=True, env=environ)
        assert bool(result.returncode) == fail, (result.stderr, result.stdout)
        assert all(s not in result.stdout + result.stderr for s in (key, token, admin))
        document = json.loads(result.stdout)
        assert document["ok"] != fail, document
        if fail:
            assert document["error"] and key not in result.stdout and token not in result.stdout
        return document

    def phase(run_id, expected, sent=True):
        def ready():
            r = cli("list")["runs"][run_id - 1]
            if r["phase"] not in ("queued", "running", "cancelling"):
                assert r["phase"] == expected, (r, cli("logs", "--id", run_id))
                return r if r["status_sent"] == sent else None
        return wait_for(ready)

    @contextlib.contextmanager
    def listener():
        with subprocess.Popen([binary, "server", "github", "serve", "--config", config],
                              env=env, cwd=root, stderr=subprocess.PIPE, text=True) as proc:
            try:
                assert select.select([proc.stderr], [], [], 6)[0]
                line = proc.stderr.readline().strip()
                assert line.startswith("Listening for GitHub events on 127.0.0.1:"), line
                yield int(line.rsplit(":", 1)[1])
            finally:
                proc.terminate()
                try:
                    output = proc.communicate(timeout=6)[1]
                except subprocess.TimeoutExpired:
                    proc.kill()
                    raise
                assert proc.returncode == 0 and token not in output and key not in output, output

    def send(payload, expected, kind="push", changed=False):
        body = json.dumps(payload).encode()
        headers = {"Content-Type": "application/json", "X-GitHub-Event": kind,
                   "X-GitHub-Delivery": secrets.token_hex(16),
                   "X-Hub-Signature-256": "sha256=" + hmac.digest(key.encode(), body, "sha256").hex()}
        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=4)) as conn:
            conn.request("POST", "/github", body + (b" " if changed else b""), headers)
            reply = conn.getresponse()
            reply.read()
            assert reply.status == expected, (reply.status, expected)

    setup = ["init", "--repo", "demo/app", "--branch", "main", "--state", state,
             "--listen", "127.0.0.1:0", "--secret-file", root / "secret",
             "--token-file", root / "token", "--profile", profile, "--approver", 42]
    assert cli(*setup, "--dry-run")["dry_run"] and not config.exists()
    assert cli(*setup)["created"] and not cli(*setup)["created"]
    config.chmod(0o644)
    cli("list", fail=True)
    config.chmod(0o600)
    if not kvm_profile:
        # A check must not create even the state directory.
        original = config.read_text()
        config.write_text(original.replace(str(state), str(root / "absent-state")))
        checked = cli("check")
        assert checked["profile_id"] == "a" * 64 and not checked["online"]
        assert checked["events"] == ["push", "pull_request_review"]
        assert key not in str(checked) and token not in str(checked)
        assert not (root / "absent-state").exists()
        config.write_text(original)
        (root / "secret").write_text(token)
        cli("check", fail=True)
        (root / "secret").write_text(key)
        (root / "token").chmod(0o644)
        cli("check", fail=True)
        (root / "token").chmod(0o600)
        assert not (state / "runs.json").exists()
    cli("logs", "--id", 42, fail=True)
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Api) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = adapters(root, server.server_port)
        online = cli("check", "--online", environ=env)
        assert online["branch_sha"] == sha and online["online"]
        assert online["last_ping"] is None and not online["listener_active"]
        endpoint = "https://ci.example.org/github"
        for bad in ["http://ci.example.org/github", "https://me:password@ci.example.org/github",
                    endpoint + "?secret=bad", endpoint + "/.."]:
            cli("connect", "--url", bad, "--dry-run", fail=True, environ=env)
        assert cli("connect", "--url", endpoint, "--dry-run", environ=env)["dry_run"]
        cli("connect", "--url", endpoint, "--admin-token-file", root / "token", fail=True, environ=env)
        assert not hooks
        connect = ["connect", "--url", endpoint, "--admin-token-file", root / "admin"]
        with listener() as port:
            result = cli(*connect, environ=env)
            assert result["created"] and result["hook_id"] == 22 and not result["delivery_verified"]
            assert not cli(*connect, environ=env)["created"]
            hooks[0]["active"] = False
            cli(*connect, fail=True, environ=env)
            assert len(hooks) == 1 and not hooks[0]["active"]
            hooks[0]["active"] = True
            ping = dict(repository=identity, hook_id=22)
            send(ping, 401, "ping", changed=True)
            send(dict(ping, repository={"full_name": "other/repo"}), 400, "ping")
            assert cli("check")["last_ping"] is None
            send(ping, 204, "ping")
            health = cli("check")
            assert health["last_ping"]["hook_id"] == 22 and health["listener_active"]
            send(push, 401, changed=True)
            send(dict(push, repository={"full_name": "other/app"}), 204)
            send(dict(push, ref="refs/heads/feature"), 204)
            send(dict(push, deleted=True), 204)
            send(dict(push, after="--upload-pack=bad"), 400)
            review = "pull_request_review"
            send(event, 204, "pull_request")
            for bad in [dict(pr, draft=True), dict(pr, state="closed"),
                        dict(pr, head=dict(sha=sha, repo={"full_name": "fork/app"})),
                        dict(pr, base=dict(ref="untrusted", repo=identity))]:
                send(dict(event, pull_request=bad), 204, review)
            for bad in [dict(approval, user=dict(id=9)), dict(approval, state="dismissed"),
                        dict(approval, commit_id="a" * 40)]:
                send(dict(event, review=bad), 204, review)
            assert not cli("list")["runs"]
            send(push, 202)
            send(push, 204)
            phase(1, "success")
            detail = cli("show", "--id", 1)
            assert detail["run"]["context"] == "zipci/push" and detail["report"]["commit"] == sha
            assert detail["report"]["jobs"]["sample"]["status"] == ("executed" if kvm_profile else "hit")
            assert "guest-ready" not in str(detail)
            push_log = cli("logs", "--id", 1)["log"]
            if kvm_profile:
                assert "cache miss" in push_log and "guest-ready" in push_log
            else:
                assert "cache hit" in push_log
            assert statuses == [("zipci/push", "pending"), ("zipci/push", "success")]
            send(dict(push, after="b" * 40), 202)
            assert phase(2, "stale", sent=False)["failure_stage"] == "fetch"
            assert cli("show", "--id", 2)["report"] is None
            send(event, 202, review)
            # A PR cannot consume a push cache hit even for the same SHA.
            expected = "success" if kvm_profile else "failure"
            phase(3, expected)
            assert statuses[2:] == [("zipci/pull-request", "pending"), ("zipci/pull-request", expected)]
            assert len(seen) == 6  # Before fetch, after fetch and after posting pending.
            if kvm_profile:
                pr_log = cli("logs", "--id", 3)["log"]
                assert "cache miss" in pr_log and "guest-ready" in pr_log
            else:
                assert cli("show", "--id", 3)["report"]["jobs"]["sample"]["status"] == "failed"
                seed("pr-7")
            assert cli("rerun", "--id", 3)["run"]["rerun_of"] == 3
            phase(4, "success")
            assert "cache hit" in cli("logs", "--id", 4)["log"]
            live["state"] = "DISMISSED"
            cli("rerun", "--id", 4)
            phase(5, "stale", sent=False)
            assert len(statuses) == 6

            (root / "hold").touch()
            cli("rerun", "--id", 1)
            wait_for((root / "started").exists)
            cli("rerun", "--id", 6, fail=True)
            cli("rerun", "--id", 1)
            assert cli("cancel", "--id", 7)["run"]["phase"] == "cancelled"
            assert cli("cancel", "--id", 6)["run"]["phase"] == "cancelling"
            phase(6, "cancelled")
            assert statuses[-1] == ("zipci/push", "error")
            try:
                os.kill(int((root / "started").read_text()), 0)
            except ProcessLookupError:
                pass
            else:
                raise AssertionError("cancelled fetch still running")
            phase(7, "cancelled", sent=False)
        assert not cli("check")["listener_active"]
        with listener() as port:
            send(push, 204)
            assert len(cli("list")["runs"]) == 7
            (root / "outage").touch()
            cli("rerun", "--id", 4)
            assert phase(8, "error")["failure_stage"] == "approval"
            assert statuses[-1] == ("zipci/pull-request", "error")
            assert not (state / "run-8.log").exists()
            (root / "outage").unlink()
            (root / "hold").unlink()

            # A previously valid approval disappears during the API request.
            # Resolve the pending status without ever spawning the runner.
            live["state"] = "APPROVED"
            (root / "dismiss-pending").touch()
            cli("rerun", "--id", 4)
            phase(9, "error")
            assert statuses[-2:] == [("zipci/pull-request", "pending"),
                                    ("zipci/pull-request", "error")]
            assert not (state / "run-9.log").exists()
            (root / "dismiss-pending").unlink()

            # A real terminal posting failure survives a listener restart.
            (root / "reject-terminal").touch()
            cli("rerun", "--id", 1)
            assert phase(10, "success", sent=False)["status_pending"]
            wait_for(lambda: len(rejected) == 3)
            assert all("#10" in description for description in rejected)

        (root / "reject-terminal").unlink()
        fetches = (root / "fetches").read_bytes()
        ledger = state / "runs.json"
        saved = json.loads(ledger.read_text())
        # Simulate a crash after persisting final phase and before posting.
        # Earlier attempts for this commit must not replace the latest status.
        for run_id in (1, 4, 9):
            saved["runs"][run_id - 1].update(status_sent=False, status_pending=True)
        ledger.write_text(json.dumps(saved))
        before = len(statuses)
        with listener() as port:
            assert not phase(10, "success")["status_pending"]
            assert not phase(9, "error")["status_pending"]
            assert not phase(1, "success", sent=False)["status_pending"]
            assert not phase(4, "success", sent=False)["status_pending"]
            assert not phase(7, "cancelled", sent=False)["status_pending"]
        assert statuses[before:] == [("zipci/push", "success"),
                                    ("zipci/pull-request", "error")]

        # An interrupted runner is never executed again just to recover status.
        cli("rerun", "--id", 1)
        saved = json.loads(ledger.read_text())
        saved["runs"][-1]["phase"] = "running"
        ledger.write_text(json.dumps(saved))
        before = len(statuses)
        with listener() as port:
            assert phase(11, "error")["failure_stage"] == "interrupted"
            assert not phase(11, "error")["status_pending"]
        assert statuses[before:] == [("zipci/push", "error")]
        assert (root / "fetches").read_bytes() == fetches

        # Change only a throwaway policy file. A real KVM profile is immutable.
        if not kvm_profile:
            with listener() as port:
                profile.chmod(0o666)
                cli("rerun", "--id", 1)
                assert phase(12, "error")["failure_stage"] == "policy"
                assert not (state / "run-12.log").exists()
                profile.chmod(0o600)
                cli("rerun", "--id", 1, "--target", "missing", fail=True)
                # Exercise the real client and server dispatchers on either
                # side of a local stand-in for the SSH login.
                ssh = root / "bin/ssh"
                ssh.write_text(f"""#!{sys.executable} -I
import json, os, sys
args = sys.argv[sys.argv.index("--")+1:]
assert args[:2] == ["fixture", "/usr/bin/zipci"]
if args[2] == "doctor":
    print(json.dumps(dict(ok=True, version={subprocess.check_output([binary, "--version"], text=True).split()[1]!r},
                         role="server", profile=dict(id="a"*64, fixed_root=False, writable_root=False))))
else:
    assert args[2:4] == ["server", "github"]
    os.execv({str(binary)!r}, ["zipci", *args[2:]])
""")
                ssh.chmod(0o700)
                client_env = dict(env, HOME=str(root))
                subprocess.check_output([binary, "client", "setup", "--host", "fixture", "--profile", profile,
                                         "--name", "team", "--json"], env=client_env)

                def client(action, *args):
                    return json.loads(subprocess.check_output(
                        [binary, "client", "github", action, "--connection", "team",
                         "--config", config, "--json", *args], env=client_env))

                assert client("check")["matches_connection"]
                retry = client("rerun", "--id", "1", "--target", "verify")["run"]
                assert retry["job"] == "verify" and retry["context"] == "zipci/push/verify"
                phase(13, "success")
                assert statuses[-2:] == [("zipci/push/verify", "pending"), ("zipci/push/verify", "success")]
                assert list(client("show", "--id", "13")["report"]["jobs"]) == ["sample", "verify"]
                assert client("rerun", "--id", "13")["run"]["job"] == "verify"
                phase(14, "success")
        server.shutdown()
    assert not (root / "leaked").exists() and not (root / "should-not-execute").exists()
    for path in [state / "runs.json", *state.glob("run-*.log"), *state.glob("run-*.json")]:
        contents = path.read_text()
        assert token not in contents and key not in contents
    print("Signed push, PR approval rechecks, isolated cache, status recovery, logs, cancellation and reruns passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--kvm-profile", type=Path, help="restore two fresh guests on a trusted worker")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        test(args.binary.resolve(), Path(tmp).resolve(),
             args.kvm_profile.resolve(strict=True) if args.kvm_profile else None)
