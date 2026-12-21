"""Offline dependency snapshot checks. The ext4 round trip requires e2fsprogs."""
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest

SOURCE = Path(__file__).resolve().parents[1] / "scripts" / "dependency_snapshot.py"
SPEC = importlib.util.spec_from_file_location("dependency_snapshot", SOURCE)
image = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(image)


class DependencySnapshot(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.archive = self.root / "archive.tar"
        self.base = self.root / "original.ext4"
        self.lock = self.root / "inputs.json"
        self.dest = self.root / "image"
        self.base.write_bytes(b"untouched")
        self.lock.write_text(json.dumps({"rootfs": image.digest(self.base)}))
        self.pack((".", tarfile.DIRTYPE), ("bin/tool", tarfile.SYMTYPE, "../lib/tool"),
                  ("lib/tool", tarfile.REGTYPE))

    def pack(self, *entries):
        with tarfile.open(self.archive, "w") as archive:
            for name, kind, *args in entries:
                member = tarfile.TarInfo(name)
                member.type = kind
                member.mode = 0o755
                if kind in (tarfile.SYMTYPE, tarfile.LNKTYPE):
                    member.linkname, = args
                if kind == tarfile.REGTYPE:
                    member.size = 4
                    if args:
                        member.mode, = args
                archive.addfile(member, io.BytesIO(b"data"))

    def test_limit_and_wrapper(self):
        image.validate(self.archive, 4)
        with self.assertRaisesRegex(ValueError, "exceeds limits"):
            image.validate(self.archive, 3)
        wrapper = image.INIT.format(size=128)
        subprocess.run(["sh", "-n"], input=wrapper, text=True, check=True)
        self.assertLess(wrapper.index("remount,ro,nosuid,nodev"), wrapper.index("exec /"))

    def test_unsafe_archives(self):
        link, file = tarfile.SYMTYPE, tarfile.REGTYPE
        for entries in [
            [("/escape", file)], [("a/../escape", file)], [("ok", file)],
            [("alias", tarfile.LNKTYPE, "ok")], [("dev", tarfile.CHRTYPE)],
            [("exec", file, 0o4755)], [("exec", file, 0o2755)],
            [("sym", link, "../ok")], [("sym", link, "/ok")],
            [("sym", link, "missing")], [("sym", link, "ok"), ("sym/child", file)],
            [("a", link, "ok"), ("b", link, "a")], [("a", link, "b"), ("b", link, "a")],
            [("dir/a", link, ".."), ("dir/b", link, "a/../outside")],
            [("foo", file), ("foo/child", file)],
        ]:
            with self.subTest(entries=entries), self.assertRaises(ValueError):
                self.pack(("ok", file), *entries)
                image.validate(self.archive, 1024)
        self.pack()
        with self.assertRaises(ValueError):
            image.validate(self.archive, 1024)

    def test_rejects_bad_pins_and_existing_destination(self):
        def build(pin):
            image.build(self.base, self.lock, self.archive, pin, 1, self.dest)

        with self.assertRaisesRegex(ValueError, "archive digest"):
            build("0" * 64)
        self.lock.write_text(json.dumps({"rootfs": "f" * 64}))
        with self.assertRaisesRegex(ValueError, "base rootfs"):
            build(image.digest(self.archive))
        self.assertFalse(self.dest.exists())
        self.dest.symlink_to("missing")
        with self.assertRaises(FileExistsError):
            build(image.digest(self.archive))
        self.assertEqual(self.base.read_bytes(), b"untouched")

    @unittest.skipUnless(all(shutil.which(x) for x in ("debugfs", "mkfs.ext4", "e2fsck")),
                         "needs e2fsprogs")
    def test_ext4_round_trip(self):
        guest = self.root / "guest"
        (guest / "opt").mkdir(parents=True)
        (guest / "init").write_text("#!/bin/sh\nexit 0\n")
        subprocess.run(["mkfs.ext4", "-Fq", "-d", guest, self.base, "16M"], check=True)
        base_pin = image.digest(self.base)
        pin = image.digest(self.archive)
        self.lock.write_text(json.dumps({"rootfs": base_pin, "kernel": "retained"}))
        args = [self.base, self.lock, self.archive, self.dest, "--sha256", pin, "--size-mib", "1"]
        if os.geteuid() == 0:
            image.build(self.base, self.lock, self.archive, pin, 1, self.dest)
        else:
            subprocess.run([sys.executable, SOURCE, *args], check=True)
        self.addCleanup(self.dest.chmod, 0o700)
        self.assertEqual(image.digest(self.base), base_pin)
        self.assertEqual(stat.S_IMODE(self.dest.stat().st_mode), 0o550)
        self.assertEqual(stat.S_IMODE((self.dest / "rootfs").stat().st_mode), 0o440)
        info = json.loads((self.dest / "inputs.json").read_text())
        self.assertEqual(info, dict(rootfs=image.digest(self.dest / "rootfs"), base_rootfs=base_pin,
                                    dependencies_sha256=pin, dependencies_mib=1, kernel="retained"))
        shutil.copyfile(self.dest / "rootfs", self.root / "rootfs")
        image.debugfs(self.root, "dump /init wrapper\ndump /zipci-original-init saved\n")
        self.assertEqual((self.root / "wrapper").read_text(), image.INIT.format(size=1))
        self.assertEqual((self.root / "saved").read_bytes(), (guest / "init").read_bytes())


class SourceDisk(unittest.TestCase):
    def test_packs_pinned_blobs_and_refuses_untracked_inputs(self):
        tool = SOURCE.with_name("source_disk.py")
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-q", tmp], check=True)
            data = repo / "tool"
            data.write_bytes(b"first")
            data.chmod(0o755)
            (repo / "alias").symlink_to(data)
            subprocess.run(["git", "add", "tool", "alias"], cwd=repo, check=True)
            subprocess.run(["git", "-c", "user.name=Test", "-c", "user.email=t@example.invalid",
                            "commit", "-qm", "base"], cwd=repo, check=True)
            data.write_bytes(b"uncommitted")
            paths = repo / "paths.json"
            dest = repo / "source.img"
            cmd = [sys.executable, tool, "--repo", repo, "--rev", "HEAD",
                   "--files", paths, "--output", dest]
            for bad in ([], ["."], ["alias"], ["tool", "tool"], ["paths.json"]):
                paths.write_text(json.dumps(bad))
                self.assertNotEqual(subprocess.run(cmd, capture_output=True).returncode, 0)
                self.assertFalse(dest.exists())
            paths.write_text('["tool"]')
            receipt = json.loads(subprocess.check_output(cmd))
            self.assertEqual(receipt["sha256"], image.digest(dest))
            snapshot = importlib.util.spec_from_file_location("snapshot", SOURCE.with_name("snapshot.py"))
            capture = importlib.util.module_from_spec(snapshot)
            snapshot.loader.exec_module(capture)
            pin = capture.source_pin(dest, receipt["sha256"])
            self.assertEqual(len(pin), 64)
            with self.assertRaises(ValueError):
                capture.source_pin(dest, "0" * 64)
            self.assertEqual(stat.S_IMODE(dest.stat().st_mode), 0o400)
            self.assertEqual(dest.stat().st_size % 512, 0)
            with dest.open("rb") as f:
                self.assertEqual(f.read(4096), bytes(4096))
                length = int.from_bytes(f.read(4), "big")
                index = json.loads(f.read(length))
                _, size, executable, offset, _ = index["tool"]
                self.assertTrue(executable)
                f.seek(offset)
                self.assertEqual(f.read(size), b"first")
            self.assertNotEqual(subprocess.run(cmd, capture_output=True).returncode, 0)
            self.assertEqual(receipt["sha256"], image.digest(dest))


if __name__ == "__main__":
    unittest.main()
