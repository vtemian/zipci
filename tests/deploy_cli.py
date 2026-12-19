"""Run a real loopback server with a synthetic ledger and temporary operator command."""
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
    state = root / "state"
    state.mkdir(mode=0o700)
    repo = private(root / "repo", f"""repo='example/app'
branch='main'
state='{state}'
listen='127.0.0.1:0'
secret_file='{root}/secret'
token_file='{root}/github'
""")
    runs = [
        dict(id=i, target=dict(sha=str(i) * 40, review=dict(id=1, number=2) if i == 2 else None),
             phase="failure" if i == 3 else "success", created=i, status_sent=True)
        for i in range(1, 5)
    ]
    private(state / "runs.json", json.dumps(dict(repo="example/app", branch="main", runs=runs)))
    command = private(root / "command", f"#!/bin/sh\ntouch '{root}/ran'\n")
    command.chmod(0o700)
    settings = f"""listen='127.0.0.1:0'
[repos]
app='{repo}'
[[environments]]
repo='app'
name='production'
command='{command}'
"""
    keys = {}
    for who, scopes in [("reader", "read"), ("writer", "write"),
                        ("owner", "write deploy approve"), ("reviewer", "write approve")]:
        keys[who] = secrets.token_hex(32)
        file = private(root / who, keys[who])
        settings += f"[[tokens]]\nfile='{file}'\n"
        settings += "".join(f"{p}=['app']\n" for p in scopes.split())
    config = private(root / "server", settings)
    base = "/api/repos/app/deployments"
    with subprocess.Popen([binary, "server", "start", "--config", config],
                          stderr=subprocess.PIPE, text=True) as proc:
        try:
            assert select.select([proc.stderr], [], [], 10)[0]
            line = proc.stderr.readline()
            assert line.startswith("ZipCI listening on 127.0.0.1:"), line
            port = int(line.rsplit(":", 1)[1])

            def api(who="owner", suffix="", body=None, status=200, csrf=True):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                headers = {"Authorization": "Bearer " + keys[who], "Content-Type": "application/json"}
                if csrf:
                    headers["X-ZipCI-Request"] = "1"
                conn.request("GET" if body is None else "POST", base + suffix,
                             None if body is None else json.dumps(body), headers=headers)
                response = conn.getresponse()
                data = response.read()
                conn.close()
                assert response.status == status, (suffix, status, response.status, data)
                if status == 200:
                    assert str(root).encode() not in data
                    return json.loads(data)

            create = dict(environment="production", run_id=1)
            assert not api("reader")["environments"][0]["can_deploy"]
            for who in ("reader", "writer", "reviewer"):
                api(who, body=create, status=403)
            api(body=create, csrf=False, status=403)
            api(body=dict(create, sha="a"*40), status=422)
            api(body=dict(create, run_id=2), status=409)
            api(body=dict(create, run_id=3), status=409)
            pending = api(body=create)
            assert pending["status"] == "pending" and not pending["can_approve"]
            assert pending["ref"] == "refs/heads/main" and pending["sha"] == "1"*40
            api(body=create, status=409)
            assert not api()["environments"][0]["can_deploy"]
            assert api("reviewer")["deployments"][0]["can_approve"]
            api("owner", "/1/reject", {}, 403)
            assert api("reviewer", "/1/reject", {})["status"] == "rejected"
            api("reviewer", "/1/reject", {}, 409)
            assert not (root / "ran").exists()
        finally:
            proc.terminate()
            proc.communicate(timeout=5)


with tempfile.TemporaryDirectory() as tmp:
    test(sys.argv[1], Path(tmp).resolve())
