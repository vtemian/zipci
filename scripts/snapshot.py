"""Create a full snapshot on a compatible x86_64 Linux KVM host."""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import subprocess
import tempfile
import time

PIN = "535f6894c13f93ea2f83e1037a06ffcdefd6c386"


def api(sock, method, path, body):
    with socket.socket(socket.AF_UNIX) as connection:
        connection.connect(str(sock))
        client = http.client.HTTPConnection("localhost", timeout=10)
        connection.settimeout(300 if path == "/snapshot/create" else 60)
        client.sock = connection
        client.request(method, path, json.dumps(body), {"Content-Type": "application/json"})
        response = client.getresponse()
        if response.status != 204:
            raise RuntimeError((path, response.status, response.read(8192)))


def wait(proc, ready):
    for _ in range(600):
        if proc.poll() is not None:
            raise RuntimeError("Firecracker exited before readiness")
        if ready():
            return
        time.sleep(0.1)
    raise TimeoutError("guest or API readiness")


def update_hash(hasher, path):
    with path.open("rb") as source:
        while block := source.read(1024 * 1024):
            hasher.update(block)


def digest(path):
    hasher = hashlib.sha256()
    update_hash(hasher, path)
    return hasher.hexdigest()


def source_pin(path, expected):
    if (path.is_symlink() or not path.is_file() or path.stat().st_mode & 0o6222
            or path.stat().st_size % 512 or not 8 * 2**20 <= path.stat().st_size <= 2056 * 2**20
            or digest(path) != expected):
        raise ValueError("expected a sealed, pinned source image")
    with path.open("rb") as src:
        src.seek(4096)
        n = int.from_bytes(src.read(4), "big")
        if not 0 < n <= 8 * 2**20 - 4100:
            raise ValueError("bad source index size")
        data = src.read(n)
        if not isinstance(json.loads(data), dict):
            raise ValueError("expected a source index")
        return hashlib.sha256(data).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "kernel", "rootfs", "lock", "destination"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--fixed-root", action="store_true", help="use a permanent read-only disk path with Firecracker v1.18.0")
    parser.add_argument("--source-disk", type=Path)
    parser.add_argument("--source-sha256")
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--memory", type=int, default=128)
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error("requires Linux x86_64 KVM")
    os.umask(0o077)
    lock = json.loads(args.lock.read_text())
    if lock["firecracker_commit"] != ("v1.18.0" if args.fixed_root else PIN):
        parser.error("incompatible Firecracker revision")
    if (args.source_disk is None) != (args.source_sha256 is None):
        parser.error("pass --source-disk and --source-sha256 together")
    source = None
    if args.source_disk:
        if not args.fixed_root:
            parser.error("--source-disk requires --fixed-root")
        index_pin = source_pin(args.source_disk, args.source_sha256)
        source = args.source_disk.resolve(strict=True)
        lock["source_sha256"] = args.source_sha256
    dest = args.destination.absolute()
    if dest.exists():
        parser.error("destination must be new")
    with tempfile.TemporaryDirectory(dir=dest.parent) as temp:
        bundle = Path(temp) / "bundle"
        bundle.mkdir()
        for name in ("binary", "kernel", "rootfs"):
            if args.fixed_root and name == "rootfs":
                (bundle / name).symlink_to(args.rootfs.resolve(strict=True))
            else:
                shutil.copyfile(getattr(args, name), bundle / name)
            if digest(bundle / name) != lock[name]:
                raise ValueError("input hash mismatch: " + name)
        (bundle / "binary").chmod(0o500)
        if not args.fixed_root:
            (bundle / "rootfs").chmod(0o400)
        sock = Path(temp) / "api"
        log = Path(temp) / "boot.log"
        with log.open("wb") as output:
            proc = subprocess.Popen([bundle / "binary", "--api-sock", sock],
                                    stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT)
            try:
                wait(proc, sock.exists)
                api(sock, "PUT", "/machine-config", {"vcpu_count": args.cpus, "mem_size_mib": args.memory})
                api(sock, "PUT", "/boot-source", {"kernel_image_path": str(bundle / "kernel"),
                    "boot_args": "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda ro init=/init"
                    + (" ZIPCI_SOURCE_DISK=1" if source else "")})
                api(sock, "PUT", "/drives/rootfs", {"drive_id": "rootfs",
                    "path_on_host": str((bundle / "rootfs").resolve()), "is_root_device": True, "is_read_only": True})
                if source:
                    api(sock, "PUT", "/drives/source", {"drive_id": "source",
                        "path_on_host": str(source), "is_root_device": False, "is_read_only": True})
                api(sock, "PUT", "/vsock", {"guest_cid": 3, "uds_path": str(Path(temp) / "vsock")})
                api(sock, "PUT", "/actions", {"action_type": "InstanceStart"})
                wait(proc, lambda: b"ZIPCI_READY v1" in log.read_bytes())
                if source and f"ZIPCI_SOURCE_READY v1 {index_pin}".encode() not in log.read_bytes():
                    raise RuntimeError("guest did not confirm the pinned source drive")
                api(sock, "PATCH", "/vm", {"state": "Paused"})
                api(sock, "PUT", "/snapshot/create", {"snapshot_type": "Full",
                    "snapshot_path": str(bundle / "state"), "mem_file_path": str(bundle / "memory")})
            except Exception:
                print(log.read_bytes()[-8000:].decode(errors="replace"))
                raise
            finally:
                proc.kill()
                proc.wait()
        fingerprint = hashlib.sha256()
        for name in ("binary", "state", "memory", "rootfs"):
            path = bundle / name
            fingerprint.update(path.stat().st_size.to_bytes(8, "little"))
            update_hash(fingerprint, path)
        if source:
            if source_pin(source, args.source_sha256) != index_pin:
                raise ValueError("source changed during capture")
            fingerprint.update(source.stat().st_size.to_bytes(8, "little"))
            update_hash(fingerprint, source)
        (bundle / "inputs.json").write_text(json.dumps(lock, sort_keys=True) + "\n")
        (bundle / "profile.toml").write_text(
            f'id = "{fingerprint.hexdigest()}"\nfirecracker = "binary"\nsnapshot = "state"\n'
            'memory = "memory"\nrootfs = "rootfs"\n')
        if args.fixed_root:
            with (bundle / "profile.toml").open("a") as profile:
                profile.write("fixed_root = true\n")
                if source:
                    profile.write("source_disk = { path = " + json.dumps(str(source), ensure_ascii=False)
                                  + ', index_sha256 = "' + index_pin + '" }\n')
        for path in bundle.iterdir():
            if path.is_symlink():
                continue
            path.chmod(0o555 if path.name == "binary" else 0o444)
        bundle.rename(dest)
        dest.chmod(0o555)


if __name__ == "__main__":
    main()
