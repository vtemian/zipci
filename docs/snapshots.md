# Set up a Linux KVM worker

Use a dedicated worker with access to `/dev/kvm`. Read the [trust model](#trust-model) before running jobs. This recipe builds a minimal BusyBox guest for the [example pipeline](../zipci.toml). Add the tools and dependencies your jobs need before sealing a custom image.

For the packaged CLI, follow the [server quickstart](install.md#server). The rest of this guide covers building from source and customizing the guest.

## Install ZipCI

From the ZipCI checkout on Linux, use Git and stable Rust with the musl linker tools installed. Keep the Cargo binary directory on your `PATH` for the smoke tests.

```sh
cargo test --locked
cargo install --locked --path .
```

## Snapshot recipe (2026-12-15)

Use a disposable x86_64 Linux KVM machine, Python 3.11+, strace, e2fsprogs, a static BusyBox, a compatible uncompressed Firecracker guest vmlinux with built-in virtio block, ext4 and virtio-vsock, and a static x86_64 Linux ZipCI binary. Use matching CPU features and the same Firecracker binary for creation and restore. Build Firecracker from commit `535f6894c13f93ea2f83e1037a06ffcdefd6c386` following its build instructions. Its snapshot-load API accepts the vsock and root-disk overrides ZipCI uses. [Pinned schema](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/src/firecracker/swagger/firecracker.yaml) · [Upstream build instructions](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/docs/getting-started.md)

Prepare the image in a fresh directory. Set FC, VMLINUX and BUSYBOX to the absolute paths of your reviewed binaries. Run from the ZipCI checkout.

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
work=$(mktemp -d)
mkdir -p "$work/root/bin" "$work/root/dev" "$work/root/tmp"
install -m 755 scripts/init "$work/root/init"
install -m 755 "$BUSYBOX" "$work/root/bin/busybox"
ln -s busybox "$work/root/bin/sh"
ln -s busybox "$work/root/bin/cat"
ln -s busybox "$work/root/bin/sort"  # used by the SSH worker smoke test
install -m 755 target/x86_64-unknown-linux-musl/release/zipci "$work/root/bin/zipci"
sudo mknod -m 600 "$work/root/dev/console" c 5 1
truncate -s 64M "$work/rootfs"
sudo mkfs.ext4 -q -F -d "$work/root" "$work/rootfs"
python3 - "$FC" "$VMLINUX" "$work/rootfs" > "$work/inputs.json" <<'PY'
import hashlib, json, sys
lock = {"firecracker_commit": "535f6894c13f93ea2f83e1037a06ffcdefd6c386"}
for name, path in zip(("binary", "kernel", "rootfs"), sys.argv[1:]):
    with open(path, "rb") as f:
        lock[name] = hashlib.file_digest(f, "sha256").hexdigest()
print(json.dumps(lock))
PY
python3 scripts/snapshot.py "$FC" "$VMLINUX" "$work/rootfs" "$work/inputs.json" "$work/bundle"
```

## Install and verify the bundle

Keep the three locked inputs and reviewed lock file to repeat the recipe. Fresh boots and filesystem creation can produce different bytes. Each generated bundle has its own identity. Install it in an administrator-owned directory, readable by the runner. Verify before use.

```sh
# Compare both bundles against the ID produced during provisioning.
expected=$(sed -n 's/^id = "\(.*\)"/\1/p' "$work/bundle/profile.toml")
verify_bundle() (
  cd "$1" && test -n "$expected" &&
    test "$(zipci fingerprint binary state memory rootfs)" = "$expected"
)

# Stop if the destination already exists. Preserve the sealed file modes.
verify_bundle "$work/bundle" &&
  sudo mkdir -p /srv/zipci &&
  sudo mkdir -m 0755 /srv/zipci/bundle &&
  sudo cp -aT --no-preserve=ownership "$work/bundle" /srv/zipci/bundle &&
  verify_bundle /srv/zipci/bundle &&
  sh scripts/smoke.sh /srv/zipci/bundle/profile.toml
```

The first smoke script checks outputs and VM launch counts across cold, warm and partially cached runs. To test observation, exact hits across two local worker states, reports and a shared directory, run `bash scripts/cache-smoke.sh --profile /srv/zipci/bundle/profile.toml` with Bash, Python 3 and a guest kernel supporting inotify. Both scripts use disposable Git repositories.

For Firecracker v1.18.0, use `scripts/snapshot.py --fixed-root` with `firecracker_commit` set to `v1.18.0` in the input lock. Provision the read-only disk at a permanent administrator-controlled path before boot. The snapshot embeds the absolute path and the bundle links to it. Protect the disk and ancestors like the bundle. The builder also accepts `--cpus N` and `--memory MiB`.

## Trust model

Run only reviewed jobs on a dedicated unprivileged worker. The guest executes shell commands, and the host starts Firecracker directly without a jailer, per-job host cgroups, or quotas for VM logs and cache growth. The recipe attaches no network device, shares a read-only root disk and mounts a fresh in-memory workspace. Snapshots capture RAM and machine state, including secrets, clocks and randomness. Create them before processing jobs and keep credentials out of the image and memory. Review [Firecracker's production host guidance](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/docs/prod-host-setup.md).

The runner trusts the profile ID and cached records. Verify the fingerprint against a trusted provisioning record and protect every ancestor directory against replacement. Keep the bundle directory mode 0555, data and profile 0444, and executable 0555, owned by a different administrative account. Protect the input lock with the same trust boundary. Use separate mode-0700 state directories and worker accounts for distinct trust domains. Anyone able to write the state directory can supply cached artifacts. Enable caching only for deterministic jobs and declare all inputs.

An optional profile field `https_host` forwards guest vsock port 8443 to TCP 443 on one host. The guest can send arbitrary bytes to that endpoint. Isolate its cache and use only trusted jobs. For HTTP CONNECT clients, include [guest-proxy.py](../scripts/guest-proxy.py) and Python 3 in the guest. Run `python3 guest-proxy.py HOST` from the directory containing the script and set `https_proxy=http://127.0.0.1:18080`. Clients verify certificates. Disable caching when a fresh response is required.

Once the smoke tests pass, [run the example pipeline](pipelines.md#plan-a-run-and-export-artifacts).

[Back to ZipCI](../README.md)
