# Install ZipCI

Install the same version on both sides. A **client** selects Git inputs, plans jobs and holds the result cache. A **server** restores a sealed microVM on a cache miss. SSH starts the worker on demand. Installation starts no service and opens no network port.

## Install

On macOS or Linux with Homebrew, use `brew install vtemian/tap/zipci`. You also need Git and an OpenSSH client. The examples below use the Ubuntu worker path `/usr/bin/zipci`. For another prefix, pass the worker's absolute path to `setup-client --program`.

On Ubuntu 22.04, 24.04 or 26.04, use the [ZipCI archive](https://launchpad.net/~vladtemian/+archive/ubuntu/zipci) for amd64 or arm64.

```sh
sudo add-apt-repository -y ppa:vladtemian/zipci
sudo apt-get update
sudo apt-get install -y zipci
zipci --version
```

For offline distribution, download the matching tarball or static Linux `.deb` and `SHA256SUMS` from [GitHub Releases](https://github.com/vtemian/zipci/releases). Verify the selected file against a trusted copy of the checksums before extracting it or running `sudo apt install ./zipci_0.1.0_amd64.deb`. Use a single package manager per host.

## Client

Ask your worker administrator for the host key fingerprint, account, executable and profile paths. Configure an SSH alias such as `ci` with that account in `~/.ssh/config`. Verify the host key against the administrator's fingerprint on your first SSH login. ZipCI requires batch authentication, strict host key checking and clean stdout.

From an existing trusted repository with at least one commit, run the following. Skip `init` if you already have a pipeline.

```sh
zipci doctor --json
zipci setup-client --host ci --json
zipci init --json
zipci check --pipeline zipci.toml --json
zipci plan --connection default --pipeline zipci.toml --json
zipci run --connection default --pipeline zipci.toml --json
zipci run --connection default --pipeline zipci.toml --json
```

The starter pipeline passes an artifact between two jobs. The first run should execute both. The second should report two hits and zero executions. Replace the smoke commands with your own [jobs and inputs](pipelines.md). Commit the reviewed pipeline to omit `--pipeline`. Job inputs always come from Git. Planning works offline once enrolled.

Enrollment runs a remote diagnostic without sending repository contents. It pins the worker identity under `~/.config/zipci/connections/default`. Repeating identical enrollment is safe. For a different profile or pool, review the new identity and choose a new `--name`. The client separates state by connection and checkout path. Never reuse a connection or explicit `--state` across trust levels, including when reusing checkout paths. See [caching](caching.md) and [multiple workers](workers.md) for shared storage and observer requirements.

## Server

For a first smoke test on Ubuntu, use the [step-by-step demo with pinned downloads](first-worker.md). The instructions below cover operator-supplied inputs.

Use a dedicated x86-64 Linux KVM host. Only run reviewed, trusted jobs. Read the [trust model](snapshots.md#trust-model) before granting SSH access. The minimal snapshot runs the starter pipeline. Build a [custom guest](snapshots.md) to include additional compilers, runtimes or tools.

1. Install ZipCI, Python 3.11+ as `python3`, e2fsprogs and static BusyBox. On Ubuntu 24.04 or newer the additional packages are `python3 e2fsprogs busybox-static`. Create a dedicated non-root SSH account with read/write access to `/dev/kvm`, usually through the `kvm` group. Log in again after changing groups. Run `zipci doctor --server --json` from that account.
2. Obtain the [pinned Firecracker build and compatible guest kernel](snapshots.md#snapshot-recipe-2026-12-15). Set the absolute paths and SHA-256 pins below from your reviewed inputs. The Ubuntu PPA uses dynamic linking, so supply a static guest from the matching `x86_64-unknown-linux-musl` release tarball. Verify the archive before deriving the extracted executable's SHA-256. With the static Linux release as your host CLI, omit both guest flags.
3. Stage the bundle from the worker account using a short path on an executable filesystem. Run this in Bash. The dry run verifies hashes and the destination. The second command boots the VM and saves the snapshot.

```bash
umask 077
work=$(mktemp -d)
args=(--output "$work/base"
      --firecracker "$FC" --firecracker-sha256 "$FC_SHA256"
      --kernel "$VMLINUX" --kernel-sha256 "$KERNEL_SHA256"
      --busybox "$BUSYBOX" --busybox-sha256 "$BUSYBOX_SHA256"
      --guest "$GUEST" --guest-sha256 "$GUEST_SHA256")
zipci setup-server "${args[@]}" --dry-run --json
zipci setup-server "${args[@]}" --json
```

4. Have an administrator review the staged files, fingerprint and printed `install_command`. Install to a new administrator-owned `/srv/zipci/bundle`. The worker must be able to read the files and execute the Firecracker binary. Protect the entire directory chain from worker writes. Never run shell output automatically. As the worker, verify the installed bytes and ownership.

```sh
zipci doctor --server --profile /srv/zipci/bundle/profile.toml --json
```

5. Give clients the verified SSH details and profile ID. No daemon is needed. The default SSH program is `/usr/bin/zipci`, the default profile is `/srv/zipci/bundle/profile.toml` and the default capacity is two slots per invocation. Enforce host resource limits independently.

For **Firecracker v1.18.0**, add `--fixed-root` and replace `"$work/base"` with a permanent absolute path. Use a fresh staging parent on the final filesystem, for example `/srv/zipci/v1` with write access for provisioning only. After setup, the administrator must also take ownership of the staging parent and remove worker write access there. Keep the disk and bundle in place. Pass the resulting path, such as `--profile /srv/zipci/v1/base/bundle/profile.toml`, to both server diagnostics and client enrollment.

## Automation

Use `--json` and check exit status. Diagnostics include `ok`, `role`, `checks` and `fixes`. Setup never prompts. Enrollment reports `created` and `profile_id`. Initialization refuses to overwrite an existing pipeline. Completed runs report `passed`, `executed`, `hits` and per-job results. Keep stdout separate from stderr and handle errors before a report is available. The [GitHub integration](github.md) is optional. No webhook or deployment is configured by these steps.
