"""Exercise the setup CLI with a stateful Cloudflare API double."""
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile

account, zone = "a" * 32, "b" * 32
tunnel = "550e8400-e29b-41d4-a716-446655440000"
viewer = """listen = "127.0.0.1:18744"
public_url = "https://ci.example.org"
dispatch = false
[repos]
demo = "/private/repo.toml"
[github]
client_id = "private-client"
secret_file = "/private/secret"
[[github.users]]
id = 42
read = ["demo"]
"""
adapter = f"""#!{sys.executable} -I
import json, sys
from pathlib import Path
from urllib.parse import urlsplit, parse_qs
account, zone, tunnel = {account!r}, {zone!r}, {tunnel!r}
""" + """
root = Path(__file__).parent
token = (root / "token").read_text()
args = sys.argv[1:]
url = urlsplit(args[-1])
with (root / "requests").open("a") as log:
    print(args[args.index("--request")+1], url.path, file=log)
assert args[0] == "--disable" and args[args.index("--proto")+1] == "=https"
method=args[args.index("--request")+1]
lines=sys.stdin.read().splitlines()
assert args[args.index("--config")+1] == "-"
assert all(token not in arg for arg in args) and "Authorization: Bearer " + token in lines[0]
body = None if method == "GET" else json.loads(json.loads(lines[1].removeprefix("data-binary = ")))
assert all("unrelated.example.org" not in a for a in args)
assert url.scheme == "https" and url.netloc == "api.cloudflare.com"
base = f"/client/v4/accounts/{account}/cfd_tunnel/{tunnel}"
zone_path = f"/client/v4/zones/{zone}"
other = dict(hostname="unrelated.example.org", service="http://127.0.0.1:8000")
meta = dict(id=tunnel, config_src="cloudflare", name="shared")
if (root/"local").exists():
    meta["config_src"] = "local"
routes = {zone_path: dict(id=zone, name="example.org", account=dict(id=account)), base: meta}
if url.path == zone_path + "/dns_records":
    host = body["name"] if method == "POST" else parse_qs(url.query)["name"][0]
    assert host in ("ci.example.org", "web.example.org")
    store = root / ("records" if host == "ci.example.org" else "web-records")
    if method == "POST":
        assert body == dict(name=host, type="CNAME", proxied=True, ttl=1,
                            content=tunnel+".cfargotunnel.com")
        store.write_text(json.dumps([body]))
        result = body
    else:
        assert method == "GET"
        result = json.loads(store.read_text())
elif url.path == base.rsplit("/", 1)[0]:
    if method == "POST":
        assert body == dict(config_src="cloudflare", name="new viewer")
        (root / "created").touch()
        result = dict(id=tunnel, token="hidden-connector-token")
    else:
        assert method == "GET"
        name = parse_qs(url.query)["name"][0]
        result = [meta] if name == "shared" else []
        if (root/"created").exists():
            result = [dict(meta, name="new viewer")]
elif url.path.startswith(f"/client/v4/accounts/{account}/access/"):
    kind = url.path.rsplit("/", 1)[-1]
    store = root / kind
    if kind == "organizations":
        assert method == "GET"
        result = dict(auth_domain="example.cloudflareaccess.com")
    elif kind in ("apps","policies"):
        if method == "GET":
            result = [json.loads(store.read_text())] if store.exists() else []
        else:
            assert method == "POST" and body["name"] == "ZipCI ci.example.org"
            if kind == "policies":
                assert body["decision"] == "allow"
                assert body["include"] == [{"email":{"email":"me@example.org"}}]
                result = dict(body, id="a"*8+tunnel[8:], reusable=True)
            else:
                assert body["type"] == "self_hosted" and body["domain"] == "ci.example.org"
                assert body["destinations"] == [dict(type="public", uri="ci.example.org")]
                assert body["policies"] == [dict(id="a"*8+tunnel[8:], precedence=1)]
                result = dict(body, id="b"*8+tunnel[8:], aud="c"*64)
            store.write_text(json.dumps(result))
    else:
        raise AssertionError(kind)
elif url.path == base + "/token":
    assert method == "GET"
    result = "hidden-connector-token"
elif url.path == base + "/configurations":
    store = root / "config"
    if not store.exists():
        config = dict(ingress=[other, dict(service="http_status:403")], originRequest=dict(connectTimeout=12))
        store.write_text(json.dumps(dict(version=4, config=config)))
    result = json.loads(store.read_text())
    if method == "PUT":
        if result["config"] in (None, {}):
            assert body["config"] == dict(ingress=[
                dict(hostname="ci.example.org", service="http://127.0.0.1:18744"),
                dict(service="http_status:404"),
            ])
        elif (root/"created").exists():
            assert body["config"]["ingress"][-1] == dict(service="http_status:404")
        else:
            assert body["config"]["ingress"][0] == other
            assert body["config"]["ingress"][-1] == dict(service="http_status:403")
            assert body["config"]["originRequest"] == dict(connectTimeout=12)
        assert "warp-routing" not in body["config"]
        result = dict(version=5,config=body["config"])
        store.write_text(json.dumps(result))
    else:
        assert method == "GET"
        if isinstance(result.get("config"), dict):
            result["config"]["warp-routing"] = {"enabled": True}
        if (root/"drift").exists():
            result["version"] += (root/"requests").read_text().count("/configurations")
else:
    assert method == "GET"
    result = routes[url.path]
print(json.dumps(dict(success=True, result=result, result_info=dict(page=1, total_pages=1))))
"""

with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp).resolve()
    token = secrets.token_hex(16)
    for name, contents in [("viewer", viewer), ("token", token), ("curl", adapter)]:
        path = root / name
        path.write_text(contents)
        path.chmod(0o700 if name == "curl" else 0o600)
    command = [sys.argv[1], "server", "cloudflare", "setup", "--config", root / "viewer",
               "--api-token-file", root / "token", "--account", account, "--zone", zone,
               "--tunnel", tunnel, "--dry-run", "--json"]
    for records in [[], [dict(id="c"*32, name="ci.example.org", type="A", content="192.0.2.1")]]:
        (root / "records").write_text(json.dumps(records))
        (root / "requests").write_text("")
        run = subprocess.run(command, env=dict(os.environ, PATH=str(root)), capture_output=True, text=True)
        requests = (root / "requests").read_text().splitlines()
        assert requests and all(line.startswith("GET ") for line in requests)
        assert all(s not in run.stdout + run.stderr for s in [token, "unrelated.example.org", "private-client"])
        if records:
            assert run.returncode != 0
        else:
            assert run.returncode == 0, run.stderr
            plan = json.loads(run.stdout)
            assert plan["ok"] and plan["dry_run"] and plan["tunnel_id"] == tunnel
            assert plan["update_ingress"] and plan["create_dns"] == ["ci.example.org"]

    def apply(*extra, fail=False):
        (root/"requests").write_text("")
        run = subprocess.run(command+list(extra), env=dict(os.environ, PATH=str(root)),
                             capture_output=True, text=True, timeout=30)
        assert all(s not in run.stdout+run.stderr for s in [token, "unrelated.example.org", "private-client"])
        assert "hidden-connector-token" not in run.stdout+run.stderr
        assert (run.returncode != 0) == fail, run.stderr
        writes = [line.split()[0] for line in (root/"requests").read_text().splitlines()
                  if not line.startswith("GET ")]
        return writes, None if fail else json.loads(run.stdout)

    command.remove("--dry-run")
    command[command.index(tunnel)] = "shared"
    assert apply(fail=True)[0] == []  # The A record still conflicts.
    (root/"records").write_text("[]")
    # A missing or malformed field must not trigger writes.
    for state in [dict(version=0), dict(version=0, config=[]), dict(config=None),
                  dict(version=1, config=dict(ingress=[])),
                  dict(version=1, config=dict(originRequest={}))]:
        (root/"config").write_text(json.dumps(state))
        assert not apply(fail=True)[0]
    # A private-only tunnel starts with null. After a reset GET adds only warp-routing.
    for state in [dict(version=0, config=None), dict(version=2, config={})]:
        (root/"config").write_text(json.dumps(state))
        writes, result = apply("--dry-run")
        assert not writes and not result["create_tunnel"] and result["update_ingress"]
        (root/"drift").touch()
        assert not apply(fail=True)[0]
        (root/"drift").unlink()
        assert apply()[0] == ["PUT", "POST"]
        assert not apply()[0]
        (root/"config").unlink()
        (root/"records").write_text("[]")
    (root/"drift").touch()
    assert apply(fail=True)[0] == []
    (root/"drift").unlink()
    assert apply()[0] == ["PUT", "POST"]
    writes, result = apply()
    assert not writes and not result["update_ingress"] and not result["create_dns"]
    assert "/token" not in (root/"requests").read_text()

    command[command.index(account)] = account.upper()
    command[command.index(zone)] = zone.upper()
    (root/"web-records").write_text("[]")
    public = ["--public-app", "web.example.org=127.0.0.1:3010"]
    writes, result = apply(*public)
    assert writes == ["PUT", "POST"] and result["create_dns"] == ["web.example.org"]
    cfg = json.loads((root/"config").read_text())["config"]
    assert cfg["ingress"][-2] == dict(hostname="web.example.org", service="http://127.0.0.1:3010")
    assert not apply(*public)[0]

    command[command.index("shared")] = "new viewer"
    assert not apply(fail=True)[0]  # --tunnel must never implicitly create
    command[command.index("--tunnel")] = "--create"
    assert not apply(fail=True)[0]  # the previous CNAME belongs to a different tunnel
    (root/"records").write_text("[]")
    writes, result = apply("--dry-run")
    assert not writes and result["create_tunnel"] and result["tunnel_id"] is None
    connector = root / "cloudflared"
    connector.write_text(f"""#!{sys.executable} -I
import os, sys
from pathlib import Path
if sys.argv[1:3] == ["tunnel","--config"]:
    assert sys.argv[4:] == ["ingress","validate"]
    assert "ci.example.org" in Path(sys.argv[3]).read_text()
elif sys.argv[1:] != ["--version"]:
    assert sys.argv[1:] == ["tunnel", "run"]
    assert os.environ["TUNNEL_TOKEN"] == "hidden-connector-token"
    Path(__file__).with_name("started").touch()
""")
    connector.chmod(0o700)
    writes, result = apply("--run")
    assert writes == ["POST", "PUT", "POST"] and result["create_tunnel"]
    assert (root/"started").exists()
    writes, result = apply()
    assert not writes and not result["create_tunnel"]
    grant = ["--access-email","me@example.org"]
    writes, result = apply(*grant,"--dry-run")
    assert not writes and result["create_access"] and result["update_ingress"]
    assert apply(*grant)[0] == ["POST","POST","PUT"]
    cfg = json.loads((root/"config").read_text())["config"]
    assert cfg["ingress"][0]["originRequest"]["access"] == dict(
        required=True, teamName="example", audTag=["c"*64])
    assert not apply(*grant)[0]
    assert not apply("--access-email", "other@example.org", fail=True)[0]
    app = json.loads((root/"apps").read_text())
    app["destinations"][0]["uri"] = "https://ci.example.org/"
    (root/"apps").write_text(json.dumps(app))
    assert not apply(*grant)[0]
    app["destinations"][0]["overrides"] = [dict(behavior="public", path_pattern="/api/*")]
    (root/"apps").write_text(json.dumps(app))
    assert not apply(*grant,fail=True)[0]
    for domain in ["*.example.org", "ci*.example.org", "*.*.org/auth/*", "https://ci.example.org"]:
        (root/"apps").write_text(json.dumps({"name":"Unrelated","domain":domain}))
        assert not apply(*grant,fail=True)[0]
    (root/"apps").write_text(json.dumps({"name":"Other","destinations":[
        {"type":"public","uri":"https://ci.example.org:443/api/*"}]}))
    assert not apply(*grant,fail=True)[0]

    command[command.index("--create")] = "--tunnel"
    command[command.index("new viewer")] = tunnel
    local = root / "local"
    original = f"""tunnel: {tunnel}
credentials-file: /etc/cloudflared/existing.json
ingress:
  # Existing routes and settings must survive
  - hostname: app.example.org
    service: http://127.0.0.1:8081
  - service: http_status:403
"""
    local.write_text(original)
    local.chmod(0o600)
    for group in set(os.getgroups()) - {local.stat().st_gid}:
        try:
            os.chown(local, -1, group)
            break
        except PermissionError:
            pass
    expected_group = local.stat().st_gid
    assert not apply(fail=True)[0]
    command += ["--local-config",local]
    assert not apply("--dry-run")[0] and local.read_text() == original
    assert not list(root.glob("*.bak"))
    writes, result = apply()
    assert not writes and Path(result["backup"]).read_text() == original
    assert local.stat().st_gid == expected_group and local.stat().st_mode & 0o777 == 0o600
    assert "/configurations" not in (root/"requests").read_text()
    merged = local.read_text()
    assert merged.startswith(original.split("  - service: http_status")[0])
    assert "ci.example.org" in merged and merged.endswith("  - service: http_status:403\n")
    assert not apply()[1]["backup"] and local.read_text() == merged
    local.write_text(original.replace("http_status:403", "http://127.0.0.1:8082"))
    (root/"records").write_text("[]")
    assert not apply("--confirm-reloaded",fail=True)[0]
    writes, result = apply()
    assert not writes and result["pending_dns"] == ["ci.example.org"]
    assert not apply()[0]
    assert apply("--confirm-reloaded")[0] == ["POST"]
    local.write_text(original.replace(tunnel, "c"*8+tunnel[8:]))
    assert not apply(fail=True)[0]
