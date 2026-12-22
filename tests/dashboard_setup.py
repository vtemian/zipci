"""Install a private server with no repositories. Only the fake GitHub transport runs."""
from contextlib import contextmanager
import http.client
import json
import os
from pathlib import Path
import secrets
import shutil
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
    hook = secrets.token_hex(32)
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
if sys.stdin.read().strip() != "Authorization: Bearer mock_github":
    (root / "unexpected-credential").touch()
    sys.exit(22)
path = sys.argv[-1].removeprefix('https://api.github.com/')
name = 'demo/second' if path.startswith('repos/demo/second') else 'demo/app'
path = path.replace('repos/demo/second','repos/demo/app')
item = dict(full_name=name,default_branch='main',private=True)
if (root / 'installation').exists() and path.startswith('user'):
    sys.exit(22)
if path.startswith('installation/repositories?per_page=30&page='):
    assert (root / 'installation').exists()
    print(json.dumps(dict(repositories=[item] if path.endswith('=1') else [])))
elif path == 'user':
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

    client = root / "client.toml"
    credential = private(root / "credential", "mock_github\n")
    wrapper = root / "client"
    wrapper.mkdir()
    private(wrapper / "curl", f"""#!{sys.executable} -I
import os,sys
assert all(secret not in arg for secret in ['mock_github',{owner!r},{hook!r}] for arg in sys.argv)
os.execv({shutil.which("curl")!r}, sys.argv)
""").chmod(0o700)

    def cli(*args, error=None):
        proc = subprocess.run([binary, "client", "service", *args, "--config", client, "--json"],
                              env=dict(os.environ, PATH=str(wrapper)+os.pathsep+os.environ["PATH"]),
                              capture_output=True, text=True, timeout=15)
        assert all(secret not in proc.stdout + proc.stderr for secret in ("mock_github", owner, hook))
        if error:
            assert proc.returncode and error in proc.stderr, proc.stderr
            failure = json.loads(proc.stdout)
            assert not failure["ok"] and error in failure["error"]
            return
        assert proc.returncode == 0, proc.stderr
        return json.loads(proc.stdout)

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
                private(client, f'server="http://127.0.0.1:{port}"\ntoken_file="owner"\n')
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
        assert not cli("status")["connected"]
        cli("connect", "--github-token-file", root / "owner", error="400")
        cli("connect", "--github-token-file", root / "guest", error="400")
        assert not (root / "unexpected-credential").exists()
        credential.chmod(0o644)
        cli("connect", "--github-token-file", credential, error="private")
        credential.chmod(0o600)
        assert cli("connect", "--github-token-file", credential) == {"connected": True}
        assert (root / "github.token").stat().st_mode & 0o777 == 0o600
        api("setup", {"token": "new"}, 409)
    with server() as api:
        assert api("setup")["connected"] and cli("status")["connected"]
        assert cli("discover", "--page", "1") == api("setup/repos?page=1")
        cli("discover", "--page", "0", error="positive")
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
        flags = ["--repository", target["repo"], "--branch", target["branch"]]
        preview = cli("preview", *flags)
        assert preview == api("setup/preview", target)
        assert preview["source"] == ".github/workflows/ci.yml"
        assert "make" in preview["pipeline"] and len(preview["digest"]) == 64
        private(root / "workflow", workflow.replace("make", "test"))
        assert api("setup/preview", target)["digest"] != preview["digest"]

        approval = dict(target, alias="demo", digest=preview["digest"])
        api("setup/approve", approval, 403, guest)
        api("setup/approve", dict(approval, alias=".."), 400)
        approve = ["approve", *flags, "--alias", "demo", "--digest", preview["digest"].upper()]
        cli(*approve, error="409")
        private(root / "workflow", workflow)
        api("setup/approve", approval, 500)
        assert not (root / "repositories/demo").exists()
        private(root / "profile", "fixture")
        result = cli(*approve)
        folder = root / "repositories/demo"
        assert folder.stat().st_mode & 0o777 == 0o700
        assert result["webhook"] == "/github/demo" and result["alias"] == "demo"
        assert (folder / "pipeline.toml").read_text() == preview["pipeline"]
        assert set(result) == {"alias", "webhook"}
        assert len((folder / "webhook.key").read_text()) == 64
        assert cli("repos") == api("repos")
        assert api("repos/demo/runs") == {"runs": []}
        api("repos/demo/runs", status=404, key=guest)
        api("setup/approve", approval, 409)
    with server() as api:
        assert api("repos")["repos"] == [dict(target, alias="demo", write=True)]
        assert api("repos/demo/runs") == {"runs": []}
        assert api("repos", key=guest) == {"repos": []}
        flags = ["--repository", "demo/second", "--branch", "main"]
        digest = cli("preview", *flags)["digest"]
        approve = ["approve", *flags, "--alias", "second", "--digest", digest]
        cli(*approve, "--approver", "0", error="400")
        cli(*approve, "--trusted-pr-author", str(2**63), error="400")
        cli(*approve, "--webhook-key-file", root / "owner", error="400")
        cli(*approve, "--webhook-key-file", folder / "webhook.key", error="409")
        second = root / "repositories/second"
        assert not second.exists()
        key = private(root / "hook", hook + "\n")
        assert cli(*approve, "--webhook-key-file", key, "--trusted-pr-author", "42",
                   "--approver", "123") == {"alias":"second", "webhook":"/github/second"}
        assert (second / "webhook.key").read_text() == hook
        spec = (second / "repo.toml").read_text()
        assert "trusted_pr_authors = [42]" in spec and "approvers = [123]" in spec

    with server():
        (root / "github.token").unlink()
        (root / "installation").touch()
        cli("connect", "--github-token-file", folder / "webhook.key", error="400")
        assert not (root / "unexpected-credential").exists()
        assert cli("connect", "--github-token-file", credential)["connected"]
        assert cli("discover") == {"repos": [target], "more": False}
        assert cli("discover", "--page", "2") == {"repos": [], "more": False}


with tempfile.TemporaryDirectory() as tmp:
    test(sys.argv[1], Path(tmp).resolve())
