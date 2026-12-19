"""Embedded Linux worker environment builder. All inputs are data, never host commands."""
import base64
from concurrent.futures import ThreadPoolExecutor
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import pwd
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import types

ROOT = Path("/srv/zipci")
LIMIT = 8 << 20
MAX_DEPS = 2048
MAX_ARCHIVE = 128 << 20
MAX_TOTAL = 512 << 20
RECIPE = "noble-1"
TOOLS = {"python": "3.12", "node": "22.23.4", "go": "1.22", "rust": "1.91",
         "postgres": "16", "redis": "7", "uv": "0.8.22"}
NODE = {
    "18.20.8": "5467ee62d6af1411d46b6a10e3fb5cacc92734dbcef465fea14e7b90993001c9",
    "20.19.5": "315046739a513a70e03a4a55a8afda8cf979f30852e576075c340084e3f8ac0f",
    "22.23.4": "1805bcd35e6815559bd2eb97db438d3fdb0eb3a5e6a977b7c1badca76337e9ce",
    "24.11.1": "60e3b0a8500819514aca603487c254298cd776de0698d3cd08f11dba5b8289a8",
}
UV = {
    "0.8.22": "741ff1f5742c5a4a25d2f829e8395355e43f7a5ae2ebc6368e9ae2df0efb69cf",
    "0.9.9": "9ec303873e00deed44d1b2b52b85ab7aa55d849588d7242298748390eaea07ef",
    "0.10.2": "6aa4576c31f791c0b9d4739e256d07358d45e7535695287fec03cf6839e25512",
}
ENV = {"LANG": "C.UTF-8", "HOME": "/", "PATH": "/usr/sbin:/usr/bin:/sbin:/bin"}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def stream_checksum(stream, algorithm="sha256"):
    h = hashlib.new(algorithm)
    for chunk in iter(lambda: stream.read(1 << 20), b""):
        h.update(chunk)
    return h.hexdigest()


def checksum(path, algorithm="sha256"):
    with path.open("rb") as stream:
        return stream_checksum(stream, algorithm)


def guest_digest(dest=None):
    """Pin the running CLI during lookup and verify its worker-side copy before archiving."""
    path = Path(sys.argv[1])
    require(path.is_absolute(), "expected absolute worker executable path")
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    with os.fdopen(fd, "rb") as stream:
        require(stat.S_ISREG(os.fstat(fd).st_mode), "invalid worker executable")
        if dest is None:
            return stream_checksum(stream)
        with dest.open("xb") as output:
            shutil.copyfileobj(stream, output)
    return checksum(dest)


def identity(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def normalized(request):
    require(isinstance(request, dict) and not request.keys() - {"tools", "locks", "versions"},
            "expected tools, versions and optional public lockfiles")
    tools = request.get("tools")
    require(isinstance(tools, list) and tools and all(isinstance(t, str) and t in TOOLS for t in tools),
            "unsupported runtime (choose python, node, rust, go, postgres, redis or uv)")
    tools = set(tools)
    if "uv" in tools:
        tools.add("python")
    versions = request.get("versions", {})
    require(isinstance(versions, dict) and versions.keys() <= tools, "unexpected tool version")
    selected = {}
    for tool in sorted(tools):
        version = versions.get(tool, TOOLS[tool])
        available = {"node": NODE, "uv": UV}.get(tool, [TOOLS[tool]])
        require(isinstance(version, str) and re.fullmatch(r"[0-9]{1,3}(?:\.[0-9]{1,3}){0,2}", version),
                "expected a numeric runtime version")
        matches = [v for v in available if v == version or v.startswith(version + ".")]
        require(len(matches) == 1, f"unsupported {tool} version (available: {', '.join(available)})")
        selected[tool] = matches[0]
    locks = request.get("locks", {})
    require(isinstance(locks, dict) and len(locks) <= 64, "too many lockfiles")
    for path, body in locks.items():
        require(re.fullmatch(r"[a-zA-Z0-9_@./+-]{1,512}", path)
                and not (set(path.split("/")) & {"", ".", ".."}) and isinstance(body, str),
                "invalid lockfile entry")
    return selected, locks


def run(args, *, timeout=600, env=None, user=None):
    creds = {} if user is None else dict(user=user.pw_uid, group=user.pw_gid, extra_groups=[])
    proc = subprocess.run(args, cwd="/", env=env or ENV, timeout=timeout, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, **creds)
    if proc.returncode:
        # Project data and package URLs must not escape in server errors.
        print(str(args[0]), "exit", proc.returncode, file=sys.stderr)
        raise RuntimeError(f"{Path(args[0]).name} failed during runtime preparation")
    return proc.stdout


def fetch(user, url, target, digest, algorithm="sha256", *, redirect=False, limit=MAX_ARCHIVE):
    """Only callers selecting pinned tool releases may follow HTTPS redirects."""
    args = ["/usr/bin/curl", "-qfsS", "--proto", "=https", "--proto-redir", "=https",
            "--retry", "2", "--max-time", "180", "--max-filesize", str(limit)]
    if redirect:
        args.append("-L")
    with tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as tmp:
        stage = Path(tmp.name)
        try:
            # curl writes only to a pipe. Never grant a subprocess a writable
            # handle on a package or allow older curl releases to ignore the cap.
            with subprocess.Popen([*args, "--", url], env=ENV, cwd="/", stdin=subprocess.DEVNULL,
                                  user=user.pw_uid, group=user.pw_gid, extra_groups=[],
                                  stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as child:
                try:
                    while data := child.stdout.read(256 << 10):
                        require(tmp.tell() + len(data) <= limit, "download exceeds limit")
                        tmp.write(data)
                    require(child.wait(timeout=10) == 0, "could not download a public runtime input")
                finally:
                    if child.poll() is None:
                        child.kill()
            tmp.flush()
            if digest:
                require(checksum(stage, algorithm) == digest, "runtime input checksum mismatch")
            os.fchmod(tmp.fileno(), 0o444)
            os.replace(stage, target)
        finally:
            stage.unlink(missing_ok=True)


def cached(user, folder, url, digest, algorithm="sha256", **options):
    require(re.fullmatch(r"[a-f0-9]{64}|[a-f0-9]{128}", digest), "invalid digest")
    dest = folder / digest
    if not dest.exists():
        fetch(user, url, dest, digest, algorithm, **options)
    else:
        require(checksum(dest, algorithm) == digest, "cached runtime input checksum mismatch")
    return dest


def packages(tools):
    base = {"bash", "coreutils", "dash", "tar", "gzip", "diffutils", "util-linux", "findutils",
            "grep", "sed", "gawk", "g++", "make", "git", "mount", "tini", "iproute2", "python3-minimal",
            "libc-bin", "libstdc++6", "libpython3.12-stdlib", "ca-certificates", "tzdata"}
    for tool in tools:
        base.update({
            "python": ["python3-venv", "python3-dev"],
            "go": ["golang-1.22-go"],
            "rust": ["rustc-1.91", "cargo-1.91"],
            "postgres": ["postgresql-16", "postgresql-client-16"],
            "redis": ["redis-server", "redis-tools"],
        }.get(tool, []))
    return sorted(base)


def apt(folder, tools):
    """Resolve against the signed guest distribution, independent of host repositories."""
    for name in ("lists", "archives", "logs", "empty"):
        (folder / name).mkdir(mode=0o755, exist_ok=True)
        (folder / name).chmod(0o755)
    (folder / "status").touch()
    (folder / "sources.list").write_text("".join(
        "deb [arch=amd64 signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg] "
        f"https://archive.ubuntu.com/ubuntu {suite} main universe\n"
        for suite in ("noble", "noble-updates", "noble-security")))
    config = folder / "apt.conf"
    config.write_text(f'''Dir::Etc::parts "-";
Dir::Etc::main "-";
Dir::Etc::sourceparts "-";
Dir::Etc::sourcelist "{folder}/sources.list";
Dir::Etc::preferencesparts "-";
Dir::Etc::preferences "-";
Dir::Etc::trustedparts "-";
Dir::Etc::netrc "-";
Dir::Etc::netrcparts "-";
Dir::Cache "{folder}";
Dir::State "{folder}";
Dir::State::status "{folder}/status";
Dir::Log "{folder}/logs";
Acquire::Languages "none";
Acquire::Retries "2";
APT::Keep-Downloaded-Packages "true";
''')
    env = dict(ENV, APT_CONFIG=str(config), DEBIAN_FRONTEND="noninteractive")
    apt_get = ["/usr/bin/apt-get", "-q", "--no-install-recommends", "-y"]
    run([*apt_get, "update", "--error-on=any"], env=env, timeout=900)
    install = [*apt_get, "--download-only", "install", *packages(tools)]
    listing = run([*install, "--print-uris", "-o", "Dir::Cache::archives=" + str(folder / "empty")],
                  env=env).decode()
    files = []
    for line in listing.splitlines():
        if line.startswith("'"):
            url, name, size, _ = line.split()
            require(url.startswith("'https://archive.ubuntu.com/ubuntu/") and
                    re.fullmatch(r"[a-zA-Z0-9+.%~_-]+\.deb", name), "unexpected APT archive")
            files.append((folder / "archives" / name, int(size)))
    require(0 < len(files) <= 800, "cannot resolve runtime packages")
    run(install, env=env, timeout=1800)
    require(all(p.is_file() and p.stat().st_size == n for p, n in files), "incomplete APT package set")
    return [p for p, _ in files]


# Staged dependencies are content-addressed package archives. They are never
# executed or unpacked by a host package manager. Resolution admits no custom
# registry, shell interpolation, editable path, extra index or bearer token.
NPM = "https://registry.npmjs.org/"
SAFE_VERSION = r"[0-9][A-Za-z0-9.+_-]{0,80}"


def npm(data):
    doc = json.loads(data)
    require(doc.get("lockfileVersion") in (2, 3) and isinstance(doc.get("packages"), dict),
            "expected package-lock.json v2 or v3")
    for name, pkg in doc["packages"].items():
        if not name or (pkg.get("inBundle") and not pkg.get("resolved")):
            continue
        url = pkg.get("resolved", "")
        integrity = pkg.get("integrity", "")
        require(url.startswith(NPM) and re.fullmatch(
            r"(?:@[a-zA-Z0-9._-]+/)?[a-zA-Z0-9._-]+/-/[a-zA-Z0-9.+_-]+\.tgz", url[len(NPM):])
            and ".." not in url and re.fullmatch(r"sha512-[A-Za-z0-9+/]{86}==", integrity),
            "npm requires public registry tarballs with sha512 integrity")
        yield "npm/" + url[len(NPM):], url, base64.b64decode(integrity[7:], validate=True).hex(), "sha512"


def crates(data):
    try:
        import tomllib
    except ImportError:
        raise ValueError("Cargo.lock requires Python 3.11+ on the worker") from None
    doc = tomllib.loads(data)
    require(isinstance(doc.get("package"), list), "expected Cargo.lock packages")
    for pkg in doc["package"]:
        if "source" not in pkg:
            continue
        name, version, digest = pkg.get("name", ""), pkg.get("version", ""), pkg.get("checksum", "")
        require(pkg["source"] == "registry+https://github.com/rust-lang/crates.io-index" and
                re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", name) and re.fullmatch(SAFE_VERSION, version)
                and re.fullmatch(r"[0-9a-f]{64}", digest), "only checksum-pinned crates.io packages are supported")
        filename = f"{name}-{version}.crate"
        yield "crates/" + filename, f"https://static.crates.io/crates/{name}/{filename}", digest, "sha256"


def requirements(data):
    for line in re.sub(r"\\\r?\n", " ", data).splitlines():
        line = line.partition("#")[0].strip()
        if not line:
            continue
        m = re.fullmatch(r"([a-zA-Z0-9][a-zA-Z0-9._-]{0,100})==(" + SAFE_VERSION +
                         r")((?:\s+--hash=sha256:[a-f0-9]{64})+)", line)
        require(m and ".." not in line, "Python needs exact package versions and sha256 wheel hashes")
        name, version, hashes = m.groups()
        yield re.sub("[-_.]+", "-", name).lower(), version, set(re.findall("[a-f0-9]{64}", hashes))


def wheel(name, version, hashes, doc):
    choices = []
    for item in doc["urls"]:
        url = item["url"]
        digest = item["digests"]["sha256"]
        filename = item["filename"]
        if item.get("yanked") or digest not in hashes or not filename.endswith(".whl"):
            continue
        if not re.fullmatch(r"https://files\.pythonhosted\.org/packages/[a-f0-9/]+/" +
                            r"[a-zA-Z0-9_.+-]+\.whl", url) or not url.endswith("/" + filename):
            continue
        package, py, abi, platform_tag = filename[:-4].rsplit("-", 3)
        if not ({"cp312", "py3", "py312"} & set(py.split("."))) or abi not in ("none", "abi3", "cp312"):
            continue
        if platform_tag != "any" and not re.fullmatch(r"manylinux[a-z0-9_.]*_x86_64", platform_tag):
            continue
        if re.sub("[-_.]+", "-", package.split("-")[0]).lower() == name:
            choices.append(("wheels/" + filename, url, digest, "sha256"))
    require(choices, "no hash-matched Python 3.12 Linux wheel for a requirement")
    return sorted(choices)[0]


def modules(data):
    for line in data.splitlines():
        if not line.strip():
            continue
        m = re.fullmatch(r"([A-Za-z0-9._~-]+(?:/[A-Za-z0-9._~-]+)+) "
                         r"(v[0-9][A-Za-z0-9._+-]{0,100})(/go.mod)? h1:([a-zA-Z0-9+/]{43}=)", line)
        require(m and all(s not in (".", "..") for s in m[1].split("/")), "unsupported go.sum entry")
        name, version, mod, h = m.groups()
        esc = re.sub("[A-Z]", lambda match: "!" + match[0].lower(), name)
        require(len(name) <= 256, "module path too long")
        suffix = ".mod" if mod else ".zip"
        path = f"{esc}/@v/{version}{suffix}"
        yield "go/" + path, "https://proxy.golang.org/" + path, base64.b64decode(h, validate=True).hex(), "go"


def manifest(tools, locks):
    result, wheels = {}, {}
    for path, data in locks.items():
        name = path.split("/")[-1]
        if "node" in tools and name == "package-lock.json":
            entries = npm(data)
        elif "rust" in tools and name == "Cargo.lock":
            entries = crates(data)
        elif "go" in tools and name == "go.sum":
            entries = modules(data)
        elif "python" in tools and re.fullmatch(r"(?:[a-z0-9_.-]*-)?requirements[a-zA-Z0-9_.-]*\.txt", name):
            for package, version, pins in requirements(data):
                require(wheels.setdefault((package, version), pins) == pins, "conflicting wheel hashes")
            entries = []
        else:
            raise ValueError("unrecognized lockfile or missing runtime")
        for key, url, digest, algo in entries:
            require(result.setdefault(key, (url, digest, algo)) == (url, digest, algo),
                    "conflicting dependency hashes")
        require(len(result) + len(wheels) <= MAX_DEPS, "too many locked packages")
    return result, wheels


def go_h1(path, mod):
    # The Go module checksum covers sorted internal paths and their hashes.
    import zipfile
    if mod:
        lines = [checksum(path) + "  go.mod\n"]
    else:
        with zipfile.ZipFile(path) as z:
            infos = z.infolist()
            require(len(infos) <= 50000 and sum(item.file_size for item in infos) <= MAX_TOTAL,
                    "oversized Go module")
            lines = []
            for item in sorted(infos, key=lambda x: x.filename):
                require("\n" not in item.filename and ".." not in item.filename.split("/")
                        and not item.filename.startswith("/"), "invalid Go module path")
                digest = hashlib.sha256()
                with z.open(item) as f:
                    for part in iter(lambda: f.read(1 << 20), b""):
                        digest.update(part)
                lines.append(digest.hexdigest() + "  " + item.filename + "\n")
    return hashlib.sha256("".join(lines).encode()).hexdigest()


def resolve_wheel(folder, user, entry):
    (name, version), hashes = entry
    record = folder / ("wheel-" + identity([name, version, sorted(hashes)]))
    if record.exists():
        return wheel(name, version, hashes, {"urls": [json.loads(record.read_text())]})
    with tempfile.TemporaryDirectory(dir=folder) as temp:
        path = Path(temp) / "meta"
        fetch(user, f"https://pypi.org/pypi/{name}/{version}/json", path, None, limit=4 << 20)
        result = wheel(name, version, hashes, json.loads(path.read_bytes()))
        target, url, digest, _ = result
        entry = {"filename": target.split("/")[1], "url": url, "digests": {"sha256": digest}}
        text_file(path, json.dumps(entry), 0o444)
        os.replace(path, record)
        return result


def locked(folder, user, plan):
    entries, wheels = plan
    entries = entries.copy()
    content = {}
    total = 0

    def add(key, path):
        nonlocal total
        total += path.stat().st_size
        require(total <= MAX_TOTAL, "locked downloads exceed 512 MiB")
        content[key] = path

    # Only queue one bounded batch at a time. Avoid a 2,048-package transfer
    # after the total size limit has already been exceeded.
    parallel = 6
    with ThreadPoolExecutor(max_workers=parallel) as pool:
        pending = sorted(wheels.items())
        for i in range(0, len(pending), parallel):
            block = pending[i:i + parallel]
            for key, url, digest, algo in pool.map(lambda x: resolve_wheel(folder, user, x), block):
                require(entries.setdefault(key, (url, digest, algo)) == (url, digest, algo),
                        "conflicting wheel hashes")
        require(len(entries) <= MAX_DEPS, "too many locked packages")
        pending = sorted((k, v) for k, v in entries.items() if v[2] != "go")
        for i in range(0, len(pending), parallel):
            block = pending[i:i + parallel]
            futures = [(key, pool.submit(cached, user, folder, *args)) for key, args in block]
            for key, result in futures:
                add(key, result.result())

    # Do not fork for archive checks until all download threads have joined.
    for key, (url, digest, algo) in sorted(entries.items()):
        if algo != "go":
            continue
        archive = folder / ("go-" + digest)
        with tempfile.TemporaryDirectory(dir=folder) as temp:
            path = Path(temp)
            path.chmod(0o711)
            raw = archive
            if not archive.exists():
                raw = path / "raw"
                fetch(user, url, raw, None)
            as_worker(user, lambda: require(go_h1(raw, key.endswith(".mod")) == digest,
                                           "Go module checksum mismatch"))
            if raw != archive:
                os.replace(raw, archive)
        add(key, archive)
    return content


def as_worker(user, operation):
    """Run image assembly and untrusted archive checks after dropping all groups."""
    require(user.pw_uid != 0 and user.pw_gid != 0, "a non-root worker is required")
    pid = os.fork()
    if pid == 0:
        try:
            os.setgroups([])
            os.setgid(user.pw_gid)
            os.setuid(user.pw_uid)
            os.chdir("/")
            os.umask(0o022)
            os.environ.clear()
            os.environ.update(ENV)
            operation()
        except BaseException as exc:
            print("worker stage failed:", type(exc).__name__, file=sys.stderr, flush=True)
            os._exit(1)
        os._exit(0)
    require(os.waitpid(pid, 0)[1] == 0, "worker stage failed during runtime preparation")


# The stock guest clears its environment and starts every task with /bin/sh.
# Preserve that interface for subshells, setting offline defaults once per job.
SHELL = r"""#!/bin/bash
if [[ -n "$ZIPCI_DEPS" && -z "$ZIPCI_INITIALIZED" ]]; then
    export ZIPCI_INITIALIZED=1
    export LANG=C.UTF-8 LC_ALL=C.UTF-8 PATH=/usr/local/bin:/usr/bin:/bin
    if [[ -d /opt/venv/bin ]]; then
        export VIRTUAL_ENV=/opt/venv PATH=/opt/venv/bin:$PATH
        export PIP_NO_INDEX=1 PIP_FIND_LINKS=/opt/zipci/wheels PIP_DISABLE_PIP_VERSION_CHECK=1
        export UV_NO_INDEX=1 UV_FIND_LINKS=/opt/zipci/wheels UV_PYTHON_DOWNLOADS=never
    fi
    if [[ -d /opt/zipci/npm ]]; then
        export npm_config_registry=http://127.0.0.1:18765/ npm_config_replace_registry_host=always
        export npm_config_audit=false npm_config_fund=false npm_config_update_notifier=false
    fi
    if [[ -d /tmp/vendor ]]; then
        mkdir -p "$HOME/.cargo"
        cp /opt/zipci/cargo.toml "$HOME/.cargo/config.toml"
    fi
    export CARGO_NET_OFFLINE=true GOPROXY=file:///opt/zipci/go GOSUMDB=off GOTOOLCHAIN=local
    export PGUSER=postgres PGHOST=127.0.0.1 PGDATABASE=postgres
fi
exec /bin/dash "$@"
"""

INIT = r"""#!/bin/bash
set -eu
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin:/usr/sbin:/usr/lib/postgresql/16/bin
export HOME=/tmp LANG=C.UTF-8 LC_ALL=C.UTF-8
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mountpoint -q /dev || mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/shm /dev/pts
mount -t tmpfs -o mode=1777 tmpfs /dev/shm
mount -t devpts devpts /dev/pts
mount -t tmpfs tmpfs /run
mount -t tmpfs -o mode=1777,size=1400m tmpfs /tmp
ip link set lo up
cd /tmp
worker() { setpriv --reuid=2000 --regid=2000 --clear-groups "$@"; }
pg() { setpriv --reuid=2001 --regid=2001 --clear-groups "$@"; }
if [[ -d /opt/venv ]]; then
    mount -t tmpfs -o uid=2000,gid=2000 tmpfs /opt/venv
    worker python3 -m venv /opt/venv
    worker /opt/venv/bin/python -m pip --version
fi
if [[ -x /usr/local/bin/node ]]; then worker node --version; worker npm --version; fi
if [[ -x /usr/local/bin/uv ]]; then worker uv --version; fi
if [[ -L /usr/local/bin/go ]]; then worker go version; fi
if [[ -L /usr/local/bin/rustc ]]; then worker rustc --version; worker cargo --version; fi
if [[ -d /usr/lib/postgresql ]]; then
    mkdir /tmp/pg /run/postgresql
    chown 2001:2001 /tmp/pg /run/postgresql
    pg initdb --no-sync -D /tmp/pg -E UTF8 --locale=C -A trust >/dev/null
    pg pg_ctl -D /tmp/pg -o "-F -h 127.0.0.1 -k /run/postgresql" -l /tmp/pg/server.log -w start || {
        tail -n 50 /tmp/pg/server.log
        exit 1
    }
    pg psql -h 127.0.0.1 -U postgres -d postgres -Atc 'SHOW server_version'
fi
if [[ -x /usr/bin/redis-server ]]; then
    worker redis-server --bind 127.0.0.1 --daemonize yes --save "" --dir /tmp --logfile /tmp/redis.log --pidfile /tmp/redis.pid
    for i in {1..100}; do worker redis-cli ping 2>/dev/null | grep -q PONG && break; sleep .05; done
    worker redis-cli ping | grep -q PONG
fi
if [[ -d /opt/zipci/crates ]]; then worker python3 /opt/zipci/vendor.py; fi
if [[ -d /opt/zipci/npm ]]; then
    worker python3 -m http.server 18765 --bind 127.0.0.1 --directory /opt/zipci/npm >/dev/null 2>&1 &
    for i in {1..100}; do (echo > /dev/tcp/127.0.0.1/18765) 2>/dev/null && break; sleep .05; done
    echo > /dev/tcp/127.0.0.1/18765
fi
if [[ "${ZIPCI_SOURCE_DISK:-}" = 1 ]]; then exec </dev/vdb; fi
exec /usr/bin/tini -- /usr/bin/setpriv --reuid=2000 --regid=2000 --clear-groups /usr/local/bin/zipci guest
"""

VENDOR = r"""# Run only inside the new microVM, after dropping privileges.
import hashlib
import json
from pathlib import Path
import tarfile

root = Path("/tmp/vendor")
root.mkdir()
for path in Path("/opt/zipci/crates").iterdir():
    with tarfile.open(path, "r:gz") as archive:
        for member in archive:
            parts = Path(member.name).parts
            if (not (member.isfile() or member.isdir()) or not parts or
                    parts[0] != path.stem or ".." in parts):
                raise ValueError("invalid crate archive")
            archive.extract(member, root, filter="data")
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    (root / path.stem / ".cargo-checksum.json").write_text(json.dumps({"files": {}, "package": digest}))
"""

CARGO = """[source.crates-io]
replace-with = "zipci"

[source.zipci]
directory = "/tmp/vendor"
"""


def text_file(path, body, mode=0o644):
    path.unlink(missing_ok=True)
    path.write_text(body)
    path.chmod(mode)


def assemble(root, debs, extra, tools, guest_sha):
    """Extract distribution files as the worker. No maintainer scripts or chroot."""
    root.mkdir()
    for deb in debs:
        run(["/usr/bin/dpkg-deb", "-x", deb, root])
    for name in ("bin", "sbin", "lib", "lib64"):
        path = root / name
        target = root / "usr" / name
        if path.is_symlink():
            path.unlink()
        elif path.is_dir():
            shutil.copytree(path, target, dirs_exist_ok=True, symlinks=True)
            shutil.rmtree(path)
        path.symlink_to("usr/" + name)
    for name in ("dev", "tmp", "run", "proc", "sys", "etc", "usr/local/bin", "opt/zipci/wheels"):
        (root / name).mkdir(parents=True, exist_ok=True)
    (root / "var").mkdir(exist_ok=True)
    if not os.path.lexists(root / "var/run"):
        (root / "var/run").symlink_to("/run")
    local = root / "usr/local"
    if "python" in tools:
        (root / "opt/venv").mkdir()
    if "node" in tools:
        # Official release archive, verified against the pinned SHA-256 first.
        with tarfile.open(extra["node"], "r:xz") as archive:
            archive.extractall(root / "opt")
        node = root / "opt" / ("node-v" + tools["node"] + "-linux-x64")
        for binary in ("node", "npx", "npm", "corepack"):
            (local / "bin" / binary).symlink_to("/opt/" + node.name + "/bin/" + binary)
    if "uv" in tools:
        with tarfile.open(extra["uv"], "r:gz") as archive:
            with archive.extractfile("uv-x86_64-unknown-linux-gnu/uv") as src:
                with (local / "bin/uv").open("xb") as dest:
                    shutil.copyfileobj(src, dest)
        (local / "bin/uv").chmod(0o755)
    links = {"awk": "/usr/bin/gawk", "cc": "/usr/bin/gcc", "c++": "/usr/bin/g++"}
    if "go" in tools:
        links.update({name: "/usr/lib/go-1.22/bin/" + name for name in ("go", "gofmt")})
    if "rust" in tools:
        links.update({name: "/usr/bin/" + name + "-1.91" for name in ("cargo", "rustc", "rustdoc")})
    if "postgres" in tools:
        for binary in (root / "usr/lib/postgresql/16/bin").iterdir():
            links[binary.name] = "/" + str(binary.relative_to(root))
    for name, target in links.items():
        (local / "bin" / name).symlink_to(target)
    text_file(root / "etc/passwd", "root:x:0:0::/:/bin/sh\nworker:x:2000:2000::/tmp:/bin/sh\n"
              "postgres:x:2001:2001::/tmp:/bin/sh\n")
    text_file(root / "etc/group", "root:x:0:\nworker:x:2000:\npostgres:x:2001:\n")
    text_file(root / "etc/hosts", "127.0.0.1 localhost\n")
    text_file(root / "etc/nsswitch.conf", "passwd: files\ngroup: files\nhosts: files\n")
    guest = local / "bin/zipci"
    require(guest_digest(guest) == guest_sha, "worker executable changed during staging")
    guest.chmod(0o755)
    text_file(root / "init", INIT, 0o755)
    text_file(root / "usr/bin/sh", SHELL, 0o755)
    text_file(root / "opt/zipci/vendor.py", VENDOR)
    text_file(root / "opt/zipci/cargo.toml", CARGO)


def make_disk(root, disk, archives):
    for name, path in archives.items():
        dest = root / "opt/zipci" / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(path, dest)
        if name.startswith("go/"):
            info = {"Version": dest.stem, "Time": "1970-01-01T00:00:00Z"}
            text_file(dest.with_suffix(".info"), json.dumps(info))
    mib = int(run(["/usr/bin/du", "-sm", root]).split()[0])
    size = int(mib * 1.3) + 128
    require(0 < size < 8192, "guest disk exceeds 8 GiB limit")
    with disk.open("xb") as f:
        f.truncate(size << 20)
    run(["/usr/sbin/mkfs.ext4", "-F", "-q", "-d", root, disk])
    commands = disk.with_suffix(".commands")
    commands.write_text("cd /dev\nmknod console c 5 1\nset_inode_field console mode 020600\n")
    run(["/usr/sbin/debugfs", "-w", "-f", commands, disk])
    require(b"character special" in run(["/usr/sbin/debugfs", "-R", "stat /dev/console", disk]),
            "could not create guest console")


def download_tools(user, cache, tools):
    result = {}
    if "node" in tools:
        version = tools["node"]
        url = f"https://nodejs.org/dist/v{version}/node-v{version}-linux-x64.tar.xz"
        result["node"] = cached(user, cache, url, NODE[version])
    if "uv" in tools:
        version = tools["uv"]
        url = f"https://github.com/astral-sh/uv/releases/download/{version}/uv-x86_64-unknown-linux-gnu.tar.gz"
        result["uv"] = cached(user, cache, url, UV[version], redirect=True)
    return result


def publish(path, dest, uid, limit):
    """Copy out a regular file after sealing its parent. Discard writable handles."""
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
    try:
        s = os.fstat(fd)
        require(stat.S_ISREG(s.st_mode) and s.st_uid == uid and s.st_nlink == 1
                and 0 < s.st_size <= limit, "unexpected size or owner of staged file")
        with tempfile.NamedTemporaryFile(dir=dest.parent, delete=False) as copy:
            tmp = Path(copy.name)
            try:
                remaining = s.st_size
                empty = bytes(1 << 20)
                while remaining:
                    data = os.read(fd, min(remaining, 1 << 20))
                    require(data, "truncated staged file")
                    remaining -= len(data)
                    if data == empty:
                        copy.seek(len(data), 1)
                    else:
                        copy.write(data)
                copy.truncate(s.st_size)
                copy.flush()
                os.fchmod(copy.fileno(), 0o444)
                os.replace(tmp, dest)
            finally:
                tmp.unlink(missing_ok=True)
    finally:
        os.close(fd)


def layer_id(tools, helper):
    return identity({"recipe": RECIPE, "packages": packages(tools), "versions": tools,
                     "node": NODE.get(tools.get("node")), "uv": UV.get(tools.get("uv")),
                     "guest": helper.GUEST_SHA, "init": INIT, "shell": SHELL,
                     "vendor": VENDOR, "cargo": CARGO})


def layer(user, cache, tools, helper):
    key = layer_id(tools, helper)
    image = cache / (key + ".tar")
    record = cache / (key + ".json")
    if record.exists():
        info = json.loads(record.read_text())
        require(info["sha256"] == checksum(image), "cached runtime layer checksum mismatch")
        return image, info
    helper.announce("Preparing Ubuntu toolchain layer")
    apt_dir = cache / "apt"
    apt_dir.mkdir(exist_ok=True)
    helper.secure_dir(apt_dir)
    debs = apt(apt_dir, tools)
    extra = download_tools(user, cache, tools)
    with tempfile.TemporaryDirectory(dir=ROOT) as folder:
        stage = Path(folder)
        root = stage / "root"
        os.chown(stage, user.pw_uid, user.pw_gid)

        def create():
            assemble(root, debs, extra, tools, helper.GUEST_SHA)
            run(["/usr/bin/tar", "-cf", stage / "layer.tar", "-C", root, "."])

        as_worker(user, create)
        helper.seal(stage, user.pw_uid, directory=True)
        publish(stage / "layer.tar", image, user.pw_uid, 8 << 30)
    info = {"key": key, "sha256": checksum(image), "guest": helper.GUEST_SHA, "versions": tools,
            "packages": {deb.name: checksum(deb) for deb in debs}}
    with tempfile.NamedTemporaryFile(dir=cache, delete=False, mode="w") as stream:
        json.dump(info, stream, sort_keys=True)
        stream.flush()
        os.fchmod(stream.fileno(), 0o444)
        os.replace(stream.name, record)
    return image, info


def disk_image(user, helper, image, archives, dest):
    with tempfile.TemporaryDirectory(dir=ROOT) as folder:
        stage = Path(folder)
        root = stage / "root"
        os.chown(stage, user.pw_uid, user.pw_gid)

        def build():
            root.mkdir()
            run(["/usr/bin/tar", "--no-same-owner", "-xf", image, "-C", root])
            make_disk(root, stage / "rootfs", archives)

        as_worker(user, build)
        helper.seal(stage, user.pw_uid, directory=True)
        publish(stage / "rootfs", dest, user.pw_uid, 8 << 30)


def snapshot(user, helper, dest, info, archives):
    boot = ROOT / "bundle"
    disk = dest / "rootfs"
    lock = dest / "inputs.json"
    values = {"firecracker_commit": "v1.18.0", "binary": helper.FC_SHA,
              "kernel": helper.KERNEL_SHA, "rootfs": checksum(disk), "layer": info,
              "archives": {name: archive.name for name, archive in archives.items()}}
    text_file(lock, json.dumps(values, sort_keys=True) + "\n", 0o444)
    with tempfile.TemporaryDirectory(dir=ROOT) as folder:
        stage = Path(folder)
        bundle = stage / "bundle"
        os.chown(stage, user.pw_uid, user.pw_gid)
        proc = helper.run_as(user, "/usr/bin/python3", "-I", "-c", sys.argv[2], "--fixed-root",
                             "--cpus", "2", "--memory", "2048", boot / "binary", boot / "kernel",
                             disk, lock, bundle, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=600)
        if proc.returncode:
            # Snapshot diagnostics come only from the fixed guest startup,
            # before any project code runs. Keep them out of protocol stdout.
            print(proc.stdout[-8000:].decode(errors="replace"), file=sys.stderr)
            raise RuntimeError("Firecracker runtime failed its boot or readiness checks")
        for path in (stage, bundle):
            helper.seal(path, user.pw_uid, directory=True)
        require(set(p.name for p in bundle.iterdir()) ==
                {"binary", "kernel", "memory", "state", "profile.toml", "inputs.json", "rootfs"}
                and os.readlink(bundle / "rootfs") == str(disk), "unexpected snapshot layout")
        (bundle / "rootfs").unlink()
        (bundle / "rootfs").symlink_to(disk)
        publish(bundle / "memory", bundle / "memory", user.pw_uid, 2048 << 20)
        for name in ("binary", "kernel", "state", "profile.toml", "inputs.json"):
            helper.seal(bundle / name, user.pw_uid, executable=name == "binary")
        require(checksum(bundle / "binary") == helper.FC_SHA and checksum(bundle / "kernel") == helper.KERNEL_SHA
                and checksum(bundle / "inputs.json") == checksum(lock), "snapshot inputs changed during setup")
        profile_identity(bundle)
        profile_id = helper.verify(user, bundle)
        bundle.rename(dest / "bundle")
    return profile_id


def profile_identity(bundle):
    raw = (bundle / "profile.toml").read_text()
    match = re.fullmatch(r'id = "([0-9a-f]{64})"\nfirecracker = "binary"\nsnapshot = "state"\n'
                         r'memory = "memory"\nrootfs = "rootfs"\nfixed_root = true\n', raw)
    require(match, "unexpected runtime snapshot policy")
    return match[1]


def runtime_key(tools, locks, helper):
    return identity({"tools": layer_id(tools, helper), "locks": locks, "kernel": helper.KERNEL_SHA,
                     "firecracker": helper.FC_SHA, "snapshot": identity(sys.argv[2])})


def sealed_file(path, executable=False):
    s = path.lstat()
    require(stat.S_ISREG(s.st_mode) and s.st_uid == 0 and s.st_nlink == 1 and s.st_size > 0
            and stat.S_IMODE(s.st_mode) == (0o555 if executable else 0o444),
            "expected a sealed runtime file")


def recover_partial(dest, helper):
    # Caller holds the installation lock. Check the entire old layout before
    # removing a single file. Never follow links or remove a published bundle.
    helper.secure_dir(dest)
    paths = list(dest.iterdir())
    require({p.name for p in paths} <= {"rootfs", "inputs.json"},
            "unexpected file in incomplete runtime, inspect it manually")
    for path in paths:
        sealed_file(path)
    for path in paths:
        path.unlink()
    dest.rmdir()


def lookup(tools, key, helper):
    """Read-only discovery. Only absence of a path component is a cache miss."""
    require(os.geteuid() != 0, "runtime lookup requires an unprivileged worker")
    dest = ROOT / "environments" / key
    bundle = dest / "bundle"
    try:
        for path in (*reversed(bundle.parents), bundle):
            helper.secure_dir(path)
    except FileNotFoundError:
        return {"ok": True, "found": False}
    for path in (dest, bundle):
        require(stat.S_IMODE(path.lstat().st_mode) == 0o555, "unsealed runtime directory")
    disk = dest / "rootfs"
    lock = dest / "inputs.json"
    members = {"binary", "kernel", "memory", "state", "profile.toml", "inputs.json"}
    require({p.name for p in bundle.iterdir()} == members | {"rootfs"}, "unexpected runtime layout")
    for name in members:
        sealed_file(bundle / name, executable=name == "binary")
    sealed_file(disk)
    sealed_file(lock)
    link = bundle / "rootfs"
    require(link.lstat().st_uid == 0 and os.readlink(link) == str(disk), "unexpected runtime disk")
    require(checksum(bundle / "binary") == helper.FC_SHA and checksum(bundle / "kernel") == helper.KERNEL_SHA
            and checksum(bundle / "inputs.json") == checksum(lock), "runtime inputs changed")
    require(json.loads(lock.read_bytes())["layer"]["key"] == layer_id(tools, helper),
            "unexpected runtime toolchain")
    expected = profile_identity(bundle)
    profile = bundle / "profile.toml"
    # Run doctor directly under the caller's existing identity and groups.
    # It checks KVM access, the original disk link and a full fingerprint.
    report = json.loads(run([sys.argv[1], "doctor", "--server", "--profile", profile, "--json"]))
    require(report.get("ok") is True and report.get("role") == "server"
            and report.get("profile") == {"id": expected, "fixed_root": True,
                                           "writable_root": False, "https_host": None},
            "runtime profile verification failed")
    return {"ok": True, "found": True, "created": False, "profile": str(profile),
            "profile_id": expected, "tools": sorted(tools), "versions": tools, "key": key}


def prepare(request, helper, read_only=False):
    tools, locks = normalized(request)
    plan = manifest(tools, locks)
    key = runtime_key(tools, locks, helper)
    if read_only:
        return lookup(tools, key, helper)
    require(sys.platform == "linux" and platform.machine() == "x86_64" and os.geteuid() == 0,
            "runtime preparation requires an x86_64 Linux admin worker")
    require(sys.version_info >= (3, 10), "Python 3.10+ is required")
    require(Path("/dev/kvm").is_char_device(), "enable KVM on this worker")
    require(Path("/usr/share/keyrings/ubuntu-archive-keyring.gpg").is_file(), "Ubuntu archive keyring required")
    for path in (ROOT.parent, ROOT, ROOT / "bundle"):
        helper.secure_dir(path)
    uid = int(os.environ.get("SUDO_UID", "0"))
    user = pwd.getpwuid(uid) if uid else pwd.getpwnam("zipci")
    require(user.pw_uid and user.pw_gid, "a non-root worker is required")
    cache, profiles = ROOT / "runtime-cache", ROOT / "environments"
    dest = profiles / key
    bundle = dest / "bundle"
    fd = os.open(ROOT, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        for path in (cache, profiles):
            path.mkdir(exist_ok=True)
            helper.secure_dir(path)
        created = not os.path.lexists(bundle)
        if not created:
            helper.secure_dir(dest)
            profile_id = helper.verify(user, bundle)
        else:
            if os.path.lexists(dest):
                recover_partial(dest, helper)
            for name, digest in (("binary", helper.FC_SHA), ("kernel", helper.KERNEL_SHA)):
                require(checksum(ROOT / "bundle" / name) == digest, "run server setup for the pinned base worker")
            image, info = layer(user, cache, tools, helper)
            archives = locked(cache, user, plan)
            helper.announce("Building isolated guest disk and checking runtime readiness")
            dest.mkdir()
            try:
                disk_image(user, helper, image, archives, dest / "rootfs")
                profile_id = snapshot(user, helper, dest, info, archives)
                dest.chmod(0o555)
                profile_id = helper.verify(user, bundle)
            except BaseException:
                if shutil.rmtree.avoids_symlink_attacks:
                    shutil.rmtree(dest)
                raise
        return {"ok": True, "created": created, "profile": str(bundle / "profile.toml"),
                "profile_id": profile_id, "tools": sorted(tools), "versions": tools, "key": key}
    finally:
        os.close(fd)


def main():
    require(sys.argv[4:] in ([], ["--lookup"]), "unexpected runtime helper mode")
    read_only = sys.argv[4:] == ["--lookup"]
    if not read_only:
        os.umask(0o022)
    helper = types.ModuleType("provision")
    exec(sys.argv[3], helper.__dict__)
    helper.GUEST_SHA = guest_digest()
    raw = sys.stdin.buffer.read(LIMIT + 1)
    require(0 < len(raw) <= LIMIT, "runtime request exceeds 8 MiB")
    return prepare(json.loads(raw), helper, read_only)


if __name__ == "__main__":
    try:
        print(json.dumps(main()))
    except Exception as error:
        # Redact any parser, OS, or subprocess diagnostics that include inputs.
        detail = str(error) if type(error) in (ValueError, RuntimeError) else type(error).__name__
        print(json.dumps({"ok": False, "error": detail}))
        sys.exit(1)
