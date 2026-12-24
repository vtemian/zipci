#!/usr/bin/env python3
"""Package reviewed ZipCI binaries without executing them. Requires Python 3.11+."""
import argparse
import gzip
import hashlib
import io
import os
from pathlib import Path
import re
import struct
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
# Each supported target maps to its Mach-O CPU type or ELF machine and Debian arch.
TARGETS = {
    "aarch64-apple-darwin": (0x0100000C, None),
    "x86_64-apple-darwin": (0x01000007, None),
    "x86_64-unknown-linux-musl": (62, "amd64"),
    "aarch64-unknown-linux-musl": (183, "arm64"),
}
# Never recursively package a checkout, a target directory or unreviewed local docs.
FILES = (
    "LICENSE", "README.md", "Cargo.toml", "zipci.toml",
    "docs/benchmarks.md", "docs/caching.md", "docs/client-api.md", "docs/cloudflare.md", "docs/console.md",
    "docs/deployments.md", "docs/first-worker.md", "docs/github.md", "docs/github-checks.md", "docs/github-integration.md",
    "docs/install.md", "docs/pipelines.md", "docs/releases.md", "docs/results.md", "docs/server.md", "docs/snapshots.md", "docs/workers.md",
    "docs/blob-cache.md", "docs/lab.md", "docs/matched.md", "docs/optimization.md", "docs/runtime.md", "docs/shard-capacity.md",
    "skills/zipci/SKILL.md",
    "examples/shared-fixtures/zipci.toml",
    "scripts/init", "scripts/snapshot.py", "scripts/dependency_snapshot.py", "scripts/smoke.sh", "scripts/cache-smoke.sh",
    "scripts/perf-lab.py", "scripts/lab-bundles.sh",
)


def regular(path):
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"expected a regular file: {path}")
    return path.read_bytes()


def macho(blob, cpu):
    if len(blob) < 32 or struct.unpack_from("<II", blob) != (0xFEEDFACF, cpu):
        return False
    kind, count, size = struct.unpack_from("<III", blob, 12)
    end = 32 + size
    if kind != 2 or end > len(blob) or count > size // 8:
        return False
    offset, executable = 32, False
    for _ in range(count):
        if offset + 8 > end:
            return False
        command, length = struct.unpack_from("<II", blob, offset)
        if length < 8 or offset + length > end:
            return False
        if command == 0x19 and length >= 72:  # LC_SEGMENT_64
            start, filesz, _, prot = struct.unpack_from("<QQII", blob, offset + 40)
            if start + filesz > len(blob):
                return False
            executable |= bool(filesz and prot & 4)
        offset += length
    return executable and offset == end


def elf(blob, cpu):
    if len(blob) < 64 or not blob.startswith(b"\x7fELF\x02\x01\x01"):
        return False
    kind, machine, version, entry, offset = struct.unpack_from("<HHIQQ", blob, 16)
    header, stride, count = struct.unpack_from("<HHH", blob, 52)
    if (kind not in (2, 3) or machine != cpu or version != 1 or header != 64
            or stride != 56 or offset < header or offset + stride * count > len(blob)):
        return False
    executable = False
    for i in range(count):
        segment, flags, start, address, _, filesz = struct.unpack_from(
            "<IIQQQQ", blob, offset + i * stride)
        if segment == 3 or start + filesz > len(blob):  # PT_INTERP needs a dynamic loader.
            return False
        if segment == 1 and flags & 1 and address <= entry < address + filesz:
            executable = True
    return executable


def binary(target, path):
    cpu, arch = TARGETS[target]
    blob = regular(path)
    if not (elf if arch else macho)(blob, cpu):
        raise ValueError(f"expected a matching executable for {target} (static on Linux)")
    home = Path.home()
    if b"/Users/" in blob or (home != Path("/") and os.fsencode(home) + b"/" in blob):
        raise ValueError(f"{target} contains a home path; rebuild with --remap-path-prefix")
    return blob


def tar(files):
    """Write deterministic archives from filename -> (bytes, permissions)."""
    entries = dict(files)
    for name in files:
        for directory in Path(name).parents:
            if directory != Path("."):
                entries[str(directory)] = (None, 0o755)
    output = io.BytesIO()
    with gzip.GzipFile(fileobj=output, mode="wb", mtime=0, compresslevel=9) as stream:
        with tarfile.open(fileobj=stream, mode="w|", format=tarfile.USTAR_FORMAT) as archive:
            for name, (data, mode) in sorted(entries.items()):
                info = tarfile.TarInfo(name)
                info.mode = mode
                if data is None:
                    info.type = tarfile.DIRTYPE
                    archive.addfile(info)
                else:
                    info.size = len(data)
                    archive.addfile(info, io.BytesIO(data))
    return output.getvalue()


def deb(version, arch, exe, shared):
    payload = {f"usr/share/zipci/{name}": item for name, item in shared.items()}
    payload["usr/bin/zipci"] = (exe, 0o755)
    payload["usr/share/doc/zipci/copyright"] = shared["THIRD-PARTY-NOTICES"]
    size = sum((len(data) + 1023) // 1024 for data, _ in payload.values())
    control = f"""Package: zipci
Version: {version}
Architecture: {arch}
Section: devel
Priority: optional
Maintainer: Vlad Temian <vladtemian@gmail.com>
Installed-Size: {size}
Depends: ca-certificates, curl, git, openssh-client, python3 (>= 3.10)
Suggests: openssl, e2fsprogs, busybox-static, strace, sudo
Homepage: https://github.com/vtemian/zipci
Description: Self-hosted CI runner for Firecracker snapshots
 Plan and submit reviewed Git jobs over SSH. Workers need Linux KVM
 and a compatible sealed snapshot. Server preparation tools are optional
 on clients. See /usr/share/zipci/docs/install.md for setup instructions.
"""
    # dpkg uses md5sums to check installed files. Release checksums use SHA-256.
    sums = "".join(f"{hashlib.md5(data, usedforsecurity=False).hexdigest()}  {name}\n"
                   for name, (data, _) in sorted(payload.items()))
    parts = [
        ("debian-binary", b"2.0\n"),
        ("control.tar.gz", tar({"control": (control.encode(), 0o644),
                                "md5sums": (sums.encode(), 0o644)})),
        ("data.tar.gz", tar(payload)),
    ]
    # The Debian ar container uses 60-byte, space-padded headers and even offsets.
    result = bytearray(b"!<arch>\n")
    for name, data in parts:
        result.extend(f"{name:<16}{0:<12}{0:<6}{0:<6}{'100644':<8}{len(data):<10}`\n".encode())
        result.extend(data)
        if len(data) % 2:
            result.extend(b"\n")
    return result


def build(out, binaries, notices):
    if out.is_symlink() or (out.exists() and (not out.is_dir() or any(out.iterdir()))):
        raise ValueError("--out must be a new or empty directory")
    shared = {"THIRD-PARTY-NOTICES": (regular(notices), 0o644)}
    if not shared["THIRD-PARTY-NOTICES"][0].strip():
        raise ValueError("empty notices file")
    for name in FILES:
        path = ROOT / name
        for parent in path.relative_to(ROOT).parents:
            if (ROOT / parent).is_symlink():
                raise ValueError(f"refusing symlinked directory: {parent}")
        mode = 0o755 if name.endswith(".sh") or name == "scripts/init" else 0o644
        shared[name] = (regular(path), mode)
    version = tomllib.loads(shared["Cargo.toml"][0].decode())["package"]["version"]
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("expected a stable X.Y.Z Cargo version")
    out.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=out.parent) as temp:
        stage = Path(temp) / "dist"
        stage.mkdir()
        for target, path in sorted(binaries.items()):
            exe = binary(target, path)
            root = f"zipci-{version}-{target}"
            files = {f"{root}/{name}": item for name, item in shared.items()}
            files[f"{root}/zipci"] = (exe, 0o755)
            (stage / f"{root}.tar.gz").write_bytes(tar(files))
            arch = TARGETS[target][1]
            if arch:
                (stage / f"zipci_{version}_{arch}.deb").write_bytes(deb(version, arch, exe, shared))
        checksums = "".join(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n"
                            for path in sorted(stage.iterdir()))
        (stage / "SHA256SUMS").write_text(checksums, encoding="ascii")
        stage.rename(out)
    print(checksums, end="")


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--out", type=Path, required=True, help="new or empty output directory")
    parser.add_argument("--binary", action="append", required=True, metavar="TARGET=FILE",
                        help="repeat for any of " + ", ".join(TARGETS))
    parser.add_argument("--notices", type=Path, required=True, help="reviewed project and dependency licenses")
    args = parser.parse_args()
    binaries = {}
    for spec in args.binary:
        target, _, name = spec.partition("=")
        if target not in TARGETS or not name or target in binaries:
            parser.error("expected a unique supported TARGET=FILE")
        binaries[target] = Path(name)
    try:
        build(args.out, binaries, args.notices)
    except (ValueError, KeyError, OSError, tarfile.TarError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
