"""Start the real dashboard on loopback with two independent repository states."""
import fcntl
import os
import urllib.parse
import gzip
import sqlite3
import http.client
import json
from pathlib import Path
import secrets
import select
import subprocess
import sys
import tempfile


def private(path, data):
    path.write_text(data)
    path.chmod(0o600)
    return path


def oauth_only(binary, root, settings, viewer=False):
    standalone = settings.split("[[tokens]]", 1)[0]
    config = root / "oauth-server"
    cmd = [binary, "server", "start", "--config", config]
    if viewer:
        cmd.append("--viewer-only")
        readonly = standalone.replace("write=['other']", "read=['other']")
        for invalid in [
            standalone,
            settings.replace("write=['other']", "read=['other']"),
            readonly.replace("dispatch=false", "dispatch=true"),
            "onboarding='/tmp/setup'\n" + readonly,
            readonly + "[[environments]]\nrepo='other'\nname='prod'\ncommand='/bin/true'\n",
            readonly.replace("id=42", "id=42\nadmin=true"),
            readonly.replace("id=42", "id=42\ndeploy=['other']"),
            readonly.replace("id=42", "id=42\napprove=['other']"),
        ]:
            private(config, invalid)
            result = subprocess.run(cmd, capture_output=True, timeout=5)
            assert result.returncode and b"--viewer-only" in result.stderr
        standalone = readonly.replace("https://ci.example.org'", "https://CI.example.org:443'")
    private(config, standalone)
    with subprocess.Popen(cmd,
                          env=dict(os.environ, PATH=str(root)+os.pathsep+os.environ["PATH"]),
                          stderr=subprocess.PIPE, text=True) as proc:
        try:
            assert select.select([proc.stderr], [], [], 10)[0]
            line = proc.stderr.readline()
            assert line.startswith("ZipCI listening on 127.0.0.1:"), line
            port = int(line.rsplit(":", 1)[1])

            def visit(path, expected=200, method="GET", headers=None, marker=None):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request(method, path, headers={"Accept": "text/html,*/*;q=0.8", **(headers or {})})
                response = conn.getresponse()
                body = response.read()
                conn.close()
                assert response.status == expected, (path, response.status)
                if marker:
                    assert marker in body, path
                assert "no-store" in response.getheader("Cache-Control", "")
                if expected != 303:
                    assert not response.getheader("Location")
                return response

            link = "/runs/other/42?job=%40runner&next=%2F%2Finvalid.example"
            visit("/", marker=b"/landing.js")
            visit("/about", marker=b"/landing.js")
            for path in ("/?signin=1", "/?setup=1", "/?repo=other", "/?repo=other&view=deployments"):
                visit(path, marker=b"/app.js")
            if viewer:
                tls = {"X-Forwarded-Proto": "https"}
                visit(link, 403, headers={"CF-Ray": "example"})
                for proto in ("http", "http, https", "https, http", ""):
                    blocked = visit(link, 403, headers={"X-Forwarded-Proto": proto})
                    assert not blocked.getheader("Set-Cookie")
                for path, code in [("/auth/providers", 200), (link, 303),
                                   ("/api/repos", 401), ("/api/setup", 404)]:
                    proxied = visit(path, code, headers=tls)
                    assert proxied.getheader("Strict-Transport-Security") == "max-age=31536000"
                    assert "no-transform" in proxied.getheader("Cache-Control")
                assert not visit("/auth/providers").getheader("Strict-Transport-Security")
                for extra in [{}, {"Origin": "https://another.example.org"},
                              {"Origin": "https://ci.example.org:8443"}]:
                    visit("/auth/logout", 403, method="POST",
                          headers={**tls, **extra, "X-ZipCI-Request": "1"})
                visit("/api/repos", 401, headers={"Cf-Access-Authenticated-User-Email":"test@example.org"})
                visit("/api/setup", 404)
                for path in ["/api/repos/other/runs", "/api/repos/other/runs/42/rerun", "/auth/token", "/github/other"]:
                    visit(path, 404, method="POST", headers={"X-ZipCI-Request":"1"})
            visit("/api/repos/other/runs/42", 401)
            visit(link, method="HEAD")
            for headers in ({"Purpose": "prefetch"}, {"Sec-Purpose": "prefetch;prerender"},
                            {"Sec-Fetch-Dest": "iframe"}, {"Sec-Fetch-Mode": "cors"},
                            {"Accept": "*/*"}, {"Accept": "application/json, text/html;q=0"},
                            {"Authorization": "Bearer invalid"}):
                status = 401 if viewer and "Authorization" in headers else 200
                assert not visit(link, status, headers=headers).getheader("Set-Cookie")

            challenge = visit(link, 303, headers={"Sec-Fetch-Mode": "navigate", "Sec-Fetch-Dest": "document"})
            location = challenge.getheader("Location")
            assert location.startswith("https://github.com/login/oauth/authorize?")
            params = urllib.parse.parse_qs(urllib.parse.urlsplit(location).query)
            base = "https://CI.example.org:443" if viewer else "https://ci.example.org"
            assert params["redirect_uri"] == [base + "/auth/github/callback"]
            assert "next" not in params and all("/runs/" not in v for values in params.values() for v in values)
            assert params["code_challenge_method"] == ["S256"]
            private(root / "challenge", params["code_challenge"][0])
            pending = challenge.getheader("Set-Cookie")
            assert pending.startswith("__Host-zipci-login=")
            assert all(flag in pending for flag in ("Secure", "HttpOnly", "SameSite=Lax"))
            cb = "/auth/github/callback?code=example&state=" + params["state"][0]
            visit(cb, 403)
            cookie = {"Cookie": pending.split(";")[0]}
            result = visit(cb, 303, headers=cookie)
            assert result.getheader("Location") == link
            visit(cb, 403, headers=cookie)
            session = result.getheader("Set-Cookie")
            assert session.startswith("__Host-zipci=") and "Secure" in session
            cookie = {"Cookie": session.split(";")[0]}
            visit("/", headers=cookie, marker=b"/app.js")
            visit("/about", headers=cookie, marker=b"/landing.js")
            visit(link, headers=cookie)
            visit("/runs/studio/1", headers=cookie)
            visit("/api/repos/studio/runs", 404, headers=cookie)
            visit("/api/repos/other/runs", headers=cookie)
            if viewer:
                visit("/api/repos/other/runs", 401, headers={**cookie,"Authorization":"Bearer dummy"})
                visit("/api/repos/other/deployments", 404, method="POST", headers={**cookie,"X-ZipCI-Request":"1"})
            forwarded = {**tls, "Origin": "https://ci.example.org"} if viewer else {}
            visit("/auth/logout", method="POST", headers={**cookie, **forwarded, "X-ZipCI-Request": "1"})
            visit("/", headers=cookie, marker=b"/landing.js")
            visit(link, 303, headers=cookie)
        finally:
            proc.terminate()
            proc.communicate(timeout=5)


def test(binary, root):
    key = secrets.token_hex(32)
    private(root / "api", key)
    writer=secrets.token_hex(32)
    private(root / "writer", writer)
    for alias in ("studio", "other"):
        private(root / alias, f"""repo='demo/{alias}'
branch='main'
state='{root}/{alias}.state'
listen='127.0.0.1:0'
secret_file='{root}/secret'
token_file='{root}/github'
""")
    other = (root / "other").read_text()
    private(root / "other", other.split("secret_file")[0] + "record_only=true\n")
    private(root / "oauth", "oauth_fixturE")
    private(root / "curl", f"""#!{sys.executable} -I
from urllib.parse import parse_qs
from pathlib import Path
import base64, hashlib, json, sys
assert not any("oauth_fixturE" in arg or "test_bearer" in arg for arg in sys.argv)
data = sys.stdin.read()
if sys.argv[-1] == "https://github.com/login/oauth/access_token":
    params = parse_qs(data)
    assert params['client_secret'] == ['oauth_fixturE']
    verifier = params['code_verifier'][0]
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).decode().rstrip('=')
    assert challenge == Path({str(root / 'challenge')!r}).read_text()
    print(json.dumps(dict(access_token='test_bearer')))
else:
    assert sys.argv[-1] == 'https://api.github.com/user'
    assert data.strip() == 'Authorization: Bearer test_bearer'
    print(json.dumps(dict(id=42)))
""").chmod(0o700)
    config = private(root / "server", f"""dispatch=false
listen='127.0.0.1:0'
public_url='https://ci.example.org'
[github]
client_id='fixture'
secret_file='{root}/oauth'
[[github.users]]
id=42
write=['other']
[repos]
studio='{root}/studio'
other='{root}/other'
[[tokens]]
file='{root}/api'
read=['studio']
[[tokens]]
file='{root}/writer'
write=['studio']
""")
    oauth_only(binary, root, config.read_text())
    oauth_only(binary, root, config.read_text(), viewer=True)
    mirror = root / "source"
    mirror.mkdir()

    def git(*args):
        return subprocess.check_output(["git", "-c", "user.name=Test", "-c", "user.email=t@example.org",
                                        "-c", "core.hooksPath=/dev/null", *args], cwd=mirror,
                                       env=dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1"),
                                       text=True).strip()

    def record(sha):
        subprocess.run([binary, "server", "github", "record", "--config", root / "other",
                        "--sha", sha, "--", "true"], check=True, capture_output=True, timeout=10)

    git("init", "-q", "-b", "main")
    subject = "Fix <markup> in café invoices"
    git("commit", "--allow-empty", "-qm", "\u202e" + subject + "\u2069", "-m", "This body is private.")
    first = git("rev-parse", "HEAD")
    record(first)
    git("commit", "--allow-empty", "-qm", "Second revision")
    second = git("rev-parse", "HEAD")
    git("replace", first, second)
    start = [binary, "server", "start", "--config", config]
    for bad in ["other=relative", f"studio={mirror}", f"unknown={mirror}"]:
        result = subprocess.run([*start, "--record-source", bad], capture_output=True, timeout=5)
        assert result.returncode and b"--record-source" in result.stderr
    with subprocess.Popen([*start, "--record-source", f"other={mirror / '.git'}"],
                          env=dict(os.environ, PATH=str(root)+os.pathsep+os.environ["PATH"]),
                          stderr=subprocess.PIPE, text=True) as proc:
        try:
            assert select.select([proc.stderr], [], [], 10)[0]
            line = proc.stderr.readline()
            assert line.startswith("ZipCI listening on 127.0.0.1:"), line
            port = int(line.rsplit(":", 1)[1])

            def request(path, status=200, token=key, headers=None, body=None):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                headers = dict(headers or {})
                if token:
                    headers["Authorization"] = "Bearer " + token
                if body is not None:
                    headers["Content-Type"] = "application/json"
                conn.request("GET" if body is None else "POST", path,
                             None if body is None else json.dumps(body), headers=headers)
                r = conn.getresponse()
                data = r.read()
                conn.close()
                assert r.status == status, (path, r.status, data)
                if status == 200:
                    assert "no-store" in r.getheader("Cache-Control")
                    return json.loads(data), r.getheader("Set-Cookie")

            def get(*args, **kwargs):
                result = request(*args, **kwargs)
                return result[0] if result else None

            for path, mime in (("/", "text/html"), ("/runs/studio/1", "text/html"),
                               ("/app.css", "text/css"), ("/app.js", "text/javascript"),
                               ("/about", "text/html"), ("/landing.css", "text/css"),
                               ("/landing.js", "text/javascript"), ("/checks.mjs", "text/javascript"),
                               ("/build.mjs", "text/javascript"), ("/pipeline.mjs", "text/javascript"),
                               ("/stack.svg", "image/svg+xml")):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request("GET", path, headers={"Accept": "text/html"})
                response = conn.getresponse()
                assert response.getheader("Content-Type").startswith(mime)
                assert "frame-ancestors 'none'" in response.getheader("Content-Security-Policy")
                page = response.read()
                assert page and key.encode() not in page
                conn.close()
            get("/api/repos", 401, "bad")
            assert get("/auth/providers", token=None) == {"token": True, "github": True}

            def redirect(path, cookie=""):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request("GET", path, headers={"Cookie": cookie})
                r = conn.getresponse()
                r.read()
                conn.close()
                assert r.status == 303 and "Secure" in r.getheader("Set-Cookie")
                return r.getheader("Location"), r.getheader("Set-Cookie").split(";")[0]
            location, pending = redirect("/auth/github?next=//invalid.example")
            params = urllib.parse.parse_qs(urllib.parse.urlsplit(location).query)
            assert params["code_challenge_method"] == ["S256"]
            private(root / "challenge", params["code_challenge"][0])
            cb = "/auth/github/callback?code=example&state=" + params["state"][0]
            get(cb, 403, None)
            target, session = redirect(cb, pending)
            assert target == "/"
            get(cb, 403, None, {"Cookie": pending})
            available = get("/api/repos", 200, None, {"Cookie": session})["repos"]
            assert [r["alias"] for r in available] == ["other"]
            assert not available[0]["write"]
            def recordings(suffix=""):
                return get("/api/repos/other/runs" + suffix, 200, None, {"Cookie": session})

            assert recordings("/1")["title"] == subject
            record("f" * 40)
            record(second)
            assert [r["title"] for r in recordings()["runs"]] == ["Second revision", None, subject]
            assert recordings("?sha=" + first)["runs"][0]["title"] == subject
            assert recordings("/2")["title"] is None
            assert recordings("/3")["title"] == "Second revision"
            get("/api/repos/other/runs", 403, None,
                {"Cookie": session, "X-ZipCI-Request": "1"}, {})
            get("/api/repos/other/runs/1/rerun", 403, None,
                {"Cookie": session, "X-ZipCI-Request": "1"}, {})
            # A dispatch configuration cannot reuse a recording ledger.
            private(root / "mixed", other)
            result = subprocess.run([binary, "server", "github", "list",
                                     "--config", root / "mixed"], capture_output=True)
            assert result.returncode and b"separate state" in result.stderr
            headers = {"X-ZipCI-Request": "1"}
            get("/auth/token", 403, None, body={"token": key})
            get("/auth/token", 401, None, headers, {"token": "bad"})
            _, cookie = request("/auth/token", 200, None, headers, {"token": key})
            assert "HttpOnly" in cookie and "SameSite=Lax" in cookie and key not in cookie
            headers["Cookie"] = cookie.split(";")[0]
            assert get("/api/repos", 200, None, headers) == get("/api/repos")
            get("/auth/logout", 403, None, dict(headers, **{"Sec-Fetch-Site":"cross-site"}), {})
            get("/auth/logout", 200, None, headers, {})
            get("/api/repos", 401, None, headers)
            assert get("/api/repos") == {"repos": [{"alias": "studio", "repo": "demo/studio",
                                                     "branch": "main", "write": False}]}
            assert get("/api/repos/studio/runs") == {"runs": []}
            get("/api/repos/studio/runs/99", 404)
            get("/api/repos/other/runs", 404)
            get("/api/repos/other/runs/1/logs?job=unit", 404)
            get("/api/repos/other/runs/1/events?job=unit", 404)
            get("/api/repos/studio/runs", 403, key, headers, {})
            get("/api/repos/studio/runs", 403, writer, body={})
            get("/api/repos/studio/runs", 503, writer, headers, {})
            # A separate dispatcher can own the queue while dispatch=false.
            with (root / "studio.state/serve.lock").open("w") as owner:
                fcntl.flock(owner, fcntl.LOCK_EX)
                get("/api/repos/studio/runs", 502, writer, headers, {})
            get("/api/repos/studio/runs", 503, writer, headers, {})
            assert get("/api/repos/studio/runs") == {"runs": []}
            get("/api/repos/studio/runs/99/rerun", 403, key, headers, {})
            get("/api/repos/studio/runs/99/rerun", 403, writer, body={})
            get("/api/repos/studio/runs/99/cancel", 409, writer, headers, {})
            for action, body in [("cancel", {"target":"unit"}), ("rerun", {"target":"../etc"}),
                                 ("rerun", {"target":"unit", "failed":True})]:
                get("/api/repos/studio/runs/99/" + action, 400, writer, headers, body)
            get("/api/repos/studio/runs/99/rerun", 409, writer, headers, {"target":"unit"})
            state = root / "studio.state"
            streaming(port, key, state)
            get("/api/repos/studio/runs?sha=main", 400)
            assert not get("/api/repos/studio/runs?sha=" + "a" * 40)["runs"]
            assert len(get("/api/repos/studio/runs?sha=" + "b" * 40)["runs"]) == 1
            artifact = state / "attempts/1/artifacts/unit"
            artifact.mkdir(parents=True)
            data = b'<testsuite><testcase name="case"><failure/></testcase></testsuite>'
            (artifact / "junit.xml").write_bytes(data)
            endpoint = "/api/repos/studio/runs/1"
            results = get(endpoint + "/results")
            assert results["tests"]["failed"] == 1
            assert results["artifacts"][0]["path"] == "unit/junit.xml"
            get(endpoint + "/artifacts?path=unit%2F..%2Fx", 404)
            get("/api/repos/other/runs/1/artifacts?path=unit/junit.xml", 404)
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn.request("GET", endpoint + "/artifacts?path=unit/junit.xml",
                         headers={"Authorization": "Bearer " + key})
            response = conn.getresponse()
            assert response.getheader("Content-Disposition") == "attachment"
            assert response.read() == data
            conn.close()
            # Download arbitrary bytes privately, without replacing an existing file.
            private(root / "client-token", key)
            private(root / "client-config", f'server="http://127.0.0.1:{port}"\ntoken_file="client-token"')
            output = root / "download"
            blob = b"\xff\n200\0"
            (artifact / "blob").write_bytes(blob)
            cmd = [binary, "artifact", "1", "--path", "unit/blob", "--output", output,
                   "--config", root / "client-config", "--repo", "studio", "--json"]
            assert json.loads(subprocess.check_output(cmd))["bytes"] == len(blob)
            assert output.read_bytes() == blob and output.stat().st_mode & 0o777 == 0o600
            output.write_bytes(b"existing")
            assert subprocess.run(cmd, capture_output=True).returncode and output.read_bytes() == b"existing"
            output.unlink()
            assert get(endpoint)["data_expired"] is False
            # Even surviving files must become unavailable after expiration.
            with sqlite3.connect(state / "history.sqlite3") as db:
                db.execute("UPDATE runs SET summary=? WHERE id=1", (json.dumps({"phase":"success"}),))
                db.execute("INSERT INTO completed(id,finished,expired) VALUES(1,1,1)")
            assert get(endpoint)["data_expired"] is True
            assert get(endpoint)["jobs"][0]["status"] == "passed"
            assert "Log expired" in get(endpoint + "/logs?job=unit")["text"]
            get(endpoint + "/artifacts?path=unit/junit.xml", 404)
            get(endpoint + "/results", 404)
            assert subprocess.run(cmd, capture_output=True).returncode and not output.exists()
        finally:
            proc.terminate()
            assert key not in proc.communicate(timeout=5)[1]


def streaming(port, key, state):
    with sqlite3.connect(state / "history.sqlite3") as db:
        db.execute("INSERT INTO runs(id,summary) VALUES (1,?)",
                   (json.dumps({"phase":"running", "target":{"sha":"b"*40}}),))
        db.execute("INSERT INTO jobs(run,name,needs,status) VALUES (1,'unit','[]','running')")
    logs = state / "attempts/1/logs"
    logs.mkdir(parents=True)
    file = logs / "unit.gz"
    file.write_bytes(gzip.compress(b"first line"))
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    path = "/api/repos/studio/runs/1/events?job=unit"
    headers = {"Authorization": "Bearer " + key}

    def event(response):
        while line := response.readline():
            if line.startswith(b"data:"):
                return json.loads(line[5:])
        raise AssertionError("stream ended early")

    conn.request("GET", path, headers=headers)
    r = conn.getresponse()
    assert r.getheader("Content-Type").startswith("text/event-stream")
    first = event(r)
    assert first["text"] == "first line" and not first["done"]
    with file.open("ab") as f:
        f.write(gzip.compress(b"second line"))
    second = event(r)
    assert second["text"] == "second line" and second["offset"] > first["offset"]
    with sqlite3.connect(state / "history.sqlite3") as db:
        db.execute("UPDATE jobs SET status='passed'")
    assert event(r)["done"]
    r.read()
    conn.request("GET", path, headers={**headers, "Last-Event-ID": str(first["offset"])})
    resumed = event(conn.getresponse())
    assert resumed["text"] == "second line" and resumed["done"]
    conn.close()


with tempfile.TemporaryDirectory() as tmp:
    test(sys.argv[1], Path(tmp).resolve())
