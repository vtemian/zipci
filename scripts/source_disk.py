"""Pack reviewed Git files into a read-only second drive for snapshot capture."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


# Reserve the first page for an empty partition table. Keep the index bounded
# independently of the payload and leave room for sector-aligned reads.
PREFIX = 4096
DATA = 8 * 1024 * 1024
LIMIT = 2 * 1024**3


def git(repo, *args):
    return ["git", "--no-replace-objects", "-C", str(repo), *args]


def tracked(repo, rev, files):
    if (not isinstance(files, list) or not 1 <= len(files) <= 100_000
            or not all(isinstance(p, str) and p for p in files)
            or len(files) != len(set(files))):
        raise ValueError("expected a nonempty JSON list of unique file paths")
    commit = subprocess.check_output(git(
        repo, "rev-parse", "--verify", "--end-of-options", rev + "^{commit}"
    )).decode().strip()
    tree = subprocess.check_output(git(repo, "ls-tree", "-r", "-z", "-l", "--full-tree", commit))
    wanted = {p.encode() for p in files}
    records = {}
    total = 0
    for row in tree.split(b"\0"):
        if not row:
            continue
        header, path = row.split(b"\t", 1)
        if path not in wanted:
            continue
        mode, kind, oid, size = header.split()
        name = path.decode()
        if (mode not in (b"100644", b"100755") or kind != b"blob"
                or any(c in ("", ".", "..", ".git") for c in name.lower().split("/"))
                or "\\" in name or not name.isprintable() or len(path) > 4096):
            raise ValueError("unsupported source path or type")
        total += int(size)
        if total > LIMIT:
            raise ValueError("source payload exceeds 2 GiB")
        records[name] = (oid.decode(), int(size), mode == b"100755")
    if len(records) != len(files):
        raise ValueError("source path missing or not an exact tracked file")
    return commit, records


def write_data(repo, records, disk):
    index = {}
    disk.seek(DATA)
    with subprocess.Popen(git(repo, "cat-file", "--batch"), stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE) as proc:
        try:
            for path, (oid, size, executable) in sorted(records.items()):
                proc.stdin.write(oid.encode() + b"\n")
                proc.stdin.flush()
                if proc.stdout.readline(256) != f"{oid} blob {size}\n".encode():
                    raise ValueError("Git blob header mismatch")
                offset = disk.tell()
                digest = hashlib.sha256()
                git_id = hashlib.new("sha1" if len(oid) == 40 else "sha256")
                git_id.update(f"blob {size}\0".encode())
                left = size
                while left:
                    block = proc.stdout.read(min(left, 1024 * 1024))
                    if not block:
                        raise ValueError("truncated Git blob")
                    digest.update(block)
                    git_id.update(block)
                    disk.write(block)
                    left -= len(block)
                if git_id.hexdigest() != oid or proc.stdout.read(1) != b"\n":
                    raise ValueError("invalid Git object")
                index[path] = [oid, size, executable, offset, digest.hexdigest()]
            proc.stdin.close()
            if proc.wait() != 0:
                raise ValueError("cannot extract Git objects")
        finally:
            if proc.poll() is None:
                proc.kill()
    end = (disk.tell() + 511) // 512 * 512
    if end > disk.tell():
        disk.write(bytes(end - disk.tell()))
    if end == DATA:
        disk.write(bytes(512))
    data = json.dumps(index, separators=(",", ":"), sort_keys=True).encode()
    if PREFIX + 4 + len(data) > DATA:
        raise ValueError("source index exceeds reserved space")
    disk.seek(PREFIX)
    disk.write(len(data).to_bytes(4, "big"))
    disk.write(data)
    return hashlib.sha256(data).hexdigest()


def build(repo, rev, files, output):
    commit, records = tracked(repo, rev, files)
    with tempfile.NamedTemporaryFile(dir=output.parent) as disk:
        index_pin = write_data(repo, records, disk)
        disk.flush()
        os.fchmod(disk.fileno(), 0o400)
        disk.seek(0)
        digest = hashlib.sha256()
        while block := disk.read(1024 * 1024):
            digest.update(block)
        os.link(disk.name, output)
    return {"commit": commit, "files": len(records), "sha256": digest.hexdigest(),
            "index_sha256": index_pin}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path("."))
    parser.add_argument("--rev", required=True)
    parser.add_argument("--files", type=Path, required=True, help="JSON array of Git paths")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    paths = json.load(sys.stdin) if str(args.files) == "-" else json.loads(args.files.read_bytes())
    print(json.dumps(build(args.repo, args.rev, paths, args.output)))
