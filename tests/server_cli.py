"""Start the real dashboard on loopback with two independent repository states."""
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
    for alias in ("studio", "other"):
        private(root / alias, f"""repo='demo/{alias}'
branch='main'
state='{root}/{alias}.state'
listen='127.0.0.1:0'
secret_file='{root}/secret'
token_file='{root}/github'
""")
    config = private(root / "server", f"""listen='127.0.0.1:0'
[repos]
studio='{root}/studio'
other='{root}/other'
[[tokens]]
file='{root}/api'
read=['studio']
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
        finally:
            proc.terminate()
            assert key not in proc.communicate(timeout=5)[1]


with tempfile.TemporaryDirectory() as tmp:
    test(sys.argv[1], Path(tmp).resolve())
