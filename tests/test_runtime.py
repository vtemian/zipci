"""Offline runtime guard and cache tests. No host changes, network or KVM."""
import base64
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch
import zipfile

SOURCE = Path(__file__).resolve().parents[1] / "scripts" / "runtime.py"
SPEC = importlib.util.spec_from_file_location("runtime", SOURCE)
runtime = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(runtime)


def npm_document(url, digest="sha512-" + base64.b64encode(b"a" * 64).decode()):
    package = {"resolved": url, "integrity": digest}
    return json.dumps({"lockfileVersion": 3, "packages": {"": {}, "node_modules/example": package}})


class RuntimeTests(unittest.TestCase):
    def test_preview_catalog_agrees_with_worker_versions(self):
        catalog = json.loads(SOURCE.with_name("runtimes.json").read_text())
        self.assertEqual({name: pins[0] for name, pins in catalog.items()}, runtime.TOOLS)
        for name, pins in catalog.items():
            supported = {"node": runtime.NODE, "uv": runtime.UV}.get(name, [runtime.TOOLS[name]])
            self.assertCountEqual(pins, supported)

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)
        for command in ("run", "fetch", "as_worker"):
            guard = patch.object(runtime, command, side_effect=AssertionError(command))
            guard.start()
            self.addCleanup(guard.stop)

    def test_exact_or_unambiguous_versions_and_stable_layer(self):
        first, _ = runtime.normalized({"tools": ["uv", "node"], "versions": {"node": "22"}})
        second, _ = runtime.normalized({"tools": ["python", "node", "uv"], "versions": {"node": "22.23.4"}})
        self.assertEqual(first, second)
        self.assertEqual(first["python"], "3.12")
        helper = SimpleNamespace(GUEST_SHA="test")
        key = runtime.layer_id(first, helper)
        self.assertEqual(key, runtime.layer_id(second, helper))
        self.assertNotEqual(key, runtime.layer_id({**first, "node": "20.19.5"}, helper))
        self.assertNotEqual(key, runtime.layer_id(first, SimpleNamespace(GUEST_SHA="another")))
        with patch.object(runtime, "INIT", "changed"):
            self.assertNotEqual(key, runtime.layer_id(first, helper))

    def test_no_shell_registry_or_traversal_in_requests(self):
        for req in ({"tools": []}, {"tools": ["shell"]}, {"tools": ["bash; echo bad"]},
                    {"tools": ["node"], "versions": {"node": "22.0"}},
                    {"tools": ["node"], "versions": {"node": "../../bin"}},
                    {"tools": ["node"], "registry": "test"},
                    {"tools": ["node"], "locks": {"../package-lock.json": "bad"}},
                    {"tools": ["node"], "locks": {"/abs": "bad"}},
                    {"tools": ["node"], "locks": {"a//b": "bad"}},
                    {"tools": ["node"], "locks": {str(n): "" for n in range(65)}}):
            with self.subTest(req=req), self.assertRaises(ValueError):
                runtime.normalized(req)

    def test_npm_public_hash_only(self):
        url = runtime.NPM + "@scope/lib/-/lib-1.0.tgz"
        doc = npm_document(url)
        entries, _ = runtime.manifest(["node"], {"a/package-lock.json": doc, "b/package-lock.json": doc})
        self.assertEqual(entries, {"npm/@scope/lib/-/lib-1.0.tgz": (url, (b"a" * 64).hex(), "sha512")})
        for blocked in ("http://registry.npmjs.org/a/-/a.tgz", "https://local/a/-/a.tgz", url + "?auth=token",
                        runtime.NPM + "../-/a.tgz", runtime.NPM + "%2e%2e/-/a.tgz", "git+ssh://example/repo"):
            with self.subTest(uri=blocked), self.assertRaises(ValueError):
                list(runtime.npm(npm_document(blocked)))
        with self.assertRaises(ValueError):
            list(runtime.npm(npm_document(url, "sha1-xyz")))
        other = npm_document(url, "sha512-" + base64.b64encode(b"b" * 64).decode())
        with self.assertRaisesRegex(ValueError, "conflicting"):
            runtime.manifest(["node"], {"a/package-lock.json": doc, "b/package-lock.json": other})

    def test_hashed_python_wheel_selection_and_rejections(self):
        h = "a" * 64
        body = "Demo_Pkg==1.0 \\\n  --hash=sha256:" + h + " # hash pin"
        _, wheels = runtime.manifest(["python"], {"nested/requirements-dev.txt": body})
        self.assertEqual(wheels, {("demo-pkg", "1.0"): {h}})
        url = "https://files.pythonhosted.org/packages/aa/bb/cc/demo_pkg-1.0-py3-none-any.whl"
        item = {"digests": {"sha256": h}, "filename": url.split("/")[-1], "url": url}
        matched = runtime.wheel("demo-pkg", "1.0", {h}, {"urls": [item]})
        self.assertEqual(matched[0], "wheels/demo_pkg-1.0-py3-none-any.whl")
        for bad in ({"url": "https://elsewhere.test/other.whl"}, {"yanked": True}, {"digests": {"sha256": "b" * 64}}):
            with self.assertRaises(ValueError):
                runtime.wheel("demo-pkg", "1.0", {h}, {"urls": [{**item, **bad}]})
        for bad in ("a==1", "a>=1", "a @ https://test", "--index-url https://local", "-e .", "-r other.txt"):
            with self.assertRaises(ValueError):
                list(runtime.requirements(bad))

    @unittest.skipIf(sys.version_info < (3, 11), "tomllib requires Python 3.11")
    def test_only_checksum_pinned_crates_io(self):
        lock = ('[[package]]\nname="local"\nversion="1.0.0"\n'
                '[[package]]\nname="demo"\nversion="1.2.0"\n'
                'source="registry+https://github.com/rust-lang/crates.io-index"\n'
                'checksum="' + "a" * 64 + '"')
        entries, _ = runtime.manifest(["rust"], {"Cargo.lock": lock})
        self.assertEqual(entries["crates/demo-1.2.0.crate"][0],
                         "https://static.crates.io/crates/demo/demo-1.2.0.crate")
        for bad in (lock.replace("registry+", "git+"), lock.replace("demo", "../demo"), lock.split("checksum")[0]):
            with self.assertRaises(ValueError):
                list(runtime.crates(bad))

    def test_go_h1_and_case_escaping(self):
        path = self.directory / "module.zip"
        raw = b"module example.test/X"
        name = "example.test/X@v1.0.0/go.mod"
        with zipfile.ZipFile(path, "w") as archive:
            archive.writestr(name, raw)
        digest = hashlib.sha256((hashlib.sha256(raw).hexdigest() + "  " + name + "\n").encode()).digest()
        self.assertEqual(runtime.go_h1(path, False), digest.hex())
        line = "example.test/X v1.0.0 h1:" + base64.b64encode(digest).decode()
        entries, _ = runtime.manifest(["go"], {"go.sum": line})
        self.assertEqual(entries["go/example.test/!x/@v/v1.0.0.zip"][1], digest.hex())
        with self.assertRaises(ValueError):
            list(runtime.modules(line.replace("test/X", "test/../X")))
        with zipfile.ZipFile(path, "w") as archive:
            archive.writestr("../bad", raw)
        with self.assertRaises(ValueError):
            runtime.go_h1(path, False)

    def test_changed_lock_reuses_previously_verified_archives_and_wheel_metadata(self):
        payload = b"wheel bytes"
        digest = hashlib.sha256(payload).hexdigest()
        filename = "sample-1.2-py3-none-any.whl"
        url = "https://files.pythonhosted.org/packages/aa/bb/cc/" + filename
        record = {"filename": filename, "url": url, "digests": {"sha256": digest}}
        lock = "sample==1.2 --hash=sha256:" + digest
        plan = runtime.manifest(["python"], {"requirements.txt": lock})
        metadata = "https://pypi.org/pypi/sample/1.2/json"

        def fake_fetch(user, source, target, expected, *args, **kwargs):
            if source == metadata:
                target.write_text(json.dumps({"urls": [record]}))
            elif source == url and expected == digest:
                target.write_bytes(payload)
            else:
                raise AssertionError("unexpected download")

        with patch.object(runtime, "fetch", side_effect=fake_fetch) as fetch:
            first = runtime.locked(self.directory, None, plan)
            self.assertEqual(fetch.call_count, 2)
        changed = runtime.manifest(["python"], {"sub/requirements.txt": lock + " # comment"})
        self.assertEqual(runtime.locked(self.directory, None, changed), first)
        (self.directory / digest).write_bytes(b"corrupt")
        with self.assertRaisesRegex(ValueError, "checksum"):
            runtime.locked(self.directory, None, changed)

    def test_layer_pins_installed_guest_and_rechecks_after_copy(self):
        agent = self.directory / "zipci"
        agent.write_bytes(b"synthetic executable")

        def extract(args):
            self.assertEqual(args[:-1], ["/usr/bin/dpkg-deb", "-x", "dummy"])
            (args[-1] / "usr/bin").mkdir(parents=True)

        with (patch.object(sys, "argv", ["-c", str(agent), "snapshot"]),
              patch.object(runtime, "run", side_effect=extract),
              patch.object(runtime, "cached", side_effect=AssertionError("unexpected download"))):
            extra = runtime.download_tools(None, self.directory, {})
            self.assertEqual(extra, {})
            helper = SimpleNamespace(GUEST_SHA=runtime.guest_digest(), FC_SHA="f", KERNEL_SHA="k")
            first = runtime.runtime_key({}, {}, helper)
            root = self.directory / "image"
            runtime.assemble(root, ["dummy"], extra, {}, helper.GUEST_SHA)
            staged = root / "usr/local/bin/zipci"
            self.assertEqual(staged.read_bytes(), agent.read_bytes())
            self.assertEqual(stat.S_IMODE(staged.stat().st_mode), 0o755)
            agent.write_bytes(b"updated executable")
            with self.assertRaisesRegex(ValueError, "executable changed"):
                runtime.assemble(self.directory / "next", ["dummy"], extra, {}, helper.GUEST_SHA)
            helper.GUEST_SHA = runtime.guest_digest()
            self.assertNotEqual(first, runtime.runtime_key({}, {}, helper))
            agent.unlink()
            agent.symlink_to(staged)
            with self.assertRaises(OSError):
                runtime.guest_digest()

    def test_reuse_verified_layer_without_network_or_worker(self):
        tools = {"python": "3.12"}
        helper = SimpleNamespace(GUEST_SHA="fixture")
        key = runtime.layer_id(tools, helper)
        image = self.directory / (key + ".tar")
        image.write_bytes(b"fixture")
        info = {"sha256": runtime.checksum(image)}
        (self.directory / (key + ".json")).write_text(json.dumps(info))
        self.assertEqual(runtime.layer(None, self.directory, tools, helper), (image, info))
        image.write_bytes(b"tampered")
        with self.assertRaisesRegex(ValueError, "checksum"):
            runtime.layer(None, self.directory, tools, helper)

    def test_reuse_existing_profile_without_package_resolution(self):
        state = self.directory / "environments"
        state.mkdir()
        (self.directory / "runtime-cache").mkdir()
        helper = Mock(GUEST_SHA="g", FC_SHA="f", KERNEL_SHA="k")
        helper.verify.return_value = "profile-id"
        user = SimpleNamespace(pw_uid=42, pw_gid=42)
        with (patch.object(runtime, "ROOT", self.directory),
              patch.object(sys, "platform", "linux"), patch.object(sys, "argv", ["", "", "snapshot"]),
              patch.object(runtime.platform, "machine", return_value="x86_64"),
              patch.object(os, "geteuid", return_value=0), patch.dict(os.environ, {"SUDO_UID": "42"}),
              patch.object(runtime.pwd, "getpwuid", return_value=user),
              patch.object(Path, "is_char_device", return_value=True),
              patch.object(Path, "is_file", return_value=True),
              patch.object(runtime, "layer", side_effect=AssertionError("layer on cache hit")),
              patch.object(runtime, "locked", side_effect=AssertionError("lock on cache hit")),
              patch.object(runtime, "snapshot", side_effect=AssertionError("snapshot on cache hit")),
              patch.object(runtime, "identity", return_value="known")):
            (state / "known/bundle").mkdir(parents=True)
            result = runtime.prepare({"tools": ["python"]}, helper)
            self.assertFalse(result["created"])
            self.assertEqual(result["profile_id"], "profile-id")
            helper.verify.assert_called_once_with(user, state / "known/bundle")

    def test_publication_never_follows_unsafe_links_or_retains_open_handles(self):
        src, dest = self.directory / "stage", self.directory / "sealed"
        src.write_bytes(b"safe")
        with src.open("r+b") as mutable:
            runtime.publish(src, dest, os.getuid(), 16)
            mutable.write(b"bad!")
        self.assertEqual(dest.read_bytes(), b"safe")
        self.assertEqual(stat.S_IMODE(dest.stat().st_mode), 0o444)
        link = self.directory / "link"
        link.symlink_to(src)
        with self.assertRaises(OSError):
            runtime.publish(link, dest, os.getuid(), 16)
        with self.assertRaises(ValueError):
            runtime.publish(src, dest, os.getuid(), 3)
        os.link(src, self.directory / "hardlink")
        with self.assertRaises(ValueError):
            runtime.publish(src, dest, os.getuid(), 16)

    def lookup_fixture(self):
        helper = Mock(GUEST_SHA="test-guest", FC_SHA=hashlib.sha256(b"binary").hexdigest(),
                      KERNEL_SHA=hashlib.sha256(b"kernel").hexdigest())
        req = {"tools": ["python"]}
        tools, locks = runtime.normalized(req)
        argv = ["-c", "/usr/bin/zipci", "snapshot", "provision", "--lookup"]
        with patch.object(sys, "argv", argv):
            key = runtime.runtime_key(tools, locks, helper)
        dest = self.directory / "environments" / key
        bundle = dest / "bundle"
        bundle.mkdir(parents=True)
        lock = json.dumps({"layer": {"key": runtime.layer_id(tools, helper)}})
        profile = ('id = "' + "a" * 64 + '"\nfirecracker = "binary"\nsnapshot = "state"\n'
                   'memory = "memory"\nrootfs = "rootfs"\nfixed_root = true\n')
        for path, content in ((dest / "rootfs", "disk"), (dest / "inputs.json", lock),
                              (bundle / "inputs.json", lock), (bundle / "profile.toml", profile),
                              *((bundle / name, name) for name in ("kernel", "binary", "memory", "state"))):
            runtime.text_file(path, content, 0o555 if path.name == "binary" else 0o444)
        (bundle / "rootfs").symlink_to(dest / "rootfs")
        # Simulate root ownership only inside this fixture. Do not chmod test
        # directories read-only, so the test process can remove the fixture.
        original = Path.lstat

        def metadata(path):
            entry = original(path)
            mode = (stat.S_IFDIR | 0o555) if path in (dest, bundle) else entry.st_mode
            return SimpleNamespace(st_uid=0, st_mode=mode, st_size=entry.st_size, st_nlink=entry.st_nlink)

        for guard in (patch.object(runtime, "ROOT", self.directory),
                      patch.object(Path, "lstat", metadata), patch.object(sys, "argv", argv),
                      patch.object(os, "geteuid", return_value=123),
                      patch.object(runtime.fcntl, "flock", side_effect=AssertionError("lookup took a lock")),
                      patch.object(runtime, "layer", side_effect=AssertionError("lookup built a layer"))):
            guard.start()
            self.addCleanup(guard.stop)
        return helper, req, bundle

    def test_read_only_lookup_runs_full_doctor_under_existing_identity(self):
        helper, req, bundle = self.lookup_fixture()
        report = {"ok": True, "role": "server", "profile": {"id": "a" * 64, "fixed_root": True,
                  "writable_root": False, "https_host": None}}
        with patch.object(runtime, "run", return_value=json.dumps(report)) as doctor:
            result = runtime.prepare(req, helper, read_only=True)
            self.assertTrue(result["found"])
            self.assertFalse(result["created"])
            self.assertEqual(result["profile_id"], "a" * 64)
            self.assertEqual(result["key"], bundle.parent.name)
            doctor.assert_called_once_with(["/usr/bin/zipci", "doctor", "--server", "--profile",
                                             bundle / "profile.toml", "--json"])
            self.assertEqual([call.args[0] for call in helper.secure_dir.call_args_list],
                             [*reversed(bundle.parents), bundle])
        for bad in ({"ok": False}, {"profile": {**report["profile"], "id": "b" * 64}},
                    {"profile": {**report["profile"], "https_host": "example.invalid"}}):
            with patch.object(runtime, "run", return_value=json.dumps({**report, **bad})), \
                    self.assertRaisesRegex(ValueError, "verification failed"):
                runtime.prepare(req, helper, read_only=True)

    def test_lookup_miss_does_not_create_files_and_bad_parent_is_fatal(self):
        helper = Mock(GUEST_SHA="g", FC_SHA="f", KERNEL_SHA="k")
        helper.secure_dir.side_effect = lambda path: path.lstat()
        req = {"tools": ["python"]}
        with (patch.object(runtime, "ROOT", self.directory),
              patch.object(sys, "argv", ["-c", "/usr/bin/zipci", "snapshot", "provision", "--lookup"]),
              patch.object(os, "geteuid", return_value=123)):
            self.assertEqual(runtime.prepare(req, helper, read_only=True), {"ok": True, "found": False})
            self.assertEqual(list(self.directory.iterdir()), [])
            helper.secure_dir.side_effect = PermissionError("unsafe parent")
            with self.assertRaises(PermissionError):
                runtime.prepare(req, helper, read_only=True)
            with self.assertRaisesRegex(ValueError, "unsupported runtime"):
                runtime.prepare({"tools": ["shell"]}, helper, read_only=True)

    def test_lookup_rejects_bad_file_and_unexpected_fixed_disk(self):
        helper, req, bundle = self.lookup_fixture()
        (bundle / "memory").chmod(0o644)
        with self.assertRaisesRegex(ValueError, "sealed runtime file"):
            runtime.prepare(req, helper, read_only=True)
        (bundle / "memory").chmod(0o444)
        (bundle / "rootfs").unlink()
        (bundle / "rootfs").symlink_to(bundle / "state")
        with self.assertRaisesRegex(ValueError, "unexpected runtime disk"):
            runtime.prepare(req, helper, read_only=True)

    def test_recover_only_recognized_admin_owned_incomplete_files(self):
        helper = Mock()
        dest = self.directory / "partial"
        dest.mkdir()
        disk, lock = dest / "rootfs", dest / "inputs.json"
        runtime.text_file(disk, "disk", 0o444)
        runtime.text_file(lock, "lock", 0o444)
        unknown = dest / "bundle"
        unknown.mkdir()
        with self.assertRaisesRegex(ValueError, "unexpected file"):
            runtime.recover_partial(dest, helper)
        unknown.rmdir()
        original = Path.lstat

        def metadata(path):
            entry = original(path)
            return SimpleNamespace(st_uid=0, st_mode=entry.st_mode,
                                   st_size=entry.st_size, st_nlink=entry.st_nlink)

        with patch.object(Path, "lstat", metadata):
            lock.chmod(0o644)
            with self.assertRaisesRegex(ValueError, "sealed runtime file"):
                runtime.recover_partial(dest, helper)
            self.assertEqual(disk.read_text(), "disk")
            lock.unlink()
            lock.symlink_to(disk)
            with self.assertRaisesRegex(ValueError, "sealed runtime file"):
                runtime.recover_partial(dest, helper)
            self.assertEqual(disk.read_text(), "disk")
            lock.unlink()
            runtime.text_file(lock, "lock", 0o444)
            runtime.recover_partial(dest, helper)
        self.assertFalse(dest.exists())
        helper.secure_dir.assert_called_with(dest)

    def test_python_only_guest_has_c_utf8(self):
        self.assertIn("libc-bin", runtime.packages(["python"]))

    def test_guest_script_syntax(self):
        for script in (runtime.INIT, runtime.SHELL):
            subprocess.run(["bash", "-n"], input=script, text=True, check=True)
        compile(runtime.VENDOR, "vendor.py", "exec")


if __name__ == "__main__":
    unittest.main()
