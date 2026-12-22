# First worker on Ubuntu

Use a dedicated x86-64 Ubuntu host with KVM, internet access for downloads and an existing SSH login with administrator privileges. [Install the Ubuntu package](install.md#ubuntu), then run one command on the worker.

```sh
zipci server setup
```

## What setup does

- Uses your SSH account as the worker and invokes `sudo` for privileged operations. When launched directly as root, it uses the dedicated `zipci` account.
- Grants the worker access to KVM through the `kvm` group. Fresh installs add missing tools including Git.
- Prepares Firecracker v1.18.0, a pinned demo kernel, BusyBox, the Ubuntu host’s Bash runtime and the running ZipCI executable as the guest agent. The input record includes hashes for the agent, Bash, the loader and its libraries.
- Seals the snapshot bundle, writes its profile to `/srv/zipci/bundle/profile.toml` and verifies the installation as the worker user.
- Prepares a private dashboard directory at `/srv/zipci/dashboard` for the worker account. Existing settings and credentials are preserved.

Setup leaves SSH policy and keys unchanged. Your client needs existing SSH access to the worker account. The optional `--dry-run` flag previews changes, and `--json` provides structured output for automation.

Fresh snapshots use the installed agent for live logs, secret delivery and
artifacts from failed jobs. Repeating setup verifies the installed snapshot
and leaves its guest version unchanged. For newer guest features, provision
a fresh worker or select a reviewed replacement profile.

## Start the service

Setup leaves the service stopped. To run it in the foreground, use the worker
account in a session with KVM group access.

```sh
zipci server start --config /srv/zipci/dashboard/server.toml
```

The generated configuration listens on `127.0.0.1:8080`. Use a private tunnel
for remote access. The initial administrator token is in
`/srv/zipci/dashboard/owner.token`. Keep that file private. The setup report
includes the paths to the files and omits the token itself. Use the generated
`client_config` to [add a repository from a terminal](client-api.md#connect-github-from-a-terminal).
When server or client settings differ from the defaults, setup preserves the files and reports a null
`client_config`. [Configure the client manually](client-api.md) for the actual listener before sending credentials.
A [browser console](console.md) is optional.

## First run

[Connect from the client](install.md#client) to run the two-job starter pipeline. The default shell guest can run simple Bash and sh workflows. Existing snapshots are preserved and may have fewer tools. Use a maintained [custom guest](snapshots.md) for builds that need a compiler or other tools. Only run [trusted jobs](snapshots.md#trust-model).
