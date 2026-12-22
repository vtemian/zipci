"""Offline provisioning guard checks. No sudo, system changes or network."""
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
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
              patch.object(sys, "argv", ["-c", str(self.root / "zipci")]),
              patch.object(os, "chown"), patch.object(provision, "announce"),
              patch.object(provision, "cli", side_effect=RuntimeError("test stop")) as cli):
            with self.assertRaisesRegex(RuntimeError, "test stop"):
                provision.build(user, self.root / "bundle")
            self.assertIn("--ubuntu-bash", cli.call_args.args)
            self.assertIn("--fixed-root", cli.call_args.args)
            self.assertNotIn("--guest", cli.call_args.args)
            self.assertNotIn("--guest-sha256", cli.call_args.args)
            self.assertFalse((self.root / "bundle").exists())

    def test_fresh_worker_downloads_only_boot_inputs(self):
        with (patch.object(provision, "download") as fetch, patch.object(provision, "extract") as extract,
              patch.object(provision, "announce")):
            provision.inputs(None, self.root)
        self.assertEqual([call.args[1] for call in fetch.call_args_list], [provision.FC, provision.KERNEL])
        extract.assert_called_once()
        self.assertEqual(extract.call_args.args[2], self.root / "fc")

    def test_sealed_input_record_must_identify_the_running_guest(self):
        binary = self.root / "binary"
        kernel = self.root / "kernel"
        binary.write_bytes(b"synthetic firecracker")
        kernel.write_bytes(b"synthetic linux")
        record = self.root / "inputs.json"
        with (patch.object(provision, "FC_SHA", provision.digest(binary)),
              patch.object(provision, "KERNEL_SHA", provision.digest(kernel))):
            record.write_text(json.dumps({"guest": "current"}))
            provision.verify_inputs(self.root, "current")
            for value in ({"guest": "obsolete"}, {}):
                record.write_text(json.dumps(value))
                with self.assertRaisesRegex(RuntimeError, "guest does not match"):
                    provision.verify_inputs(self.root, "current")

    def test_fresh_worker_installs_missing_git(self):
        with (patch.object(Path, "is_file", lambda path: path != Path("/usr/bin/git")),
              patch.object(subprocess, "run", return_value=SimpleNamespace(stdout="install ok installed")),
              patch.object(provision, "announce"),
              patch.object(provision, "admin") as admin):
            provision.host_tools()
        admin.assert_called_with("/usr/bin/apt-get", "install", "-y", "--no-remove",
                                 "--no-install-recommends", "git")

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
              patch.object(provision, "dashboard", return_value={"dashboard_config": "fixture-path"}) as init,
              patch.object(provision, "build", side_effect=AssertionError("unexpected rebuild")),
              patch.object(provision, "host_tools", side_effect=AssertionError("unexpected install"))):
            report = provision.setup()
        init.assert_called_once()
        self.assertEqual(report["dashboard_config"], "fixture-path")
        self.assertFalse(report["created"])
        self.assertEqual(report["profile_id"], "pinned")
        self.assertEqual((dest / "profile.toml").read_text(), "previous")

    def dashboard(self):
        user = SimpleNamespace(pw_name="fixture", pw_uid=os.getuid(), pw_gid=os.getgid())

        def local(worker, python, *args, **kwargs):
            self.assertIs(worker, user)
            self.assertEqual(python, "/usr/bin/python3")
            self.assertEqual(args[:2], ("-I", "-c"))
            self.assertEqual(args[-1], self.root / "dashboard")
            self.assertEqual(kwargs["stdout"], subprocess.PIPE)
            return subprocess.run([sys.executable, *args], stdin=subprocess.DEVNULL,
                                  stderr=subprocess.PIPE, **kwargs)

        with (patch.object(provision, "ROOT", self.root),
              patch.object(os, "chown"),
              patch.object(provision, "run_as", side_effect=local)):
            return provision.dashboard(user)

    def test_dashboard_creates_private_files_and_preserves_operator_changes(self):
        report = self.dashboard()
        folder = self.root / "dashboard"
        config = folder / "server.toml"
        token = folder / "owner.token"
        client = folder / "client.toml"
        self.assertEqual(report, {"dashboard_config": str(config), "owner_token_file": str(token),
                                  "client_config": str(client)})
        self.assertEqual(client.read_text().splitlines(), [
            'server = "http://127.0.0.1:8080"', 'token_file = "owner.token"'])
        self.assertEqual(stat.S_IMODE(folder.stat().st_mode), 0o700)
        for file in (config, token, client):
            self.assertEqual(stat.S_IMODE(file.stat().st_mode), 0o600)
            self.assertEqual(file.stat().st_nlink, 1)
        contents = token.read_text().strip()
        self.assertTrue(len(contents) == 64 and all(c in "0123456789abcdef" for c in contents))
        self.assertTrue(contents not in json.dumps(report) + config.read_text())
        self.assertEqual(config.read_text().splitlines(), [
            'listen = "127.0.0.1:8080"', f'onboarding = "{folder}"', '', '[repos]', '',
            '[[tokens]]', f'file = "{token}"', 'admin = true'])
        generated = config.read_text()
        config.write_text("custom")
        self.assertIsNone(self.dashboard()["client_config"])
        config.write_text(generated)
        self.assertEqual(self.dashboard(), report)
        with client.open("r+b") as stream:
            stream.truncate(16 * 1024 * 1024)
        self.assertIsNone(self.dashboard()["client_config"])
        client.write_text("custom client")
        self.assertIsNone(self.dashboard()["client_config"])
        config.write_text("custom")
        token.chmod(0o400)
        self.assertIsNone(self.dashboard()["client_config"])
        self.assertEqual(config.read_text(), "custom")
        self.assertEqual(client.read_text(), "custom client")
        client.unlink()
        self.assertIsNone(self.dashboard()["client_config"])
        self.assertFalse(client.exists())
        self.assertTrue(contents == token.read_text().strip())
        self.assertEqual(stat.S_IMODE(token.stat().st_mode), 0o400)
        config.unlink()
        self.dashboard()
        self.assertTrue(config.exists() and contents == token.read_text().strip())

    def test_dashboard_rejects_links_and_insecure_files_without_writing(self):
        folder = self.root / "dashboard"
        folder.symlink_to(self.root)
        with self.assertRaises(RuntimeError):
            self.dashboard()
        folder.unlink()
        folder.mkdir(mode=0o700)
        original = self.root / "original"
        original.write_text("sentinel")
        original.chmod(0o600)
        for name in ("server.toml", "owner.token", "client.toml"):
            path = folder / name
            for kind in ("symlink", "hardlink", "readable"):
                with self.subTest(name=name, kind=kind):
                    if kind == "symlink":
                        path.symlink_to(original)
                    elif kind == "hardlink":
                        path.hardlink_to(original)
                    else:
                        path.write_text("open")
                        path.chmod(0o644)
                    with self.assertRaises(RuntimeError):
                        self.dashboard()
                    self.assertEqual(original.read_text(), "sentinel")
                    self.assertEqual(list(folder.iterdir()), [path])
                    path.unlink()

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
