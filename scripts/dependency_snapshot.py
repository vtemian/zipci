"""Add an installed dependency tree to a new, pinned ext4 guest disk.

Run as a non-root user on trusted operator-produced images. The guest unpacks
the archive once, before the VM snapshot. Jobs inherit a read-only mount.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import subprocess
import tarfile
import tempfile

INIT = """#!/bin/sh
set -eu
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin:/usr/sbin
umask 022
mount -n -t proc proc /proc
mount -n -t tmpfs -o mode=0755,nosuid,nodev,size={size}m tmpfs /opt/zipci-deps
tar --no-same-owner --no-same-permissions -xf /zipci-deps.tar -C /opt/zipci-deps
mount -n -o remount,ro,nosuid,nodev /opt/zipci-deps
umount -n /proc
exec /zipci-original-init
"""


def digest(path):
    hasher = hashlib.sha256()
    with path.open("rb") as stream:
        while block := stream.read(1024 * 1024):
            hasher.update(block)
    return hasher.hexdigest()


def link_target(path, name):
    """Allow .bin-style links, never traversal through another link."""
    target = PurePosixPath(name)
    if target.is_absolute() or not target.parts:
        raise ValueError("invalid link target")
    parent = path.parent
    parts = list(target.parts)
    while parts and parts[0] == "..":
        if not parent.parts:
            raise ValueError("link escapes dependency tree")
        parent = parent.parent
        parts.pop(0)
    if ".." in parts:
        raise ValueError("ambiguous link traversal")
    return parent.joinpath(*parts)


def validate(archive, limit):
    """Allow files, directories and direct links to included files, in any order."""
    seen, files, links = set(), set(), {}
    total = 0
    with tarfile.open(archive, "r:") as source:
        for entry in source:
            path = PurePosixPath(entry.name)
            if (not entry.name or len(entry.name) > 4095 or len(entry.linkname) > 4095
                    or (not path.parts and not entry.isdir())
                    or path.is_absolute() or ".." in path.parts or path in seen
                    or entry.mode & 0o6000 or entry.size < 0
                    or (not entry.isfile() and entry.size)):
                raise ValueError(f"unsafe or duplicate entry: {entry.name!r}")
            seen.add(path)
            total += entry.size
            if len(seen) > 200_000 or total > limit:
                raise ValueError("dependency tree exceeds limits")
            if entry.issym():
                links[path] = link_target(path, entry.linkname)
            elif entry.isfile() and not entry.issparse():
                files.add(path)
            elif not entry.isdir():
                raise ValueError("unsupported tar entry")
    if not total or any(parent in links or parent in files for p in seen for parent in p.parents):
        raise ValueError("empty tree or non-directory parent")
    if any(target not in files for target in links.values()):
        raise ValueError("links must point directly to regular files")


def debugfs(work, commands, writable=False):
    # debugfs can return zero even when an individual command failed.
    result = subprocess.run(
        ["debugfs", *(["-w"] if writable else []), "-f", "-", "rootfs"],
        input=commands, cwd=work, text=True, capture_output=True, check=True,
        env={**os.environ, "LC_ALL": "C"},
    )
    errors = [line for line in result.stderr.splitlines() if not line.startswith("debugfs ")]
    if errors:
        raise RuntimeError("\n".join(errors))


def build(base, lock, archive, pin, size, destination):
    if not 1 <= size <= 8192 or not re.fullmatch(r"[a-f0-9]{64}", pin):
        raise ValueError("invalid tmpfs size or SHA-256")
    inputs = json.loads(lock.read_text())
    if destination.exists() or destination.is_symlink():
        raise FileExistsError(destination)
    with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
        work = Path(temp)
        disk = work / "rootfs"
        payload = work / "payload"
        if archive.stat().st_size > (size + 128) * 1024**2:
            raise ValueError("archive too large")
        shutil.copyfile(archive, payload)
        if digest(payload) != pin:
            raise ValueError("archive digest mismatch")
        validate(payload, size * 1024**2)
        shutil.copyfile(base, disk)
        if digest(disk) != inputs["rootfs"]:
            raise ValueError("base rootfs digest mismatch")
        debugfs(work, "dump /init original\n")
        if not (work / "original").read_bytes().startswith(b"#!"):
            raise ValueError("expected an executable guest init script")
        (work / "wrapper").write_text(INIT.format(size=size))
        debugfs(work, """mkdir /opt/zipci-deps
write payload /zipci-deps.tar
write original /zipci-original-init
set_inode_field /zipci-original-init mode 0100755
rm /init
write wrapper /init
set_inode_field /init mode 0100755
""", writable=True)
        debugfs(work, "dump /zipci-deps.tar check\n")
        if digest(work / "check") != pin:
            raise ValueError("guest archive copy incomplete")
        subprocess.run(["e2fsck", "-fn", disk], check=True)
        inputs.update(base_rootfs=inputs["rootfs"], rootfs=digest(disk),
                      dependencies_sha256=pin, dependencies_mib=size)
        result = work / "image"
        result.mkdir()
        disk.rename(result / "rootfs")
        (result / "inputs.json").write_text(json.dumps(inputs, sort_keys=True) + "\n")
        for file in result.iterdir():
            file.chmod(0o440)
        result.rename(destination)
        destination.chmod(0o550)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("base", "lock", "archive", "destination"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--size-mib", type=int, default=1024)
    args = parser.parse_args()
    if os.geteuid() == 0:
        parser.error("build the new disk as an unprivileged user")
    os.umask(0o077)
    build(args.base, args.lock, args.archive, args.sha256, args.size_mib, args.destination)


if __name__ == "__main__":
    main()
