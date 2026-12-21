"""Run a disposable shared-drive smoke test on an x86-64 Linux KVM worker.

Run as a non-root user from a trusted checkout. All jobs use synthetic data.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

import provision


def call(*args, **kwargs):
    return subprocess.run(args, check=True, timeout=180, **kwargs)


def download(url, path, pin):
    call("curl", "-qfsSL", "--proto", "=https", "--proto-redir", "=https",
         "--retry", "2", "--max-time", "90", "--max-filesize", "67108864", "-o", path, url)
    if provision.digest(path) != pin:
        raise ValueError(f"{path.name} hash mismatch")


def fixture(root):
    repo = root / "repo"
    repo.mkdir()
    call("git", "init", "-q", repo)
    (repo / "src").mkdir()
    (repo / "src/common").write_bytes(b"shared\n" * 32768)
    jobs = []
    for name, other in [("alpha", "beta"), ("beta", "alpha")]:
        (repo / "src" / name).write_text(name)
        jobs.append(f"""[jobs.{name}]
inputs = ["src"]
exclude_inputs = ["src/{other}"]
cache = true
command = '''
test ! -e src/{other}
cat src/common src/{name} > "$ZIPCI_OUT/value"
echo dirty > src/common
'''
""")
    (repo / "zipci.toml").write_text("\n".join(jobs))
    return repo


def commit(repo, label):
    call("git", "add", "src", "zipci.toml", cwd=repo)
    call("git", "-c", "user.name=ZipCI", "-c", "user.email=smoke@example.invalid",
         "-c", "commit.gpgSign=false", "commit", "-qm", label, cwd=repo)


def check_phase(cli, root, repo, profile, label, launches, disk_bytes):
    report = root / f"{label}.json"
    out = root / label
    call(cli, "client", "run", "--repo", repo, "--jobs", "2", "--profile", profile,
         "--state", root / "cache", "--report", report, "--artifacts", out,
         env={**os.environ, "ZIPCI_BENCHMARK_METRICS": "1"})
    result = json.loads(report.read_bytes())
    metrics = result["benchmark"]
    print(label, metrics, flush=True)
    if (not result["passed"] or result["executed"] != launches or result["hits"] != 2 - launches
            or metrics["vm_launches"] != launches or metrics["source_disk_bytes"] != disk_bytes):
        raise ValueError(f"unexpected {label} execution or source transfer")
    for name in ("alpha", "beta"):
        expected = (repo / "src/common").read_bytes() + (repo / "src" / name).read_bytes()
        if (out / name / "value").read_bytes() != expected:
            raise ValueError(f"wrong {name} output during {label}")


def smoke(cli, busybox, root):
    repo = fixture(root)
    commit(repo, "initial")
    source = root / "source.img"
    receipt = json.loads(call(cli, "server", "source-disk", "--repo", repo,
                             "--output", source, "--json", stdout=subprocess.PIPE).stdout)
    if receipt["files"] != 1:
        raise ValueError("unexpected common selection")
    fc, kernel = root / "fc", root / "kernel"
    download(provision.FC, root / "fc.tgz",
             "1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd")
    provision.extract(root / "fc.tgz", "release-v1.18.0-x86_64/firecracker-v1.18.0-x86_64",
                      fc, provision.FC_SHA)
    download(provision.KERNEL, kernel, provision.KERNEL_SHA)
    # Use the same freshly built musl CLI on both sides of the protocol.
    base = root / "base"
    call(cli, "setup-server", "--output", base, "--fixed-root",
         "--busybox", busybox, "--busybox-sha256", provision.digest(busybox),
         "--firecracker", fc, "--firecracker-sha256", provision.FC_SHA,
         "--kernel", kernel, "--kernel-sha256", provision.KERNEL_SHA, "--json")
    bundle = root / "shared"
    call(sys.executable, "-I", Path(__file__).with_name("snapshot.py"), fc, kernel,
         base / "rootfs", base / "bundle/inputs.json", bundle, "--fixed-root",
         "--source-disk", source, "--source-sha256", receipt["sha256"])
    profile = bundle / "profile.toml"
    size = (repo / "src/common").stat().st_size
    check_phase(cli, root, repo, profile, "cold", 2, 2 * size)
    (repo / "src/alpha").write_text("edited")
    commit(repo, "change only alpha")
    check_phase(cli, root, repo, profile, "partial", 1, size)
    check_phase(cli, root, repo, profile, "warm", 0, 0)
    (repo / "src/common").write_text("updated shared input")
    commit(repo, "force streaming fallback")
    check_phase(cli, root, repo, profile, "changed", 2, 0)
    # Reuse the standalone snapshot to verify the server and guest together.
    call(sys.executable, "-IB", Path(__file__).resolve().parents[1] / "tests/ci_live.py",
         cli, base / "bundle/profile.toml")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path,
                        default=Path("target/x86_64-unknown-linux-musl/release/zipci"))
    parser.add_argument("--busybox", type=Path, default=Path("/usr/bin/busybox"))
    args = parser.parse_args()
    if os.geteuid() == 0 or not os.access("/dev/kvm", os.R_OK | os.W_OK):
        parser.error("requires a non-root user with KVM access")
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as tmp:
        smoke(args.cli.resolve(strict=True), args.busybox.resolve(strict=True), Path(tmp))
