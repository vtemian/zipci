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

            def get(path, status=200, token=key):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request("GET", path, headers={"Authorization": "Bearer " + token})
                r = conn.getresponse()
                data = r.read()
                conn.close()
                assert r.status == status, (path, r.status, data)
                if status == 200:
                    assert "no-store" in r.getheader("Cache-Control")
                    return json.loads(data)
            get("/api/repos", 401, "bad")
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
