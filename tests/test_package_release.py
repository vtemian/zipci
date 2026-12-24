"""Exercise the release CLI with synthetic 64-bit executable headers."""
import hashlib
import io
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest

TOOL = Path(__file__).resolve().parents[1] / "scripts" / "package-release.py"
MAC = "aarch64-apple-darwin"
LINUX = "x86_64-unknown-linux-musl"
FILES = {
    "LICENSE", "THIRD-PARTY-NOTICES", "README.md", "Cargo.toml", "zipci.toml",
    "docs/benchmarks.md", "docs/caching.md", "docs/client-api.md", "docs/cloudflare.md", "docs/console.md",
    "docs/deployments.md", "docs/first-worker.md", "docs/github.md", "docs/github-checks.md", "docs/github-integration.md",
    "docs/install.md", "docs/pipelines.md", "docs/releases.md", "docs/results.md", "docs/server.md", "docs/snapshots.md", "docs/workers.md",
    "docs/blob-cache.md", "docs/lab.md", "docs/matched.md", "docs/optimization.md", "docs/runtime.md", "docs/shard-capacity.md",
    "skills/zipci/SKILL.md",
    "examples/shared-fixtures/zipci.toml",
    "scripts/init", "scripts/snapshot.py", "scripts/dependency_snapshot.py", "scripts/smoke.sh", "scripts/cache-smoke.sh",
    "scripts/perf-lab.py", "scripts/lab-bundles.sh",
}


def macho(cpu):
    header = struct.pack("<8I", 0xFEEDFACF, cpu, 0, 2, 1, 72, 0, 0)
    segment = struct.pack("<II16sQQQQIIII", 25, 72, b"__TEXT", 0, 104, 0, 104, 7, 5, 0, 0)
    return header + segment


def elf(cpu, interpreter=False):
    ident = b"\x7fELF\x02\x01\x01"
    header = struct.pack("<16sHHIQQQIHHHHHH", ident, 2, cpu, 1, 4096, 64, 0, 0, 64,
                         56, 1 + interpreter, 0, 0, 0)
    segment = struct.pack("<IIQQQQQQ", 1, 5, 0, 4096, 4096, 120, 120, 4096)
    return header + segment + (struct.pack("<I52x", 3) if interpreter else b"")


def unpack(blob):
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as archive:
        files = {}
        for member in archive:
            if (not (member.isfile() or member.isdir()) or member.uid or member.gid
                    or member.mtime or member.name.startswith("/") or ".." in Path(member.name).parts):
                raise ValueError(f"unsafe or non-reproducible member: {member.name}")
            if member.isfile():
                files[member.name] = (archive.extractfile(member).read(), member.mode)
        return files


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for name in FILES | {".env", ".zipci/secrets", "docs/private.md", "scripts/private.py"}:
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(name)
        (self.root / "Cargo.toml").write_text('[package]\nversion = "1.2.3"\n')
        self.tool = shutil.copyfile(TOOL, self.root / "scripts" / TOOL.name)
        self.sources = {MAC: macho(0x0100000C), "x86_64-apple-darwin": macho(0x01000007),
                        LINUX: elf(62), "aarch64-unknown-linux-musl": elf(183)}
        for name, blob in self.sources.items():
            (self.root / name).write_bytes(blob)

    def invoke(self, out, specs, error=None):
        args = [sys.executable, self.tool, "--out", out, "--notices", self.root / "THIRD-PARTY-NOTICES"]
        for spec in specs:
            args.extend(["--binary", spec])
        p = subprocess.run(args, cwd=self.root, capture_output=True, text=True)
        if error:
            self.assertEqual(p.returncode, 2, p.stderr)
            self.assertIn(error, p.stderr)
        else:
            self.assertEqual(p.returncode, 0, p.stderr)
        return p.stdout

    def test_allowlisted_release_inputs_exist(self):
        for name in FILES - {"THIRD-PARTY-NOTICES"}:
            with self.subTest(name=name):
                path = TOOL.parents[1] / name
                self.assertTrue(path.is_file() and not path.is_symlink())

    def test_exact_contents_determinism_and_checksums(self):
        specs = [f"{name}={name}" for name in self.sources]
        first, second = self.root / "first", self.root / "second"
        second.mkdir()
        sums = self.invoke(first, specs)
        self.assertEqual(sums, self.invoke(second, reversed(specs)))
        self.assertEqual(sums, (first / "SHA256SUMS").read_text())
        expected = {f"zipci-1.2.3-{name}.tar.gz" for name in self.sources}
        expected.update({"zipci_1.2.3_amd64.deb", "zipci_1.2.3_arm64.deb"})
        self.assertEqual({p.name for p in first.iterdir()}, expected | {"SHA256SUMS"})
        self.assertEqual(sums, "".join(
            f"{hashlib.sha256((first / name).read_bytes()).hexdigest()}  {name}\n"
            for name in sorted(expected)))
        for target, blob in self.sources.items():
            prefix = f"zipci-1.2.3-{target}"
            files = unpack((first / f"{prefix}.tar.gz").read_bytes())
            self.assertEqual(set(files), {f"{prefix}/{name}" for name in FILES | {"zipci"}})
            self.assertEqual(files[f"{prefix}/zipci"], (blob, 0o755))
            self.assertEqual(files[f"{prefix}/scripts/init"][1], 0o755)
            for name in FILES:
                self.assertEqual(files[f"{prefix}/{name}"][0], (self.root / name).read_bytes())

    def test_debian_packages(self):
        templates = TOOL.parents[1] / "packaging/launchpad/debian/control"
        fields = dict(line.split(": ", 1) for line in templates.read_text().replace("\n ", " ").splitlines()
                      if line.startswith(("Build-Depends:", "Depends:")))
        for tool in ("curl", "openssl"):
            self.assertIn(tool, fields["Build-Depends"].split(", "))
        deps = "ca-certificates, curl, git, openssh-client, python3 (>= 3.10)"
        self.assertTrue(fields["Depends"].endswith(deps))
        for arch, target in [("amd64", LINUX), ("arm64", "aarch64-unknown-linux-musl")]:
            out = self.root / arch
            self.invoke(out, [f"{target}={target}"])
            package = out / f"zipci_1.2.3_{arch}.deb"
            stream = io.BytesIO(package.read_bytes())
            self.assertEqual(stream.read(8), b"!<arch>\n")
            parts = {}
            while header := stream.read(60):
                self.assertEqual(header[58:], b"`\n")
                size = int(header[48:58])
                parts[header[:16].decode().strip()] = stream.read(size)
                if size % 2:
                    self.assertEqual(stream.read(1), b"\n")
            self.assertEqual(list(parts), ["debian-binary", "control.tar.gz", "data.tar.gz"])
            self.assertEqual(parts["debian-binary"], b"2.0\n")
            control = unpack(parts["control.tar.gz"])["control"][0].decode()
            self.assertIn(f"Architecture: {arch}\n", control)
            self.assertIn(f"Depends: {deps}\n", control)
            files = unpack(parts["data.tar.gz"])
            self.assertEqual(set(files), {f"usr/share/zipci/{name}" for name in FILES}
                             | {"usr/bin/zipci", "usr/share/doc/zipci/copyright"})
            self.assertEqual(files["usr/bin/zipci"], (self.sources[target], 0o755))
            self.assertEqual(files["usr/share/doc/zipci/copyright"], (b"THIRD-PARTY-NOTICES", 0o644))
            if shutil.which("dpkg-deb"):
                actual = subprocess.check_output(["dpkg-deb", "-f", package, "Architecture"], text=True)
                self.assertEqual(actual.strip(), arch)
                subprocess.run(["dpkg-deb", "-x", package, out / "unpacked"], check=True)
                self.assertEqual((out / "unpacked/usr/bin/zipci").read_bytes(), self.sources[target])

    def test_reject_invalid_or_wrong_binaries_without_publishing(self):
        for spec in [f"{MAC}={LINUX}", f"{LINUX}={MAC}", f"{MAC}=x86_64-apple-darwin",
                     f"{LINUX}=aarch64-unknown-linux-musl", f"{MAC}=LICENSE"]:
            self.invoke("out", [spec], "expected a matching executable")
        for blob in [elf(62)[:48], elf(62)[:-1], elf(62, interpreter=True)]:
            (self.root / "bad").write_bytes(blob)
            self.invoke("out", [f"{MAC}={MAC}", f"{LINUX}=bad"], "expected a matching executable")
        (self.root / "bad").write_bytes(elf(62) + b"/Users/example/code")
        self.invoke("out", [f"{LINUX}=bad"], "home path")
        self.invoke("out", ["other=LICENSE"], "unique supported")
        self.invoke("out", [f"{MAC}={MAC}"] * 2, "unique supported")
        self.assertFalse((self.root / "out").exists())

    def test_reject_symlinked_skill_ancestor(self):
        (self.root / "skills").rename(self.root / "redirect")
        (self.root / "skills").symlink_to("redirect")
        self.invoke("out", [f"{MAC}={MAC}"], "symlinked directory")
        self.assertFalse((self.root / "out").exists())

    def test_reject_symlinks_and_nonempty_output(self):
        (self.root / "link").symlink_to(MAC)
        self.invoke("out", [f"{MAC}=link"], "regular file")
        self.invoke("docs", [f"{MAC}={MAC}"], "new or empty")
        (self.root / "README.md").unlink()
        (self.root / "README.md").symlink_to(".env")
        self.invoke("out", [f"{MAC}={MAC}"], "regular file")
        self.assertFalse((self.root / "out").exists())


if __name__ == "__main__":
    unittest.main()
