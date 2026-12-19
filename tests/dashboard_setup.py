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
onboarding_profile="{root}/profile"
[repos]
[[tokens]]
file="{root}/owner"
admin=true
[[tokens]]
file="{root}/guest"
""")
    private(root / "curl", f"""#!{sys.executable} -I
import json,sys,base64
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
elif path == 'repos/demo/app':
    print(json.dumps(item))
elif path == 'repos/demo/app/contents?ref=main':
    print(json.dumps([dict(name='.github',type='dir')]))
elif path == 'repos/demo/app/contents/.github/workflows?ref=main':
    print(json.dumps([dict(name='ci.yml',type='file')]))
elif path == 'repos/demo/app/contents/.github/workflows/ci.yml?ref=main':
    data = base64.b64encode((root / 'workflow').read_bytes()).decode()
    print(json.dumps(dict(type='file',encoding='base64',content=data)))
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

        target = dict(repo="demo/app", branch="main")
        api("setup/preview", target, 403, guest)
        api("setup/preview", dict(target, repo="demo/.."), 400)
        api("setup/preview", dict(target, branch="other"), 409)
        private(root / "workflow", "jobs: invalid")
        api("setup/preview", target, 422)
        workflow = "jobs: {build: {runs-on: ubuntu-latest, steps: [{uses: actions/checkout@v4, with: {persist-credentials: false}}, {run: make}]}}"
        private(root / "workflow", workflow)
        preview = api("setup/preview", target)
        assert preview["source"] == ".github/workflows/ci.yml"
        assert "make" in preview["pipeline"] and len(preview["digest"]) == 64
        private(root / "workflow", workflow.replace("make", "test"))
        assert api("setup/preview", target)["digest"] != preview["digest"]

        approval = dict(target, alias="demo", digest=preview["digest"])
        api("setup/approve", approval, 403, guest)
        api("setup/approve", dict(approval, alias=".."), 400)
        api("setup/approve", approval, 409)
        private(root / "workflow", workflow)
        api("setup/approve", approval, 500)
        assert not (root / "repositories/demo").exists()
        private(root / "profile", "fixture")
        result = api("setup/approve", approval)
        folder = root / "repositories/demo"
        assert folder.stat().st_mode & 0o777 == 0o700
        assert result["webhook"] == "/github/demo" and result["alias"] == "demo"
        assert (folder / "pipeline.toml").read_text() == preview["pipeline"]
        assert (folder / "webhook.key").read_text() == result["secret"] and len(result["secret"]) == 64
        assert api("repos/demo/runs") == {"runs": []}
        api("repos/demo/runs", status=404, key=guest)
        api("setup/approve", approval, 409)
    with server() as api:
        assert api("repos")["repos"] == [dict(target, alias="demo", write=True)]
        assert api("repos/demo/runs") == {"runs": []}
        assert api("repos", key=guest) == {"repos": []}


with tempfile.TemporaryDirectory() as tmp:
    test(sys.argv[1], Path(tmp).resolve())
