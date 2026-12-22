"""Exercise the setup CLI with a local, read-only Cloudflare API double."""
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
assert args[args.index("--config")+1] == "-" and args[args.index("--request")+1] == "GET"
assert all(token not in arg for arg in args) and "Authorization: Bearer " + token in sys.stdin.read()
assert url.scheme == "https" and url.netloc == "api.cloudflare.com"
base = f"/client/v4/accounts/{account}/cfd_tunnel/{tunnel}"
zone_path = f"/client/v4/zones/{zone}"
other = dict(hostname="unrelated.example.org", service="http://127.0.0.1:8000")
routes = {zone_path: dict(id=zone, name="example.org", account=dict(id=account)),
          base: dict(id=tunnel, config_src="cloudflare", name="shared"),
          base + "/configurations": dict(version=4, config=dict(ingress=[other, dict(service="http_status:404")]))}
if url.path == zone_path + "/dns_records":
    assert parse_qs(url.query)["name"] == ["ci.example.org"]
    result = json.loads((root / "records").read_text())
else:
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
