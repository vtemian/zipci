"""End-to-end PR failure, live CLI logs, JUnit, retry and cancellation on a test KVM host."""
import argparse
import hmac
import http.client
import http.server
import json
import os
from pathlib import Path
import secrets
import select
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from github_cli import adapters, wait_for


def private(path, data):
    with path.open("x") as stream:
        stream.write(data)
    path.chmod(0o600)
    return path


def test(binary, profile, root, inspect):
    repo = root / "repo"
    repo.mkdir()
    pipeline = """[jobs.prepare]
inputs = []
command = 'echo preparing && echo artifact > "$ZIPCI_OUT/build.txt"'

[jobs.verify]
inputs = []
needs = ["prepare"]
command = '''
echo first-live-line
/bin/busybox sleep 4
echo '<testsuite><testcase name="example" time="0.041"><failure/></testcase></testsuite>' > "$ZIPCI_OUT/junit.xml"
echo last-failure-line
exit 1
'''
"""
    private(repo / "zipci.toml", pipeline)

    def git(*args):
        return subprocess.check_output(
            ["git", "-c", "user.email=ci@example.invalid", "-c", "user.name=CI",
             "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgSign=false", *args],
            cwd=repo, text=True, env=dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull,
                                         GIT_CONFIG_NOSYSTEM="1", GIT_ALLOW_PROTOCOL="file")
        ).strip()

    git("init", "--quiet", "-b", "main")
    git("add", "zipci.toml")
    git("commit", "-qm", "Exercise a failing test")
    sha = git("rev-parse", "HEAD")
    git("update-ref", "refs/pull/7/head", sha)
    identity = {"full_name": "demo/app"}
    user = {"id": 88}
    pr = dict(number=7, state="open", draft=False, user=user, base=dict(ref="main", repo=identity),
              head=dict(sha=sha, repo=identity))
    key, token, owner = (secrets.token_hex(32) for _ in range(3))
    private(root / "token", token)
    private(root / "secret", key)
    private(root / "owner", owner)
    cfg = private(root / "repository", f"""repo='demo/app'
branch='main'
state='{root}/state'
listen='127.0.0.1:0'
secret_file='{root}/secret'
token_file='{root}/token'
profile='{profile}'
trusted_pr_authors=[88]
""")
    server = private(root / "server", f"""listen="127.0.0.1:0"
[repos]
demo="{cfg}"
[[tokens]]
file="{root}/owner"
write=["demo"]
""")
    statuses = []

    class Api(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def respond(self, code, body):
            assert self.headers["Authorization"] == "Bearer " + token
            self.send_response(code)
            self.end_headers()
            self.wfile.write(json.dumps(body).encode())

        def do_GET(self):
            assert self.path == "/repos/demo/app/pulls/7"
            self.respond(200, pr)

        def do_POST(self):
            assert self.path == "/repos/demo/app/statuses/" + sha
            status = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert status["context"] == "zipci/pull-request"
            statuses.append(status["state"])
            self.respond(201, {})

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Api) as fake:
        threading.Thread(target=fake.serve_forever, daemon=True).start()
        with subprocess.Popen([binary, "server", "start", "--config", server],
                              stderr=subprocess.PIPE,
                              env=adapters(root, fake.server_port, local_token="owner")) as proc:
            try:
                assert select.select([proc.stderr], [], [], 10)[0]
                line = proc.stderr.readline()
                assert line.startswith(b"ZipCI listening on"), line
                port = int(line.rsplit(b":", 1)[1])
                client = private(root / "client.toml", f"""server="http://127.0.0.1:{port}"
repo="demo"
token_file="owner"
""")

                def request(method, path, body=None, headers=None, status=200):
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=8)
                    try:
                        conn.request(method, path, body, headers or {"Authorization": "Bearer " + owner})
                        response = conn.getresponse()
                        data = response.read()
                        assert response.status == status, (path, response.status)
                        return data
                    finally:
                        conn.close()

                def cli(*args):
                    return json.loads(subprocess.check_output([binary, *args, "--config", client, "--json"],
                                                              timeout=10))

                body = json.dumps(dict(action="opened", repository=identity, pull_request=pr, sender=user)).encode()
                request("POST", "/github/demo", body, {"Content-Type": "application/json",
                     "X-GitHub-Event": "pull_request", "X-GitHub-Delivery": secrets.token_hex(16),
                     "X-Hub-Signature-256": "sha256=" + hmac.digest(key.encode(), body, "sha256").hex()}, 202)
                path = "/api/repos/demo/runs/"
                with subprocess.Popen([binary, "logs", "1", "--job", "verify", "--follow", "--config", client],
                                      stdout=subprocess.PIPE) as stream:
                    try:
                        assert select.select([stream.stdout], [], [], 20)[0]
                        assert b"first-live-line" in stream.stdout.readline()
                        assert cli("runs")["runs"][0]["phase"] == "running"
                        assert b"last-failure-line" in stream.communicate(timeout=20)[0]
                        assert stream.wait(timeout=10) == 0
                    finally:
                        if stream.poll() is None:
                            stream.kill()
                wait_for(lambda: statuses == ["pending", "failure"])
                data = json.loads(request("GET", path + "1/results"))
                assert data["tests"]["cases"][0]["duration_ms"] == 41
                assert data["tests"]["cases"][0]["status"] == "failed"
                assert b"<failure/>" in request("GET", path + "1/artifacts?path=verify%2Fjunit.xml")
                assert cli("rerun", "1", "--failed")["id"] == 2
                wait_for(lambda: statuses == ["pending", "failure", "pending", "failure"])
                retry = json.loads(request("GET", path + "2"))
                jobs = {j["name"]: j for j in retry["jobs"]}
                assert retry["failed_only"] and jobs["prepare"]["source_run"] == 1
                assert jobs["prepare"]["status"] == "cached" and jobs["verify"]["status"] == "failed"
                assert cli("rerun", "1")["id"] == 3
                wait_for(lambda: b"first-live-line" in request("GET", path + "3/logs?job=verify"))
                assert cli("cancel", "3")["phase"] == "cancelling"
                wait_for(lambda: cli("runs")["runs"][0]["phase"] == "cancelled")
                print("Verified live CLI logs, failed artifacts, JUnit, scoped retry and cancellation.", flush=True)
                if inspect:
                    print("Temporary browser fixture available for five minutes. Client file", client, flush=True)
                    select.select([sys.stdin], [], [], 300)
            finally:
                proc.terminate()
                proc.communicate(timeout=10)
                fake.shutdown()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("profile", type=Path)
    parser.add_argument("--inspect", action="store_true", help="keep the fixture until input or timeout")
    args = parser.parse_args()
    if os.geteuid() == 0 or not os.access("/dev/kvm", os.R_OK | os.W_OK):
        parser.error("requires a non-root service account with KVM access")
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as tmp:
        test(args.binary.resolve(strict=True), args.profile.resolve(strict=True), Path(tmp).resolve(), args.inspect)
