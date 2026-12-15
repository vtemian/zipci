# ZipCI

ZipCI runs a committed Git pipeline on a self-hosted Linux KVM worker. Independent jobs can run concurrently. A cache miss restores a Firecracker microVM and streams selected blobs and dependency artifacts over vsock. A hit returns the cached outputs before starting Firecracker.

## Quickstart

Install Rust stable and Git, then run from this checkout:

```sh
cargo test --locked
cargo install --locked --path .
zipci check
```

The example in `zipci.toml` defines two independent jobs. Each receives only its declared files. Jobs write regular files under `$ZIPCI_OUT`. A job with `needs = ["first"]` receives those outputs under `$ZIPCI_DEPS/first`. Input paths are relative to the repository root. Commit pipeline changes before running them.

On a compatible Linux worker with a sealed snapshot bundle, use a private state directory for this repository and trust level:

```sh
umask 077
zipci run --rev HEAD --profile /srv/zipci/bundle/profile.toml \
  --state "$HOME/.cache/zipci-example" --jobs 2 --artifacts results
```

The output directory must be new. Repeating the run with a different output directory reuses successful cacheable jobs. ZipCI currently provides a local CLI. Webhook intake and deployment scheduling are outside this implementation.

## Snapshot recipe (2026-12-15)

Use a disposable x86_64 Linux KVM machine, Python 3.11+, strace, e2fsprogs, a static BusyBox, a compatible uncompressed Firecracker guest vmlinux with built-in virtio block, ext4 and virtio-vsock, and a static x86_64 Linux ZipCI binary. Use matching CPU features and the same Firecracker binary for creation and restore. Build Firecracker from commit `535f6894c13f93ea2f83e1037a06ffcdefd6c386` following its build instructions. Its snapshot-load API accepts the vsock and root-disk overrides ZipCI uses. [Pinned schema](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/src/firecracker/swagger/firecracker.yaml) · [Upstream build instructions](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/docs/getting-started.md)

Prepare the image in a fresh directory. Set FC, VMLINUX and BUSYBOX to the absolute paths of your reviewed binaries. Run from the ZipCI checkout:

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
work=$(mktemp -d)
mkdir -p "$work/root/bin" "$work/root/dev" "$work/root/tmp"
install -m 755 scripts/init "$work/root/init"
install -m 755 "$BUSYBOX" "$work/root/bin/busybox"
ln -s busybox "$work/root/bin/sh"
ln -s busybox "$work/root/bin/cat"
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

Keep the three locked inputs and reviewed lock file to repeat the recipe. Fresh boots and filesystem creation can produce different bytes. Each generated bundle has its own identity. Install it in an administrator-owned directory, readable by the runner. Verify before use:

```sh
(cd "$work/bundle" && test "$(zipci fingerprint binary state memory rootfs)" = "$(sed -n 's/^id = "\(.*\)"/\1/p' profile.toml)")
sudo install -d -m 0755 /srv/zipci
sudo cp -R "$work/bundle" /srv/zipci/bundle  # destination must be new
sudo chown -R root:root /srv/zipci/bundle
sh scripts/smoke.sh /srv/zipci/bundle/profile.toml
```

The smoke script runs the checked-in pipeline twice, compares outputs, and counts Firecracker process launches. It expects two cold launches and zero warm launches.

## Trust model

Run only reviewed jobs on a dedicated unprivileged worker. The guest executes shell commands, and the host starts Firecracker directly without a jailer, per-job host cgroups, or quotas for VM logs and cache growth. The recipe attaches no network device, shares a read-only root disk and mounts a fresh in-memory workspace. Snapshots capture RAM and machine state, including secrets, clocks and randomness. Create them before processing jobs and keep credentials out of the image and memory. Review [Firecracker's production host guidance](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/docs/prod-host-setup.md).

The runner trusts the profile ID and cached records. Verify the fingerprint against a trusted provisioning record and protect every ancestor directory against replacement. Keep the bundle directory mode 0555, data and profile 0444, and executable 0555, owned by a different administrative account. Protect the input lock with the same trust boundary. Use separate mode-0700 state directories and worker accounts for distinct trust domains. Anyone able to write the state directory can supply cached artifacts. Enable caching only for deterministic jobs and declare all inputs. No performance measurements are published.
