"""Run a real loopback server with a synthetic ledger and temporary operator command."""
from concurrent.futures import ThreadPoolExecutor
import fcntl
import http.client
import json
import os
import time
from pathlib import Path
import secrets
import select
import sqlite3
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
    runs.append(dict(runs[2], id=5, phase="success", job="unit", rerun_of=3))
    private(state / "runs.json", json.dumps(dict(repo="example/app", branch="main", runs=runs)))
    command = private(root / "command", f"""#!/bin/sh
set -e
[ -z "$DEPLOY_TEST_CANARY" ]
printf '%s\\n' "$@" >> '{root}/ran'
echo private-output >&2
while [ -f '{root}/hold' ]; do sleep 0.05; done
if [ -f '{root}/timeout' ]; then
    (sleep 2; touch '{root}/leak') &
    wait
fi
[ ! -f '{root}/fail' ]
""")
    command.chmod(0o700)
    settings = f"""dispatch=false
listen='127.0.0.1:0'
[repos]
app='{repo}'
[[environments]]
repo='app'
name='production'
command='{command}'
[[environments]]
repo='app'
name='test'
command='{command}'
approval=false
timeout_secs=1
[[environments]]
repo='app'
name='uat'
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
                          stderr=subprocess.PIPE, text=True,
                          env=dict(os.environ, DEPLOY_TEST_CANARY="private")) as proc:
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
                if status is None:
                    return response.status
                assert response.status == status, (suffix, status, response.status, data)
                if status == 200:
                    assert str(root).encode() not in data
                    return json.loads(data)

            def cli(who, *args, error=None):
                path = root / "client"
                private(path, f'server="http://127.0.0.1:{port}"\ntoken_file="{who}"')
                result = subprocess.run([binary, "deploy", *args, "--config", path, "--repo", "app", "--json"],
                                        capture_output=True, timeout=10, text=True)
                if error:
                    assert result.returncode and error in result.stderr, result.stderr
                    return
                assert not result.returncode, result.stderr
                return json.loads(result.stdout)

            create = dict(environment="production", run_id=1)
            assert cli("reader", "list") == api("reader")
            cli("writer", "request", "1", "--environment", "production", error="403")
            cli("owner", "request", "1", error="--environment required")
            cli("owner", "approve", "1", "--environment", "test", error="zipci deploy")
            assert not api("reader")["environments"][0]["can_deploy"]
            for who in ("reader", "writer", "reviewer"):
                api(who, body=create, status=403)
            api(body=create, csrf=False, status=403)
            api(body=dict(create, sha="a"*40), status=422)
            api(body=dict(create, run_id=2), status=409)
            api(body=dict(create, run_id=3), status=409)
            api(body=dict(create, run_id=5), status=409)
            pending = cli("owner", "request", "1", "--environment", "production")
            assert pending["status"] == "pending" and not pending["can_approve"]
            assert pending["ref"] == "refs/heads/main" and pending["sha"] == "1"*40
            api(body=create, status=409)
            assert not api()["environments"][0]["can_deploy"]
            assert api("reviewer")["deployments"][0]["can_approve"]
            api("owner", "/1/reject", {}, 403)
            assert cli("reviewer", "reject", "1")["status"] == "rejected"
            api("reviewer", "/1/reject", {}, 409)
            assert not (root / "ran").exists()

            def wait_for(deploy_id, status):
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    current = next(d for d in api()["deployments"] if d["id"] == deploy_id)
                    if current["status"] == status:
                        assert current["finished"] and current["started"]
                        return current
                    time.sleep(0.05)
                raise AssertionError((status, current))

            (root / "hold").touch()
            assert api(body=create)["id"] == 2
            for who in ("owner", "writer", "reader"):
                api(who, "/2/approve", {}, 403)
            assert cli("reviewer", "approve", "2")["status"] == "running"
            api("reviewer", "/2/approve", {}, 409)
            api(body=create, status=409)
            (root / "hold").unlink()
            wait_for(2, "success")
            assert (root / "ran").read_text().splitlines() == [
                "--repo", "example/app", "--environment", "production",
                "--deployment-id", "2", "--run-id", "1",
                "--sha", "1"*40, "--ref", "refs/heads/main",
            ]
            assert api()["environments"][0]["current"] == 2
            auto = dict(create, environment="test")
            (root / "fail").touch()
            assert api(body=auto)["status"] == "running"
            wait_for(3, "failure")
            (root / "fail").unlink()
            (root / "timeout").touch()
            assert api(body=auto)["id"] == 4
            wait_for(4, "failure")
            time.sleep(1.2)
            assert not (root / "leak").exists()
            assert api()["environments"][1]["current"] is None
            (root / "timeout").unlink()

            # Publish a newer revision and roll it back to the prior success.
            api(suffix="/2/rollback", body={}, status=409)
            assert api(body=dict(create, run_id=4))["id"] == 5
            api("reviewer", "/5/approve", {})
            latest = wait_for(5, "success")
            assert latest["can_rollback"] and latest["previous_id"] == 2
            assert not api("reviewer")["deployments"][0]["can_rollback"]
            api("reviewer", "/5/rollback", {}, 403)
            api("owner", "/5/rollback", {"run_id": 3}, 422)
            with sqlite3.connect(state / "history.sqlite3") as db:
                db.execute("DELETE FROM runs WHERE id=1")
            rollback = cli("owner", "rollback", "5")
            assert rollback["rollback_of"] == 5 and rollback["run_id"] == 1
            assert rollback["status"] == "pending" and rollback["sha"] == "1"*40
            api(suffix="/5/rollback", body={}, status=409)
            api("owner", "/6/approve", {}, 403)
            assert api("reviewer", "/6/approve", {})["status"] == "running"
            wait_for(6, "success")
            assert (root / "ran").read_text().splitlines()[-6:] == [
                "--run-id", "1", "--sha", "1"*40, "--ref", "refs/heads/main",
            ]
            api(suffix="/5/rollback", body={}, status=409)
            assert api()["environments"][0]["current"] == 6
            assert cli("owner", "list", "--before", "5")["deployments"][0]["id"] == 4

            # Crash with one pending request and another environment in flight.
            assert api(body=dict(create, environment="uat", run_id=4))["status"] == "pending"
            before = (root / "ran").read_text()
            hold = root / "hold"
            hold.touch()
            assert api(body=dict(create, run_id=4))["id"] == 8
            assert api("reviewer", "/8/approve", {})["status"] == "running"
            deadline = time.monotonic() + 5
            while (root / "ran").read_text() == before:
                assert time.monotonic() < deadline
                time.sleep(0.01)
            proc.kill()
            proc.wait(timeout=5)
            with (state / "deploy.lock").open("a") as lease:
                try:
                    fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    pass
                else:
                    raise AssertionError("running command lost its lease")
                hold.unlink()
                while True:
                    try:
                        fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        break
                    except BlockingIOError:
                        assert time.monotonic() < deadline
                        time.sleep(0.05)
            completed = (root / "ran").read_text()
            # A pre-upgrade environment may have later releases despite
            # multiple interrupted commands, with a stale rollback chain.
            with sqlite3.connect(state / "history.sqlite3") as db:
                for status in ("interrupted", "interrupted", "success", "interrupted"):
                    db.execute("""INSERT INTO deployments(
                        environment,run_id,sha,ref,status,requester,created,started,finished)
                        SELECT 'test',run_id,sha,ref,?,requester,created,started,finished
                        FROM deployments WHERE id=4""", (status,))
            with subprocess.Popen([binary, "server", "start", "--config", config],
                                  stderr=subprocess.PIPE, text=True) as restarted:
                try:
                    assert select.select([restarted.stderr], [], [], 10)[0]
                    line = restarted.stderr.readline()
                    assert line.startswith("ZipCI listening on 127.0.0.1:"), line
                    port = int(line.rsplit(":", 1)[1])
                    restored = api()
                    prod, test_env, uat = restored["environments"]
                    assert uat["uncertain"] is None and uat["can_deploy"]
                    assert prod["current"] is None and not prod["can_deploy"]
                    assert prod["uncertain"]["id"] == 8 and not prod["uncertain"]["can_reconcile"]
                    assert not any(d["can_rollback"] for d in restored["deployments"])
                    pending = next(d for d in restored["deployments"] if d["id"] == 7)
                    assert pending["status"] == "interrupted" and not pending["started"]
                    api("reviewer", "/7/approve", {}, 409)
                    api("reviewer", "/7/confirm-applied", {}, 409)
                    api(body=dict(create, run_id=4), status=409)
                    api(suffix="/6/rollback", body={}, status=409)
                    for who in ("reader", "writer", "owner"):
                        api(who, "/8/confirm-applied", {}, 403)
                    api("reviewer", "/8/confirm-applied", {}, 403, csrf=False)
                    api("reviewer", "/8/confirm-applied", {"sha": "a"*40}, 422)
                    # Current recovery information survives history pagination.
                    info = api("reviewer", "?before=5")["environments"][0]["uncertain"]
                    assert info["can_reconcile"] and info["previous_id"] == 6
                    with ThreadPoolExecutor(max_workers=2) as pool:
                        outcomes = [pool.submit(api, "reviewer", "/8/confirm-applied", {}, None)
                                    for _ in range(2)]
                        assert sorted(f.result() for f in outcomes) == [200, 409]
                    api("reviewer", "/8/confirm-unchanged", {}, 409)
                    assert api()["environments"][0]["current"] == 8
                    rollback = api(suffix="/8/rollback", body={})
                    assert rollback["rollback_of"] == 8 and rollback["run_id"] == 1
                    assert rollback["status"] == "pending" and rollback["sha"] == "1"*40

                    assert test_env["uncertain"]["id"] == 9
                    api("reviewer", "/10/confirm-applied", {}, 403)
                    unchanged = api("reviewer", "/9/confirm-unchanged", {})
                    assert unchanged["status"] == "unchanged" and unchanged["reconciled"]
                    assert api()["environments"][1]["uncertain"]["id"] == 10
                    confirmed = api("reviewer", "/10/confirm-applied", {})
                    assert confirmed["status"] == "success" and confirmed["reconciled"]
                    assert api()["environments"][1]["uncertain"]["id"] == 12
                    api("reviewer", "/12/confirm-unchanged", {})
                    restored = api()
                    assert restored["environments"][1]["current"] == 11
                    latest = next(d for d in restored["deployments"] if d["id"] == 11)
                    assert latest["can_rollback"] and latest["previous_id"] == 10
                    with sqlite3.connect(state / "history.sqlite3") as db:
                        decisions = db.execute("""SELECT deployment_id, applied, length(reconciler)
                            FROM deployment_reconciliations ORDER BY deployment_id""").fetchall()
                        assert decisions == [(8, 1, 32), (9, 0, 32), (10, 1, 32), (12, 0, 32)]
                    assert (root / "ran").read_text() == completed
                finally:
                    restarted.terminate()
                    restarted.communicate(timeout=5)
        finally:
            (root / "hold").unlink(missing_ok=True)
            proc.terminate()
            assert "private-output" not in proc.communicate(timeout=5)[1]


with tempfile.TemporaryDirectory() as tmp:
    test(sys.argv[1], Path(tmp).resolve())
