#!/usr/bin/env python3
"""Stage a pinned offline Ubuntu source tree and optionally build unsigned upload files."""

import argparse
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import tarfile
import tomllib
from email.utils import formatdate
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
TARGETS = ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu")
RELEASES = {"jammy": "22.04", "noble": "24.04", "resolute": "26.04"}
CRATES = "registry+https://github.com/rust-lang/crates.io-index"
SOURCES = ("Cargo.toml", "Cargo.lock", "LICENSE", "zipci.toml", "src", "tests", "scripts",
           "examples/shared-fixtures/zipci.toml", "skills/zipci/SKILL.md")
WEB = ("web/index.html", "web/app.js", "web/app.css", "web/landing.html", "web/landing.js",
       "web/landing.css", "web/stack.svg", "examples/translations/checks.mjs",
       "examples/build-demo/build.mjs", "examples/build-demo/pipeline.mjs")
CONFIG = """[source.crates-io]
replace-with = "vendored"

[source.vendored]
local-registry = "vendor"
"""


def git(*args):
    return subprocess.check_output(["git", "-C", ROOT, *args])


def index_path(name):
    if len(name) < 3:
        return Path(str(len(name)), name)
    if len(name) == 3:
        return Path("3", name[0], name)
    return Path(name[:2], name[2:4], name)


def vendor(tree):
    """Include registry records for resolution and only the archives needed by our targets."""
    lock = tomllib.loads((tree / "Cargo.lock").read_text())
    packages = []
    for target in TARGETS:
        metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--frozen", "--format-version", "1",
             "--filter-platform", target], cwd=tree))
        packages.extend(p for p in metadata["packages"] if p["source"])
    needed = {(p["name"], p["version"]) for p in packages}
    home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")).resolve()
    registry, = {Path(p["manifest_path"]).parents[1].name for p in packages}
    if not re.fullmatch(r"index\.crates\.io-[0-9a-f]+", registry):
        raise ValueError("use the default crates.io sparse registry")
    index = home / "registry/index" / registry / ".cache"
    cache = home / "registry/cache" / registry
    vendor = tree / "vendor"
    notices = [(tree / "LICENSE").read_text()]
    for dep in lock["package"]:
        if dep.get("source") is None and dep["name"] == "zipci":
            continue
        name, version = dep["name"], dep["version"]
        if dep.get("source") != CRATES or not re.fullmatch(r"[a-z0-9_-]+", name):
            raise ValueError(f"unsupported dependency {name}")
        # Cargo's sparse cache uses NUL-delimited entries. Export the single
        # JSON row whose name, version and checksum match the lockfile.
        rel = index_path(name)
        records = (index / rel).read_bytes().split(b"\0")
        row, = [r for r in records if r.startswith(b"{") and
                json.loads(r).get("vers") == version]
        info = json.loads(row)
        if info["name"] != name or info["cksum"] != dep["checksum"]:
            raise ValueError(f"registry mismatch for {name} {version}")
        dest = vendor / "index" / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        with dest.open("ab") as out:
            out.write(row + b"\n")
        if (name, version) not in needed:
            continue
        needed.remove((name, version))
        archive = cache / f"{name}-{version}.crate"
        data = archive.read_bytes()
        if hashlib.sha256(data).hexdigest() != dep["checksum"]:
            raise ValueError(f"archive mismatch for {archive.name}")
        (vendor / archive.name).write_bytes(data)
        licenses = []
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as crate:
            for part in crate:
                path = Path(part.name)
                if (part.isfile() and len(path.parts) == 2 and
                        path.name.upper().startswith(("LICENSE", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE"))):
                    licenses.append(crate.extractfile(part).read().decode())
        if not licenses:
            raise ValueError(f"missing license for {archive.name}")
        notices.extend([f"{name} {version}", *licenses])
    if needed:
        raise ValueError(f"unresolved dependencies: {needed}")
    (tree / ".cargo").mkdir()
    (tree / ".cargo/config.toml").write_text(CONFIG)
    return "\n\n".join(notices)


def build(output, ref, revision, series, stage_only):
    commit = git("rev-parse", "--verify", "--end-of-options", ref + "^{commit}").decode().strip()
    epoch = int(git("show", "-s", "--format=%ct", commit))
    manifest = tomllib.loads(git("show", f"{commit}:Cargo.toml").decode())
    version = manifest["package"]["version"]
    if not re.fullmatch(r"\d+\.\d+\.\d+", version) or revision < 1:
        raise ValueError("use a stable semantic version and a positive PPA revision")
    output.mkdir(parents=True)
    tree = output / f"zipci-{version}"
    tree.mkdir()
    # Include only the assets available at the selected release.
    web = git("ls-tree", "-r", "--name-only", commit, "--", *WEB).decode().splitlines()
    raw = git("archive", "--format=tar", commit, "--", *SOURCES, *web)
    with tarfile.open(fileobj=io.BytesIO(raw)) as archive:
        for member in archive:
            if not (member.isdir() or member.isfile()):
                raise ValueError(f"unsupported source entry {member.name}")
        archive.extractall(tree, filter="data")
    copyright_text = vendor(tree)

    def normalize(entry):
        entry.uid = entry.gid = 0
        entry.uname = entry.gname = "root"
        entry.mtime = epoch
        entry.mode = 0o755 if entry.isdir() or entry.mode & 0o111 else 0o644
        return entry

    orig = output / f"zipci_{version}.orig.tar.xz"
    with tarfile.open(orig, "w:xz") as archive:
        archive.add(tree, arcname=tree.name, filter=normalize)

    debian = tree / "debian"
    (debian / "source").mkdir(parents=True)
    suffix = "" if series == "resolute" else "-1.91"
    for name in ("control", "rules", "clean", "source/format"):
        text = (HERE / "debian" / name).read_text()
        text = text.replace("@CARGO@", "cargo" + suffix).replace("@RUSTC@", "rustc" + suffix)
        (debian / name).write_text(text)
    (debian / "rules").chmod(0o755)
    (debian / "copyright").write_text(copyright_text)
    package = f"{version}-1~ppa{revision}~ubuntu{RELEASES[series]}"
    (debian / "changelog").write_text(
        f"zipci ({package}) {series}; urgency=medium\n\n"
        f"  * Package ZipCI {version} from {commit}.\n"
        "  * Include the client, Firecracker worker and snapshot setup scripts.\n\n"
        f" -- Vlad Temian <vladtemian@gmail.com>  {formatdate(epoch).replace('-0000', '+0000')}\n")
    if not stage_only:
        subprocess.run(["dpkg-buildpackage", "-S", "-sa", "-us", "-uc", "-nc"],
                       cwd=tree, stdout=sys.stderr, check=True)
    print(json.dumps({"commit": commit, "version": package, "source": str(tree),
                      "changes": None if stage_only else str(output / f"zipci_{package}_source.changes")}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new directory outside the package source")
    parser.add_argument("--ref", default="HEAD", help="reviewed release tag or commit")
    parser.add_argument("--revision", type=int, default=1, help="PPA packaging revision")
    parser.add_argument("--series", choices=RELEASES, default="resolute")
    parser.add_argument("--stage-only", action="store_true", help="prepare files without invoking dpkg")
    args = parser.parse_args()
    build(args.output.resolve(), args.ref, args.revision, args.series, args.stage_only)
