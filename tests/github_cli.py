"""Offline end-to-end test. Usage: python3 tests/github_cli.py /path/to/zipci"""
import argparse
import base64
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
if "fetch" in args:
    if (root / "https").exists():
        import base64
        assert args[-2] == "https://github.com/demo/app.git"
        assert os.environ["GIT_ALLOW_PROTOCOL"] == "https"
        assert "http.followRedirects=false" in args
        auth = os.environ["GIT_CONFIG_VALUE_0"].removeprefix("Authorization: Basic ")
        secret = (root / ("minted" if (root / "minted").exists() else "token")).read_text().strip()
        assert base64.b64decode(auth).decode() == "x-access-token:" + secret
        assert all(secret not in a and auth not in a for a in args)
    else:
        assert args[-2] == "git@github.com:demo/app.git"
    assert args[-1] in ("+refs/heads/main:refs/zipci/incoming", "+refs/pull/7/head:refs/zipci/incoming")
    args[-2] = str(root / "repo")
    with (root / "fetches").open("a") as f:
        print("fetch", file=f)
    if (root / "hold").exists():
        (root / "started").write_text(str(os.getpid()))
        time.sleep(30)
else:
    assert "GIT_CONFIG_VALUE_0" not in os.environ
os.environ["GIT_ALLOW_PROTOCOL"] = "file"
os.execv({shutil.which("git")!r}, ["git", *args])
""")
    (bin_dir / "curl").write_text(preamble + f"""
import http.client
assert args[0] == "--disable" and "@-" in args and "-L" not in args
assert args[args.index("--proto")+1] == "=https"
assert args[-1].startswith("https://api.github.com/repos/demo/app/") or args[-1] == "https://api.github.com/app/installations/77/access_tokens"
assert all((root / "token").read_text().strip() not in a for a in args)
auth = sys.stdin.read().strip().removeprefix("Authorization: ")
assert auth.startswith("Bearer ") and all(auth[7:] not in a for a in args)
conn = http.client.HTTPConnection("127.0.0.1", {port}, timeout=3)
payload = args[args.index("--data-binary")+1].encode() if "--data-binary" in args else None
conn.request(args[args.index("--request")+1], args[-1][len("https://api.github.com"):],
             payload, {{"Authorization": auth}})
response = conn.getresponse()
print(response.read().decode(), response.status, sep="\\n", end="")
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
    git("add", "zipci.toml")
    git("commit", "-qm", "test")
    sha = git("rev-parse", "HEAD")
    git("update-ref", "refs/pull/7/head", sha)
    profile.write_text(f"id='{'a' * 64}'\nfirecracker='absent'\nsnapshot='s'\nmemory='m'\nrootfs='r'\n")
    profile.chmod(0o600)
    plan = json.loads(subprocess.check_output(
        [binary, "plan", "--repo", repo, "--profile", profile, "--state", root / "missing"]
    ))

    def seed(scope):
        obj = state / "caches" / scope / "objects" / plan["jobs"]["sample"]["key"]
        (obj / "outputs").mkdir(parents=True)
        (obj / "digest").write_text(hashlib.sha256(b"").hexdigest())

    if kvm_profile:
        profile = kvm_profile
    else:
        seed("push")
    config.write_text(f"""repo='demo/app'
branch='main'
state='{state}'
listen='127.0.0.1:0'
secret_file='{root / "secret"}'
token_file='{root / "token"}'
profile='{profile}'
approvers=[42]
""")
    config.chmod(0o600)
    for name, value in [("secret", key), ("token", token)]:
        path = root / name
        path.write_text(value + "\n")
        path.chmod(0o600)

    for_web = root / "server.toml"
    dashboard_token = secrets.token_hex(32)
    (root / "dashboard-token").write_text(dashboard_token)
    for_web.write_text(f"""listen="127.0.0.1:0"
public_url="https://ci.example.org"
[repos]
demo="{config}"
[[tokens]]
file="{root}/dashboard-token"
write=["demo"]
""")
    for_web.chmod(0o600)
    (root / "dashboard-token").chmod(0o600)
    statuses, seen, rejected, links = [], [], [], []
    checks, updates, issued = {}, [], []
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
            if self.path != "/app/installations/77/access_tokens":
                assert self.headers["Authorization"] == "Bearer " + (issued[-1] if issued else token)
            self.send_response(status)
            self.end_headers()
            self.wfile.write(json.dumps(body).encode())

        def do_GET(self):
            if self.path.startswith("/repos/demo/app/check-runs/"):
                return self.reply(checks[int(self.path.rsplit("/", 1)[1])], 200)
            if self.path == f"/repos/demo/app/commits/{sha}/check-runs?app_id=42&filter=all&per_page=100":
                return self.reply(dict(check_runs=list(checks.values()), total_count=len(checks)), 200)
            seen.append(self.path)
            if (root / "outage").exists():
                return self.reply({}, 503)
            self.reply({"/repos/demo/app/pulls/7": pr,
                        "/repos/demo/app/pulls/7/reviews/99": live}[self.path], 200)

        def do_PATCH(self):
            assert self.path.startswith("/repos/demo/app/check-runs/")
            check = checks[int(self.path.rsplit("/", 1)[1])]
            data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert "head_sha" not in data and data["external_id"] == check["external_id"]
            updates.append(data)
            check.update(data)
            self.reply(check, 503 if len(updates) == 1 else 200)

        def do_POST(self):
            if self.path == "/app/installations/77/access_tokens":
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                assert body == dict(repositories=["app"], permissions=dict(
                    checks="write", contents="read", pull_requests="read"))
                scheme, jwt = self.headers["Authorization"].split()
                head, claims, sig = jwt.split(".")
                decode = lambda x: base64.urlsafe_b64decode(x + "==")
                assert scheme == "Bearer" and json.loads(decode(head))["alg"] == "RS256"
                data = json.loads(decode(claims))
                now = time.time()
                assert data["iss"] == "42" and now-90 < data["iat"] < now < data["exp"] <= now+600
                signature = root / "signature"
                signature.write_bytes(decode(sig))
                subprocess.run(["openssl", "dgst", "-sha256", "-verify", root / "pub",
                                "-signature", signature], input=(head+"."+claims).encode(),
                               check=True, capture_output=True)
                issued.append("ghs_" + secrets.token_hex(32))
                (root / "minted").write_text(issued[-1])
                end = time.gmtime(now + (120 if len(issued) == 1 else 3600))
                return self.reply(dict(token=issued[-1], expires_at=time.strftime("%Y-%m-%dT%H:%M:%SZ", end)), 201)
            if self.path == "/repos/demo/app/check-runs":
                data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                check_id = len(checks) + 300
                assert data["head_sha"] == sha and data["status"] == "in_progress"
                if not checks:
                    assert data["details_url"] == "https://ci.example.org/runs/demo/13"
                checks[check_id] = dict(data, id=check_id, app=dict(id=42))
                # Both the first create and update succeed but lose their responses.
                return self.reply(checks[check_id], 503 if check_id == 300 else 201)
            assert self.path == f"/repos/demo/app/statuses/{sha}"
            data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            statuses.append((data["context"], data["state"]))
            links.append(data.get("target_url"))
            if data["state"] == "pending" and (root / "dismiss-pending").exists():
                live["state"] = "DISMISSED"
            if data["state"] == "success" and (root / "reject-terminal").exists():
                rejected.append(data["description"])
                return self.reply({}, 503)
            self.reply({}, 201)

    def cli(action, *args, fail=False):
        result = subprocess.run([binary, "server", "github", action, "--config", config,
                                 "--json", *map(str, args)], text=True, capture_output=True)
        assert bool(result.returncode) == fail, (result.stderr, result.stdout)
        if not fail:
            return json.loads(result.stdout)

    def phase(run_id, expected, sent=True):
        def ready():
            r = cli("list")["runs"][run_id - 1]
            if r["phase"] not in ("queued", "running", "cancelling"):
                assert r["phase"] == expected, (r, cli("logs", "--id", run_id))
                return r if r["status_sent"] == sent else None
        return wait_for(ready)

    @contextlib.contextmanager
    def listener(web=False):
        nonlocal path
        path = "/github/demo" if web else "/github"
        command = ["start", "--config", for_web] if web else ["github", "serve", "--config", config]
        with subprocess.Popen([binary, "server", *command],
                              env=env, cwd=root, stderr=subprocess.PIPE, text=True) as proc:
            try:
                assert select.select([proc.stderr], [], [], 6)[0]
                line = proc.stderr.readline().strip()
                assert line.startswith(("ZipCI listening on " if web else "Listening for GitHub events on ") + "127.0.0.1:"), line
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
            conn.request("POST", path, body + (b" " if changed else b""), headers)
            reply = conn.getresponse()
            reply.read()
            assert reply.status == expected, (reply.status, expected)

    config.chmod(0o644)
    cli("list", fail=True)
    config.chmod(0o600)
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Api) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = adapters(root, server.server_port)
        with listener(web=True) as port:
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
            assert phase(1, "success")["title"] == "test"
            assert links == ["https://ci.example.org/runs/demo/1"] * 2
            push_log = cli("logs", "--id", 1)["log"]
            if kvm_profile:
                assert "cache miss" in push_log and "guest-ready" in push_log
            else:
                assert "cache hit" in push_log
            assert statuses == [("zipci/push", "pending"), ("zipci/push", "success")]
            send(dict(push, after="b" * 40), 202)
            phase(2, "stale", sent=False)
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
                seed("pr-7")
            cli("rerun", "--id", 1, "--failed", fail=True)
            # A normal rerun can consume a newly available cache entry.
            assert cli("rerun", "--id", 3)["run"]["rerun_of"] == 3
            phase(4, "success")
            record = cli("history", "--id", 4)
            assert (state / "attempts/4/artifacts/sample").is_dir()
            assert record["jobs"][0]["status"] == "cached"
            assert record["jobs"][0]["source_run"] == (3 if kvm_profile else None)
            assert cli("history", "--id", 3)["jobs"][0]["status"] == ("passed" if kvm_profile else "failed")
            assert cli("logs", "--id", 4, "--job", "sample")["text"] == ""
            assert "cache hit" in cli("logs", "--id", 4, "--follow")["text"]
            failed_log = cli("logs", "--id", 3, "--job", "sample")
            assert failed_log["done"] and ("guest-ready" if kvm_profile else "job sample") in failed_log["text"]
            cli("logs", "--id", 4, "--job", "../missing", fail=True)
            assert record["attempt"] == 2 and record["rerun_of"] == 3
            assert record["created"] <= record["started"] <= record["finished"]
            assert "delivery" not in record and "tag" not in record
            assert [r["id"] for r in cli("history", "--before", 4)["runs"]] == [3, 2, 1]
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
        assert (state / "attempts/1/artifacts/sample").is_dir()
        config.write_text(config.read_text() + "https_fetch=true\nretention_attempts=1\n")
        (root / "https").touch()
        with listener() as port:
            send(push, 204)
            assert len(cli("list")["runs"]) == 7
            (root / "outage").touch()
            cli("rerun", "--id", 4)
            phase(8, "error")
            assert statuses[-1] == ("zipci/pull-request", "error")
            assert not (state / "run-8.log").exists()
            wait_for(lambda: not (state / "attempts/1").exists())
            assert not (state / "run-1.log").exists()
            assert cli("history", "--id", 1)["jobs"][0]["name"] == "sample"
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
            assert not phase(11, "error")["status_pending"]
        assert statuses[before:] == [("zipci/push", "error")]
        assert (root / "fetches").read_bytes() == fetches

        base_config = config.read_text()
        # Change only a throwaway policy file. A real KVM profile is immutable.
        if not kvm_profile:
            with listener() as port:
                profile.chmod(0o666)
                cli("rerun", "--id", 1)
                phase(12, "error")
                assert not (state / "run-12.log").exists()
                profile.chmod(0o600)
            config.write_text(config.read_text() + "checks_app_id = 42\n")
            before = len(statuses)
            with listener(web=True) as port:
                cli("rerun", "--id", 1)
                assert phase(13, "success")["check_run_id"] == 300
                assert cli("history", "--id", 13)["check_run_id"] == 300
                assert len(statuses) == before and len(checks) == len(updates) == 1
                assert checks[300]["conclusion"] == "success"
                assert checks[300]["status"] == "completed"

                request = dict(action="rerequested", repository=identity, check_run=checks[300])
                send(request, 401, "check_run", changed=True)
                send(dict(request, repository={"full_name": "other/repo"}), 204, "check_run")
                send(dict(request, action="completed"), 204, "check_run")
                for bad in (dict(app={"id": 12}), dict(external_id="zipci-13"),
                            dict(head_sha="1"*40), dict(id=301)):
                    send(dict(request, check_run=dict(checks[300], **bad)), 204, "check_run")
                send(request, 202, "check_run")
                send(request, 204, "check_run")
                rerun = phase(14, "success")
                assert rerun["rerun_of"] == 13 and rerun["check_run_id"] == 301
                assert checks[301]["external_id"] != checks[300]["external_id"]
                live["state"] = "APPROVED"
                cli("rerun", "--id", 4)
                assert phase(15, "success")["check_run_id"] == 302
            fetches = (root / "fetches").read_bytes()
            with listener() as port:
                # Replay across a restart, even if a signed delivery differs.
                send(dict(request, sender={"id": 75}), 204, "check_run")
                live["state"] = "DISMISSED"
                send(dict(request, check_run=checks[302]), 202, "check_run")
                assert phase(16, "stale", sent=False)["rerun_of"] == 15
                assert not (state / "run-16.log").exists()
                assert len(checks) == 3 and (root / "fetches").read_bytes() == fetches

                # Force a real uncached job failure and supply a synthetic JUnit artifact.
                live["state"] = "APPROVED"
                (state / "caches/pr-7").rename(state / "old-cache")
                artifacts = state / "attempts/17/artifacts/sample"
                artifacts.mkdir(parents=True)
                (artifacts / "report.xml").write_text(
                    '<testsuite><testcase name="private-name" time="1.25">'
                    '<failure>private-detail</failure></testcase></testsuite>')
                cli("rerun", "--id", 4)
                assert phase(17, "failure")["check_run_id"] == 303
                output = checks[303]["output"]
                assert "1 failed" in output["summary"] and "1250 ms" in output["summary"]
                note, = output["annotations"]
                assert note["path"] == "zipci.toml" and note["start_line"] == note["end_line"] == 1
                assert note["annotation_level"] == "failure" and "sample" in note["message"]
                for private in ("private-name", "private-detail", str(root), "should-not-execute"):
                    assert private not in json.dumps(output)
            pem = root / "private.pem"
            subprocess.run(["openssl", "genrsa", "-out", pem, "2048"], check=True, capture_output=True)
            pem.chmod(0o600)
            subprocess.run(["openssl", "rsa", "-in", pem, "-pubout", "-out", root / "pub"],
                           check=True, capture_output=True)
            cfg = config.read_text()
            app_auth = f"installation_id=77\napp_private_key_file='{pem}'\n"
            config.write_text(cfg + app_auth)
            cli("list", fail=True)
            config.write_text(cfg.replace(f"token_file='{root / 'token'}'\n", "") + app_auth)
            with listener() as port:
                cli("rerun", "--id", 1)
                assert phase(18, "success")["check_run_id"] == 304
                # A nearly expired token refreshes and the new token is reused.
                assert len(issued) == 2
                assert all(secret not in ledger.read_text() for secret in issued)
        # Automatic PRs require the signed sender and the current author to agree.
        issued.clear()
        (root / "minted").unlink(missing_ok=True)
        config.write_text(base_config + "trusted_pr_authors=[88]\n")
        pr["user"] = {"id": 88}
        auto = dict(action="opened", repository=identity, pull_request=pr, sender={"id": 88})
        next_id = len(cli("list")["runs"]) + 1
        with listener(web=True) as port:
            send(dict(auto, sender={"id": 42}), 204, "pull_request")
            for bad in [dict(pr, user={"id": 89}), dict(pr, draft=True),
                        dict(pr, head=dict(sha=sha, repo={"full_name": "fork/app"}))]:
                send(dict(auto, pull_request=bad), 204, "pull_request")
            send(dict(auto, action="synchronize", after="b"*40), 204, "pull_request")
            send(auto, 202, "pull_request")
            send(dict(auto, action="synchronize", after=sha), 204, "pull_request")
            phase(next_id, "success" if kvm_profile else "failure")
            assert cli("history", "--id", next_id)["target"]["review"]["author"] == 88
        config.write_text(base_config)
        with listener() as port:
            cli("rerun", "--id", next_id)
            phase(next_id + 1, "stale", sent=False)
            send(auto, 204, "pull_request")
            if not kvm_profile:
                # A failed-only retry must run despite a new hit for the same key.
                seed("pr-7")
                live["state"] = "APPROVED"
                cli("rerun", "--id", 3, "--failed")
                phase(next_id + 2, "failure")
                detail = cli("history", "--id", next_id + 2)
                assert detail["failed_only"] and detail["jobs"][0]["status"] == "failed"
                assert detail["jobs"][0]["reason"] == "retry_failed_job"
        server.shutdown()
    assert not (root / "leaked").exists() and not (root / "should-not-execute").exists()
    for path in [state / "runs.json", *state.glob("run-*.log")]:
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
