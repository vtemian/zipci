"""Embedded, noninteractive installation for a dedicated Ubuntu worker."""
import fcntl
import grp
import hashlib
import json
import os
from pathlib import Path
import pwd
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile

ROOT = Path("/srv/zipci")
FC = "https://github.com/firecracker-microvm/firecracker/releases/download/v1.18.0/firecracker-v1.18.0-x86_64.tgz"
KERNEL = "https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.14/x86_64/vmlinux-6.1.155"
FC_SHA = "b33f46cd6d88834cf6a4f8d184f08f219809c636236bffd286d233a60602a2ba"
KERNEL_SHA = "e41c7048bd2475e7e788153823fcb9166a7e0b78c4c443bd6446d015fa735f53"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def announce(s):
    print(s, file=sys.stderr, flush=True)


def admin(*args):
    subprocess.run(args, stdin=subprocess.DEVNULL, stdout=sys.stderr, check=True, timeout=600)


def host_tools():
    tools = {"git": "/usr/bin/git", "curl": "/usr/bin/curl", "ca-certificates": "/etc/ssl/certs/ca-certificates.crt",
             "busybox-static": "/usr/bin/busybox", "e2fsprogs": "/usr/sbin/debugfs",
             "passwd": "/usr/sbin/usermod", "bash": "/bin/bash",
             "libtinfo6": "/lib/x86_64-linux-gnu/libtinfo.so.6",
             "libgcc-s1": "/lib/x86_64-linux-gnu/libgcc_s.so.1"}
    missing = {pkg for pkg, path in tools.items() if not Path(path).is_file()}
    if not Path("/usr/sbin/mkfs.ext4").is_file():
        missing.add("e2fsprogs")
    static = subprocess.run(["/usr/bin/dpkg-query", "-W", "-f=${Status}", "busybox-static"],
                            capture_output=True, text=True)
    if static.stdout != "install ok installed":
        missing.add("busybox-static")
    if missing:
        announce("Installing " + ", ".join(sorted(missing)))
        admin("/usr/bin/apt-get", "update")
        admin("/usr/bin/apt-get", "install", "-y", "--no-remove", "--no-install-recommends", *sorted(missing))


def worker():
    device = Path("/dev/kvm")
    uid = int(os.environ.get("SUDO_UID", "0"))
    if uid:
        user = pwd.getpwuid(uid)
    else:
        try:
            user = pwd.getpwnam("zipci")
        except KeyError:
            admin("/usr/sbin/useradd", "--create-home", "--shell", "/bin/bash", "zipci")
            user = pwd.getpwnam("zipci")
    require(user.pw_uid != 0 and not user.pw_name.startswith("-"), "a non-root worker is required")
    if device.stat().st_gid not in os.getgrouplist(user.pw_name, user.pw_gid):
        kvm = grp.getgrnam("kvm")
        require(kvm.gr_gid == device.stat().st_gid and kvm.gr_gid != 0, "configure the kvm group for /dev/kvm")
        admin("/usr/sbin/usermod", "-aG", "kvm", user.pw_name)
    return user


def run_as(user, *args, timeout=240, **kwargs):
    env = {"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "LANG": "C.UTF-8", "HOME": "/"}
    return subprocess.run(args, stdin=subprocess.DEVNULL, user=user.pw_uid, group=user.pw_gid,
                          extra_groups=os.getgrouplist(user.pw_name, user.pw_gid),
                          env=env, timeout=timeout, **kwargs)


def cli(user, *args):
    proc = run_as(user, sys.argv[1], *args, "--json", stdout=subprocess.PIPE)
    result = json.loads(proc.stdout)
    if proc.returncode or not result.get("ok"):
        raise RuntimeError(result.get("error") or " ".join(result.get("fixes", [])) or "worker verification failed")
    return result


def download(user, url, dest, sha):
    # Never hand a worker a writable handle to a file the installer will parse.
    with dest.open("xb") as target:
        transfer = run_as(user, "/usr/bin/curl", "-qfsSL", "--proto", "=https", "--proto-redir", "=https",
               "--retry", "2", "--max-time", "120", "--max-filesize", "67108864", url,
               check=True, timeout=380, stdout=subprocess.PIPE)
        target.write(transfer.stdout)
    require(digest(dest) == sha, f"SHA-256 mismatch for {dest.name}")
    dest.chmod(0o444)


def extract(archive, member, output, sha):
    # Select one exact regular member from a hash-verified archive.
    with tarfile.open(archive, "r:gz") as source:
        entry = source.getmember(member)
        require(entry.isfile() and entry.size < 16 * 1024 * 1024, "unexpected archive member")
        with source.extractfile(entry) as inp, output.open("xb") as out:
            shutil.copyfileobj(inp, out)
    require(digest(output) == sha, f"SHA-256 mismatch for {output.name}")
    output.chmod(0o555)


def inputs(user, path):
    announce("Verifying Firecracker and Linux")
    download(user, FC, path / "fc.tgz", "1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd")
    download(user, KERNEL, path / "kernel", KERNEL_SHA)
    extract(path / "fc.tgz", "release-v1.18.0-x86_64/firecracker-v1.18.0-x86_64", path / "fc", FC_SHA)


def secure_dir(path):
    s = path.lstat()
    require(stat.S_ISDIR(s.st_mode) and s.st_uid == 0 and not s.st_mode & 0o022,
            f"expected a protected root-owned directory at {path}")


def seal(path, uid, directory=False, executable=False):
    # Parents are sealed first. Never follow a staged link or change an
    # unrelated inode via a hard link, even when setup is interrupted.
    flags = os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW
    if directory:
        flags |= os.O_DIRECTORY
    fd = os.open(path, flags)
    try:
        s = os.fstat(fd)
        require(s.st_uid == uid and (directory or (stat.S_ISREG(s.st_mode) and s.st_nlink == 1)),
                f"unexpected staged file at {path}")
        if directory:
            os.fchown(fd, 0, 0)
            os.fchmod(fd, 0o555)
        else:
            # chown/chmod alone cannot revoke existing writable handles.
            # Replace every file with a fresh inode in its protected parent.
            limit = {"memory": 128 << 20, "rootfs": 64 << 20, "kernel": 64 << 20,
                     "binary": 16 << 20, "state": 8 << 20}.get(path.name, 1 << 20)
            require(0 < s.st_size <= limit, "unexpected size for " + path.name)
            with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as copy:
                remaining = s.st_size
                while remaining:
                    data = os.read(fd, min(remaining, 1024 * 1024))
                    require(data, "truncated staged file")
                    remaining -= len(data)
                    copy.write(data)
                copy.flush()
                os.fchmod(copy.fileno(), 0o555 if executable else 0o444)
            os.replace(copy.name, path)
    finally:
        os.close(fd)


def verify_inputs(bundle, guest_sha):
    require(digest(bundle / "binary") == FC_SHA and digest(bundle / "kernel") == KERNEL_SHA,
            "snapshot inputs changed during setup")
    recorded = json.loads((bundle / "inputs.json").read_bytes())
    require(recorded.get("guest") == guest_sha, "snapshot guest does not match the setup executable")


def build(user, dest):
    # A v1.18 snapshot refers to its permanent, absolute read-only disk.
    # Only the small bundle directory is renamed during publication.
    stage = Path(tempfile.mkdtemp(prefix="disk-", dir=ROOT))
    base = stage / "base"
    bundle = base / "bundle"
    try:
        with tempfile.TemporaryDirectory(prefix="inputs-", dir=ROOT) as folder:
            files = Path(folder)
            inputs(user, files)
            files.chmod(0o711)
            busybox = Path("/usr/bin/busybox")
            # setup-server defaults to its own executable. Pin its bytes before
            # launching the worker and check the sealed input record afterwards.
            guest_sha = digest(Path(sys.argv[1]))
            announce("Creating the snapshot as " + user.pw_name)
            os.chown(stage, user.pw_uid, user.pw_gid)
            report = cli(user, "setup-server", "--output", base, "--fixed-root", "--ubuntu-bash",
                         "--firecracker", files / "fc", "--firecracker-sha256", FC_SHA,
                         "--kernel", files / "kernel", "--kernel-sha256", KERNEL_SHA,
                         "--busybox", busybox, "--busybox-sha256", digest(busybox))
        for path in (stage, base, bundle):
            seal(path, user.pw_uid, directory=True)
        require(set(p.name for p in stage.iterdir()) == {"base"} and
                set(p.name for p in base.iterdir()) == {"bundle", "rootfs"}, "unexpected disk layout")
        members = {"binary", "kernel", "memory", "state", "profile.toml", "inputs.json"}
        require(set(p.name for p in bundle.iterdir()) == members | {"rootfs"} and
                os.readlink(bundle / "rootfs") == str(base / "rootfs"), "unexpected bundle layout")
        (bundle / "rootfs").unlink()
        (bundle / "rootfs").symlink_to(base / "rootfs")
        seal(base / "rootfs", user.pw_uid)
        for name in members:
            seal(bundle / name, user.pw_uid, executable=name == "binary")
        verify_inputs(bundle, guest_sha)
        identity = report["id"]
        require(len(identity) == 64 and all(c in "0123456789abcdef" for c in identity), "invalid snapshot ID")
        expected = (f'id = "{identity}"\nfirecracker = "binary"\nsnapshot = "state"\n'
                    'memory = "memory"\nrootfs = "rootfs"\nfixed_root = true\n')
        require((bundle / "profile.toml").read_text() == expected, "unexpected snapshot policy")
        identity = verify(user, bundle)
        require(identity == report["id"], "snapshot identity changed during setup")
        require(not os.path.lexists(dest), "a bundle already exists")
        bundle.rename(dest)
        return identity
    except BaseException:
        # Never recurse into an existing installation or remove its disk.
        if not os.path.lexists(dest) and shutil.rmtree.avoids_symlink_attacks:
            shutil.rmtree(stage, ignore_errors=True)
        raise


def verify(user, bundle):
    secure_dir(bundle)
    return cli(user, "doctor", "--server", "--profile", bundle / "profile.toml")["profile"]["id"]


# This helper runs with the worker's credentials. The installer neither opens
# worker-controlled files as root nor handles the token in output or arguments.
DASHBOARD = r"""
import json
import os
from pathlib import Path
import secrets
import stat
import sys
import tempfile

def exists(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return False
    if not (stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_size > 0 and
            info.st_uid == os.geteuid() and stat.S_IMODE(info.st_mode) in (0o400, 0o600)):
        sys.exit(f"expected a private, worker-owned regular file at {path}")
    return True

def matches(path, text):
    expected = text.encode()
    with path.open("rb") as stream:
        return stream.read(len(expected) + 1) == expected

def publish(path, text):
    # Publish a complete file exclusively. A concurrent creator wins.
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", encoding="utf-8") as temp:
        temp.write(text)
        temp.flush()
        os.fsync(temp.fileno())
        os.link(temp.name, path, follow_symlinks=False)

os.umask(0o077)
folder = Path(sys.argv[1])
settings = folder / "server.toml"
owner = folder / "owner.token"
client = folder / "client.toml"
have_settings, have_owner, have_client = exists(settings), exists(owner), exists(client)
if not have_owner:
    publish(owner, secrets.token_hex(32) + "\n")
default = ('listen = "127.0.0.1:8080"\n'
           f'onboarding = {json.dumps(str(folder))}\n\n[repos]\n\n'
           f'[[tokens]]\nfile = {json.dumps(str(owner))}\nadmin = true\n')
if not have_settings:
    publish(settings, default)
# Never guess where to send owner credentials for a customized listener.
expected = 'server = "http://127.0.0.1:8080"\ntoken_file = "owner.token"\n'
if matches(settings, default):
    if not have_client:
        publish(client, expected)
    if matches(client, expected):
        print("default")
"""


def dashboard(user):
    # ROOT is protected against replacement and locked by setup.
    folder = ROOT / "dashboard"
    if not os.path.lexists(folder):
        folder.mkdir(mode=0o700)
        os.chown(folder, user.pw_uid, user.pw_gid, follow_symlinks=False)
    info = folder.lstat()
    require(stat.S_ISDIR(info.st_mode) and info.st_uid == user.pw_uid and
            stat.S_IMODE(info.st_mode) == 0o700, f"expected a private worker directory at {folder}")
    result = run_as(user, "/usr/bin/python3", "-I", "-c", DASHBOARD, folder,
                    timeout=30, stdout=subprocess.PIPE)
    require(result.returncode == 0, f"could not initialize dashboard files in {folder}")
    client = folder / "client.toml"
    return {"dashboard_config": str(folder / "server.toml"), "owner_token_file": str(folder / "owner.token"),
            "client_config": str(client) if result.stdout == b"default\n" else None}


def setup():
    require(os.geteuid() == 0, "server setup requires administrator privileges")
    require(sys.version_info >= (3, 10), "Python 3.10+ is required")
    require(Path("/dev/kvm").is_char_device(), "enable KVM on this host first, /dev/kvm is unavailable")
    secure_dir(ROOT.parent)
    if not os.path.lexists(ROOT):
        ROOT.mkdir(mode=0o755)
        ROOT.chmod(0o755)
    secure_dir(ROOT)
    dest = ROOT / "bundle"
    lock = os.open(ROOT, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        created = not os.path.lexists(dest)
        if created:
            host_tools()
        else:
            secure_dir(dest)
        user = worker()
        cli(user, "doctor", "--server")
        expected = build(user, dest) if created else None
        identity = verify(user, dest)
        require(not created or identity == expected, "installed snapshot does not match the verified bundle")
        return {"ok": True, "role": "server", "created": created, "user": user.pw_name,
                "profile_id": identity, "profile": str(dest / "profile.toml"), **dashboard(user),
                "next": "zipci client onboard --host ALIAS --verify"}
    finally:
        os.close(lock)


if __name__ == "__main__":
    os.umask(0o077)
    try:
        print(json.dumps(setup()))
    except Exception as error:
        print(json.dumps({"ok": False, "error": str(error)}))
        sys.exit(1)
