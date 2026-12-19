"""Start the real dashboard on loopback with two independent repository states."""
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
    config = private(root / "server", f"""dispatch=false
listen='127.0.0.1:0'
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
    with subprocess.Popen([binary, "server", "start", "--config", config],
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
                               ("/app.css", "text/css"), ("/app.js", "text/javascript")):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request("GET", path)
                response = conn.getresponse()
                assert response.getheader("Content-Type").startswith(mime)
                assert "frame-ancestors 'none'" in response.getheader("Content-Security-Policy")
                page = response.read()
                assert page and key.encode() not in page
                conn.close()
            get("/api/repos", 401, "bad")
            assert get("/auth/providers", token=None)["token"]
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
            get("/api/repos/studio/runs/99/rerun", 403, key, headers, {})
            get("/api/repos/studio/runs/99/rerun", 403, writer, body={})
            get("/api/repos/studio/runs/99/cancel", 409, writer, headers, {})
            state = root / "studio.state"
            streaming(port, key, state)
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
        finally:
            proc.terminate()
            assert key not in proc.communicate(timeout=5)[1]


def streaming(port, key, state):
    with sqlite3.connect(state / "history.sqlite3") as db:
        db.execute("INSERT INTO runs(id,summary) VALUES (1,?)", (json.dumps({"phase":"running"}),))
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
