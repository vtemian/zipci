"""Offline provisioning guard checks. No sudo, system changes or network."""
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import stat
import tarfile
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

SOURCE = Path(__file__).resolve().parents[1] / "scripts" / "provision.py"
SPEC = importlib.util.spec_from_file_location("provision", SOURCE)
provision = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(provision)


class ProvisionGuards(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for helper in ("admin", "worker", "run_as"):
            guard = patch.object(provision, helper, side_effect=AssertionError(helper))
            guard.start()
            self.addCleanup(guard.stop)

    def test_new_bundle_requests_ubuntu_shell_and_cleans_failed_staging(self):
        user = SimpleNamespace(pw_name="fixture", pw_uid=os.getuid(), pw_gid=os.getgid())
        with (patch.object(provision, "ROOT", self.root),
              patch.object(provision, "inputs"), patch.object(provision, "digest"),
              patch.object(os, "chown"), patch.object(provision, "announce"),
              patch.object(provision, "cli", side_effect=RuntimeError("test stop")) as cli):
            with self.assertRaisesRegex(RuntimeError, "test stop"):
                provision.build(user, self.root / "bundle")
            self.assertIn("--ubuntu-bash", cli.call_args.args)
            self.assertIn("--fixed-root", cli.call_args.args)
            self.assertFalse((self.root / "bundle").exists())

    def test_existing_worker_only_verifies_previous_snapshot(self):
        dest = self.root / "bundle"
        dest.mkdir()
        (dest / "profile.toml").write_text("previous")
        with (patch.object(provision, "ROOT", self.root),
              patch.object(os, "geteuid", return_value=0),
              patch.object(Path, "is_char_device", return_value=True),
              patch.object(provision, "secure_dir"),
              patch.object(provision, "worker", return_value=SimpleNamespace(pw_name="fixture")),
              patch.object(provision, "cli", return_value={"profile": {"id": "pinned"}}),
              patch.object(provision, "build", side_effect=AssertionError("unexpected rebuild")),
              patch.object(provision, "host_tools", side_effect=AssertionError("unexpected install"))):
            report = provision.setup()
        self.assertFalse(report["created"])
        self.assertEqual(report["profile_id"], "pinned")
        self.assertEqual((dest / "profile.toml").read_text(), "previous")

    def test_refuses_untrusted_ancestors(self):
        for uid, mode in [(1001, stat.S_IFDIR | 0o755), (0, stat.S_IFLNK | 0o555),
                          (0, stat.S_IFDIR | 0o775), (0, stat.S_IFDIR | 0o757)]:
            with self.subTest(uid=uid, mode=mode):
                path = Mock()
                path.lstat.return_value = SimpleNamespace(st_uid=uid, st_mode=mode)
                with self.assertRaises(RuntimeError):
                    provision.secure_dir(path)

    def test_refuses_staged_links_before_permission_changes(self):
        original = self.root / "original"
        original.write_bytes(b"untouched")
        (self.root / "symbolic").symlink_to(original)
        (self.root / "hard").hardlink_to(original)
        with patch.object(os, "fchown") as owner, patch.object(os, "fchmod") as mode:
            for name in ("symbolic", "hard"):
                with self.subTest(name=name), self.assertRaises((OSError, RuntimeError)):
                    provision.seal(self.root / name, os.getuid())
            owner.assert_not_called()
            mode.assert_not_called()
        self.assertEqual(original.read_bytes(), b"untouched")

    def test_sealing_revokes_staged_write_handles(self):
        path = self.root / "state"
        path.write_bytes(b"good")
        with path.open("r+b") as previous:
            provision.seal(path, os.getuid())
            previous.write(b"evil")
        self.assertEqual(path.read_bytes(), b"good")
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o444)

    def test_rejects_archive_links(self):
        for kind in (tarfile.SYMTYPE, tarfile.LNKTYPE):
            archive = self.root / "input.tgz"
            with tarfile.open(archive, "w:gz") as tar:
                info = tarfile.TarInfo("binary")
                info.type = kind
                info.linkname = "other"
                tar.addfile(info)
            out = self.root / "worker"
            with self.subTest(kind=kind), self.assertRaises(RuntimeError):
                provision.extract(archive, "binary", out, "0" * 64)
            self.assertFalse(os.path.lexists(out))

    def test_never_marks_a_mismatched_download_executable(self):
        archive = self.root / "input.tgz"
        with tarfile.open(archive, "w:gz") as tar:
            info = tarfile.TarInfo("binary")
            info.size = 3
            info.mode = 0o755
            tar.addfile(info, io.BytesIO(b"bad"))
        out = self.root / "worker"
        with self.assertRaises(RuntimeError):
            provision.extract(archive, "binary", out, hashlib.sha256(b"good").hexdigest())
        self.assertFalse(out.exists() and out.stat().st_mode & 0o111)


if __name__ == "__main__":
    unittest.main()
