"""One request per Unix socket connection, using an operator-owned recipe."""
import fcntl
import fnmatch
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import shutil
import subprocess
import sys
import tempfile


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def trusted(path):
    info = path.lstat()
    require(info.st_uid == os.geteuid() and not info.st_mode & 0o022 and not path.is_symlink(),
            "unsafe pool or recipe permissions")


def recipe_id(recipe):
    files = {}
    for path in [recipe, *sorted(recipe.rglob("*"))]:
        trusted(path)
        if path.is_file():
            with path.open("rb") as stream:
                files[str(path.relative_to(recipe))] = hashlib.file_digest(stream, "sha256").hexdigest()
    return digest(files)


def git_reader(config):
    repo = config["repo"]
    options = {}
    if os.geteuid() == 0:
        user = pwd.getpwnam(config["reader"])
        require(user.pw_uid != 0, "root cannot be the repository reader")
        options.update(user=user.pw_uid, group=user.pw_gid, extra_groups=[])

    def read(*args):
        return subprocess.run(
            ["/usr/bin/git", "--no-replace-objects", "-c", f"safe.directory={repo}",
             "-C", repo, *args], check=True, capture_output=True, timeout=60, cwd="/",
            env={"PATH": "/usr/bin:/bin", "GIT_CONFIG_NOSYSTEM": "1"}, **options,
        ).stdout

    return read


def manifests(read, commit, patterns):
    require(read("rev-parse", "--verify", "HEAD^{commit}").decode().strip() == commit,
            "requested revision is not the tracked tip")
    files = {}
    total = 0
    for entry in read("ls-tree", "-rlz", commit).split(b"\0"):
        if not entry:
            continue
        meta, raw = entry.split(b"\t", 1)
        name = os.fsdecode(raw)
        if not any(fnmatch.fnmatchcase(name, pattern) for pattern in patterns):
            continue
        mode, kind, oid, size = meta.split()
        require(mode == b"100644" and kind == b"blob" and len(name) <= 512
                and re.fullmatch(r"[a-zA-Z0-9_@.+/-]+", name)
                and not set(name.split("/")) & {"", ".", "..", ".git"}, "unsafe input")
        total += int(size)
        require(total <= 32 << 20 and len(files) < 256, "manifest limit exceeded")
        files[name] = (oid.decode(), int(size))
    return files


def profiles(directory, names):
    trusted(directory)
    trusted(directory / "guest")
    hashes = {}
    for name in names:
        path = directory / "guest" / name / "profile.toml"
        trusted(path.parent)
        trusted(path)
        hashes[name] = hashlib.sha256(path.read_bytes()).hexdigest()
    return hashes


def resolve(config, request):
    commit, environment = request["commit"], request["environment"]
    require(request["schema"] == 1 and re.fullmatch(r"[0-9a-f]{40}(?:[0-9a-f]{24})?", commit),
            "invalid request")
    require(isinstance(environment, dict) and all(
        tool in config["versions"] and version in config["versions"][tool]
        for tool, version in environment.items()), "unsupported environment")
    pool, recipe = Path(config["pool"]), Path(config["recipe"])
    trusted(pool)
    read = git_reader(config)
    names = config["profiles"]
    with (pool / ".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        files = manifests(read, commit, config["inputs"])
        inputs = {"schema": 1, "environment": environment, "files": files,
                  "profiles": names, "recipe": recipe_id(recipe)}
        key = digest(inputs)
        marker = pool / (key + ".json")
        if marker.exists():
            trusted(marker)
            ready = json.loads(marker.read_text())
            output = pool / ready["directory"]
            require(profiles(output, names) == ready["hashes"], "profile has changed")
            action = "reused"
        else:
            # Snapshot drives can embed absolute filenames. Move only the marker.
            output = Path(tempfile.mkdtemp(dir=pool, prefix=key[:16] + "-"))
            try:
                for name, (oid, size) in files.items():
                    data = read("cat-file", "blob", oid)
                    require(len(data) == size, "wrong blob length")
                    path = output / "source" / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes(data)
                (output / "request.json").write_text(json.dumps(inputs, sort_keys=True))
                subprocess.run([recipe / "build", output], check=True, cwd=recipe,
                               stdin=subprocess.DEVNULL, stdout=sys.stderr, timeout=3300)
                ready = {"directory": output.name, "hashes": profiles(output, names)}
                require(recipe_id(recipe) == inputs["recipe"], "recipe changed during build")
                pending = output / ".ready"
                pending.write_text(json.dumps(ready))
                pending.replace(marker)
            except Exception:
                shutil.rmtree(output)
                raise
            action = "created"
        print(f"{action} environment {key} for {commit}", file=sys.stderr, flush=True)
        return {"schema": 1, "commit": commit, "profiles": str(output / "guest"),
                "profile": str(output / "guest" / names[0] / "profile.toml")}


if __name__ == "__main__":
    os.umask(0o077)
    config_path = Path(sys.argv[1])
    trusted(config_path)
    raw = sys.stdin.buffer.read(8193)
    require(len(raw) <= 8192, "oversized request")
    print(json.dumps(resolve(json.loads(config_path.read_bytes()), json.loads(raw))))
