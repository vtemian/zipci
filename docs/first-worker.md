# First worker on Ubuntu

Use a dedicated x86-64 Ubuntu host with KVM, internet access for downloads and an existing SSH login with administrator privileges. [Install the Ubuntu package](install.md#ubuntu), then run one command on the worker.

```sh
zipci server setup
```

## What setup does

- Uses your SSH account as the worker and invokes `sudo` for privileged operations. When launched directly as root, it uses the dedicated `zipci` account.
- Installs missing tools and grants the worker access to KVM through the `kvm` group.
- Prepares Firecracker v1.18.0, a pinned demo kernel, BusyBox, the Ubuntu host’s Bash runtime and a compatible ZipCI guest. The input record includes hashes for Bash, the loader and its libraries.
- Seals the snapshot bundle, writes its profile to `/srv/zipci/bundle/profile.toml` and verifies the installation as the worker user.

Setup leaves SSH policy and keys unchanged. Your client needs existing SSH access to the worker account. The optional `--dry-run` flag previews changes, and `--json` provides structured output for automation.

## First run

[Connect from the client](install.md#client) to run the two-job starter pipeline. The default shell guest can run simple Bash and sh workflows. Existing snapshots are preserved and may have fewer tools. Use a maintained [custom guest](snapshots.md) for builds that need a compiler or other tools. Only run [trusted jobs](snapshots.md#trust-model).
