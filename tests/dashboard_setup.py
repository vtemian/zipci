"""Install a private server with no repositories. Only the fake GitHub transport runs."""
from contextlib import contextmanager
import http.client
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile


def private(path, data):
    path.write_text(data)
    path.chmod(0o600)
    return path


def test(binary, root):
    owner = secrets.token_hex(32)
    guest = secrets.token_hex(32)
    private(root / "owner", owner)
    private(root / "guest", guest)
    config = private(root / "server", f"""listen="127.0.0.1:0"
onboarding="{root}"
[repos]
[[tokens]]
file="{root}/owner"
admin=true
[[tokens]]
file="{root}/guest"
""")
    private(root / "curl", f"""#!{sys.executable} -I
import json,sys
from pathlib import Path
root = Path({str(root)!r})
assert all("mock_github" not in a for a in sys.argv)
assert sys.stdin.read().strip() == "Authorization: Bearer mock_github"
path = sys.argv[-1].removeprefix('https://api.github.com/')
item = dict(full_name='demo/app',default_branch='main',private=True)
if path == 'user':
    print(json.dumps(dict(id=23)))
elif path == 'user/repos?per_page=30&sort=full_name&page=1':
    print(json.dumps([item,dict(item, archived=True)]))
else:
    sys.exit(1)
""").chmod(0o700)

    @contextmanager
    def server():
        with subprocess.Popen([binary, "server", "start", "--config", config], stderr=subprocess.PIPE,
                              env=dict(os.environ, PATH=str(root)+os.pathsep+os.environ["PATH"])) as proc:
            try:
                line = proc.stderr.readline()
                assert line.startswith(b"ZipCI listening on"), line
                port = int(line.rsplit(b":", 1)[1])

                def api(path, body=None, status=200, key=owner):
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
                    headers = {"Authorization": "Bearer " + key, "Content-Type": "application/json",
                               "X-ZipCI-Request": "1"}
                    conn.request("GET" if body is None else "POST", "/api/" + path,
                                 None if body is None else json.dumps(body), headers)
                    response = conn.getresponse()
                    data = response.read()
                    conn.close()
                    assert response.status == status, (path, status, response.status, data[:100])
                    assert b"mock_github" not in data and str(root).encode() not in data
                    return json.loads(data) if status == 200 else None
                yield api
            finally:
                proc.terminate()
                assert b"mock_github" not in proc.communicate(timeout=10)[1]

    with server() as api:
        assert api("repos") == {"repos": [], "onboarding": True}
        assert api("repos", key=guest) == {"repos": []}
        assert not api("setup")["connected"]
        api("setup", {"token": "mock_github"}, 403, guest)
        api("setup", {"token": "a\nb"}, 422)
        assert api("setup", {"token": "mock_github"})["connected"]
        assert (root / "github.token").stat().st_mode & 0o777 == 0o600
        api("setup", {"token": "new"}, 409)
    with server() as api:
        assert api("setup")["connected"]
        api("setup/repos?page=1", status=403, key=guest)
        assert api("setup/repos?page=1") == {"repos": [{"repo": "demo/app", "branch": "main"}], "more": False}


with tempfile.TemporaryDirectory() as tmp:
    test(sys.argv[1], Path(tmp).resolve())
