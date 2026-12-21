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

## Share a source disk

On a trusted, single-repository worker, reuse stable Git inputs across local VM
restores. This is opt-in. The default SSH relay still streams files. The drive
is attached to the profile for its entire life. Only use it where every job is
trusted to read every file on the drive. Never put secrets on it.

Build a base from the intersection of at least two jobs at one commit. Use
`--group NAME` to limit selection to a batch group. Without a group the command
uses all jobs. An empty intersection fails. This only reads Git and the pipeline,
including case expansion and `exclude_inputs`. The output must be a new path.

```sh
zipci server source-disk --rev HEAD --output source.img --json
```

Record the returned `sha256`. Install the image at a permanent, protected path
readable by the worker. Use an administrator-owned file with mode 0440 and a
dedicated group. Keep the image and all ancestors out of worker write access.
Multiple profiles may use that same image. Never replace an active image in place.

Build a fresh guest with the matching agent and init script. The fixed-root
capture command accepts `--source-disk /absolute/path/source.img` together with
`--source-sha256 HEX`. A custom init must redirect stdin from `/dev/vdb` when
`ZIPCI_SOURCE_DISK=1`, after mounting devtmpfs and before dropping privileges.
Keep the device root-only. The job shell receives null stdin. Capture refuses
an agent that does not confirm the block device. Seal the new bundle, then run
`zipci server doctor --profile FILE --json`. For manual fingerprints append the
source image after the rootfs as the fifth file.

A file uses the drive only when Git ID, path, length and executable bit match.
The guest checks the SHA-256 while copying to a private, writable workspace.
New or modified files travel over vsock. Deleted files are absent. An invalid
index or damaged payload fails the run. Cache hits need no disk read or VM.
With `ZIPCI_BENCHMARK_METRICS=1`, compare `source_disk_bytes` with the remaining
`input_bytes`. Disk bytes avoid vsock traffic but still require guest reads.

For a local A/B test, run the same revision and profile twice with fresh
`--state` directories and metrics enabled. Set `ZIPCI_BENCHMARK_INLINE=1`
only for the inline run. Compare job digests and test summaries before times.
With a matching guest, `zipci run` writes microseconds to stderr for payload
reads, SHA-256 verification, file creation and writes, and command execution.
The command time includes any batch helper. Its per-member records separate
workspace projection, command execution, and cleanup including output handling.
Concurrent guests overlap, so use the run report for wall time.

To exercise two parallel restores, a single-job edit, a fully cached replay and
a shared input change, run the disposable smoke test on a Linux KVM host. Use
the static musl binary built above and a static BusyBox. It downloads the pinned
Firecracker and kernel and removes its temporary data on exit.

```sh
python3 scripts/source-smoke.py
```

## Snapshot installed dependencies

For a toolchain you manage, prepare the installed tree once. Every restore gets the same read-only files at `/opt/zipci-deps`. A cold result cache still runs the tests. Use [shared fixtures](../examples/shared-fixtures/zipci.toml) for data generated from source during a run.

Use a trusted Linux ext4 guest with a shell `/init`, `/opt`, `/proc`, GNU tar, mount and umount. The minimal BusyBox example lacks these prerequisites. Allow free space for the archive on disk and RAM for the unpacked files plus the job. The builder requires Python 3.10+ and e2fsprogs. Run it unprivileged in a private directory on the worker.

For example, stage an offline installation under `stage/node_modules` using the guest OS, architecture and pinned Node version. Record the exact manifests used for the install. Exclude credentials, npm configuration, registry caches, source and test results.

```sh
sha256sum package.json package-lock.json > stage/manifests
tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner --hard-dereference --mode='a+rX' -cf deps.tar -C stage node_modules manifests
sha256sum deps.tar
```

Record and approve that digest as `DEPS_SHA256` in the provisioning lock. Use the reviewed base disk and its existing snapshot input lock. The helper verifies copies of both the archive and base disk, rejects unsafe paths, and writes a new disk and lock. Use relative links directly to regular files in the tree. Hard links, chained links and special files are rejected.

```sh
python3 scripts/dependency_snapshot.py base/rootfs base/inputs.json deps.tar image --sha256 "$DEPS_SHA256" --size-mib 1024
```

For Firecracker v1.18.0, have the administrator install `image` at a permanent protected path such as `/srv/zipci/image`. Keep the directory 0550 and its two files 0440 with a group readable by the builder and worker. Boot from that path once to populate the read-only tmpfs before capture.

```sh
python3 scripts/snapshot.py "$FC" "$VMLINUX" /srv/zipci/image/rootfs /srv/zipci/image/inputs.json bundle --fixed-root --memory 4096
```

Seal and verify the resulting bundle as above. List the manifests in every consuming job's inputs or in a required dependency check. Inside the workspace, run `sha256sum -c /opt/zipci-deps/manifests` before linking `ln -s /opt/zipci-deps/node_modules node_modules`. Use `cp -a` in jobs that need writable files or check resolved paths. Rebuild and select the new profile whenever a pin changes. Its fingerprint invalidates results tied to the old disk. Report snapshot preparation time separately from cold and warm runs.

## Trust model

Run only reviewed jobs on a dedicated unprivileged worker. The guest executes shell commands, and the host starts Firecracker directly without a jailer, per-job host cgroups, or quotas for VM logs and cache growth. The recipe attaches no network device, shares a read-only root disk and mounts a fresh in-memory workspace. Snapshots capture RAM and machine state, including secrets, clocks and randomness. Create them before processing jobs and keep credentials out of the image and memory. Review [Firecracker's production host guidance](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/docs/prod-host-setup.md).

The runner trusts the profile ID and cached records. Verify the fingerprint against a trusted provisioning record and protect every ancestor directory against replacement. Keep the bundle directory mode 0555, data and profile 0444, and executable 0555, owned by a different administrative account. Protect the input lock with the same trust boundary. Use separate mode-0700 state directories and worker accounts for distinct trust domains. Anyone able to write the state directory can supply cached artifacts. Enable caching only for deterministic jobs and declare all inputs.

An optional profile field `https_host` forwards guest vsock port 8443 to TCP 443 on one host. The guest can send arbitrary bytes to that endpoint. Isolate its cache and use only trusted jobs. For HTTP CONNECT clients, include [guest-proxy.py](../scripts/guest-proxy.py) and Python 3 in the guest. Run `python3 guest-proxy.py HOST` from the directory containing the script and set `https_proxy=http://127.0.0.1:18080`. Clients verify certificates. Disable caching when a fresh response is required.

Once the smoke tests pass, [run the example pipeline](pipelines.md#plan-a-run-and-export-artifacts).

[Back to ZipCI](../README.md)
