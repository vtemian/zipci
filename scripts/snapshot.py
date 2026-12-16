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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "kernel", "rootfs", "lock", "destination"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--fixed-root", action="store_true", help="use a permanent read-only disk path with Firecracker v1.18.0")
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--memory", type=int, default=128)
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error("requires Linux x86_64 KVM")
    os.umask(0o077)
    lock = json.loads(args.lock.read_text())
    if lock["firecracker_commit"] != ("v1.18.0" if args.fixed_root else PIN):
        parser.error("incompatible Firecracker revision")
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
                    "boot_args": "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda ro init=/init"})
                api(sock, "PUT", "/drives/rootfs", {"drive_id": "rootfs",
                    "path_on_host": str((bundle / "rootfs").resolve()), "is_root_device": True, "is_read_only": True})
                api(sock, "PUT", "/vsock", {"guest_cid": 3, "uds_path": str(Path(temp) / "vsock")})
                api(sock, "PUT", "/actions", {"action_type": "InstanceStart"})
                wait(proc, lambda: b"ZIPCI_READY v1" in log.read_bytes())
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
        (bundle / "inputs.json").write_text(json.dumps(lock, sort_keys=True) + "\n")
        (bundle / "profile.toml").write_text(
            f'id = "{fingerprint.hexdigest()}"\nfirecracker = "binary"\nsnapshot = "state"\n'
            'memory = "memory"\nrootfs = "rootfs"\n')
        if args.fixed_root:
            with (bundle / "profile.toml").open("a") as profile:
                profile.write("fixed_root = true\n")
        for path in bundle.iterdir():
            if path.is_symlink():
                continue
            path.chmod(0o555 if path.name == "binary" else 0o444)
        bundle.rename(dest)
        dest.chmod(0o555)


if __name__ == "__main__":
    main()
