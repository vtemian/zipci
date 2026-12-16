# First worker on Ubuntu

Run the [starter pipeline](install.md#client) on a dedicated x86-64 Ubuntu 24.04 or 26.04 host with KVM and SSH. This example uses ZipCI 0.1.0, [Firecracker v1.18.0](https://github.com/firecracker-microvm/firecracker/releases/tag/v1.18.0) and a pinned [upstream demonstration kernel](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/getting-started.md). Use these demo inputs only for the smoke test. Use your own maintained, reviewed guest for real work. Read the [trust model](snapshots.md#trust-model) before granting access.

## 1. Prepare the host as an administrator

Use a fresh machine with an existing dedicated non-root SSH account called `zipci`. [Install ZipCI](install.md#install) at `/usr/bin/zipci`. The PPA package works with the static guest downloaded below. Use a new directory on an executable filesystem. Firecracker stores the absolute disk path in this snapshot.

```bash
set -euo pipefail
sudo apt-get install -y ca-certificates curl python3 e2fsprogs busybox-static
sudo usermod -aG kvm zipci
sudo mkdir -m 0700 /srv/zipci-demo
sudo chown zipci /srv/zipci-demo
```

## 2. Create the snapshot as the worker

Start a fresh SSH login as `zipci` to pick up group membership. Run this in Bash. It checks the archive hashes before extracting any executables. The BusyBox pin is derived locally from the administrator-installed Ubuntu package. The other pins correspond to the [ZipCI release](https://github.com/vtemian/zipci/releases/tag/v0.1.0) and the upstream artifacts listed above.

```bash
set -euo pipefail
umask 077
zipci doctor --server --json
test "$(zipci --version)" = 'zipci 0.1.0'
work=$(mktemp -d)
cd "$work"
fetch() {
  curl -qfsSL --proto '=https' --proto-redir '=https' --retry 2 -o "$1" "$2"
  printf '%s  %s\n' "$3" "$1" | sha256sum -c -
}
fetch firecracker.tgz \
  https://github.com/firecracker-microvm/firecracker/releases/download/v1.18.0/firecracker-v1.18.0-x86_64.tgz \
  1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd
fetch vmlinux \
  https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.14/x86_64/vmlinux-6.1.155 \
  e41c7048bd2475e7e788153823fcb9166a7e0b78c4c443bd6446d015fa735f53
fetch guest.tar.gz \
  https://github.com/vtemian/zipci/releases/download/v0.1.0/zipci-0.1.0-x86_64-unknown-linux-musl.tar.gz \
  e9d55493e4224798940912aab8d02680556418093bdf498e4fae02c7084ca0df
tar -xOzf firecracker.tgz release-v1.18.0-x86_64/firecracker-v1.18.0-x86_64 > firecracker
tar -xOzf guest.tar.gz zipci-0.1.0-x86_64-unknown-linux-musl/zipci > guest
chmod 0700 firecracker guest
busybox=/usr/bin/busybox
args=(--fixed-root --output /srv/zipci-demo/base
      --firecracker "$work/firecracker" --firecracker-sha256 b33f46cd6d88834cf6a4f8d184f08f219809c636236bffd286d233a60602a2ba
      --kernel "$work/vmlinux" --kernel-sha256 e41c7048bd2475e7e788153823fcb9166a7e0b78c4c443bd6446d015fa735f53
      --guest "$work/guest" --guest-sha256 f0cf66298156c69f19e25fd2bcead8b39ff0d790e2cfe4778b99f5448f2eb3e3
      --busybox "$busybox" --busybox-sha256 "$(sha256sum "$busybox" | cut -d' ' -f1)")
zipci setup-server "${args[@]}" --dry-run --json
zipci setup-server "${args[@]}" --json
```

Save the reported `id` and log out. The downloads under `$work` are disposable. Keep `/srv/zipci-demo/base` in place.

## 3. Seal the files as an administrator

Keep the worker idle while sealing. Review the files and confirm that the only link is `bundle/rootfs` pointing to the expected disk. Set `expected` to the snapshot ID recorded during provisioning. These commands protect the parent directory as well as the bundle.

```bash
set -euo pipefail
: "${expected:?Set expected to the saved snapshot ID}"
base=/srv/zipci-demo/base
test "$(sudo readlink "$base/bundle/rootfs")" = "$base/rootfs"
sudo chown -h root:root /srv/zipci-demo "$base" "$base/rootfs" "$base/bundle"
sudo chmod 0555 /srv/zipci-demo "$base"
sudo chown -h root:root "$base"/bundle/*
actual=$(cd "$base/bundle" && zipci fingerprint binary state memory rootfs)
test "$actual" = "$expected"
sudo -u zipci /usr/bin/zipci doctor --server --profile "$base/bundle/profile.toml" --json
```

## 4. Connect from the client

Verify the SSH host key and configure the alias `ci` to use the worker account. Run these commands in an existing Git repository with a commit and no ZipCI pipeline.

```sh
zipci setup-client --host ci --profile /srv/zipci-demo/base/bundle/profile.toml --json
```

Compare `profile_id` to the ID you saved before running any jobs.

```sh
zipci init --json
zipci run --connection default --pipeline zipci.toml --json
zipci run --connection default --pipeline zipci.toml --json
```

Expect two executions on the first run and two cache hits on the second. The example uses a read-only guest with BusyBox. [Customize the guest](snapshots.md) before adding jobs that need other tools.
