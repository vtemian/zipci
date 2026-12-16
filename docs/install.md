# Install ZipCI

Install the same ZipCI version on the client and worker. The client reads your Git repository and caches results locally. On a cache miss, SSH starts a worker that restores a Firecracker microVM. ZipCI requires no background service or additional listening port.

## Install

### Ubuntu

The [ZipCI PPA](https://launchpad.net/~vladtemian/+archive/ubuntu/zipci) targets Ubuntu 22.04, 24.04 and 26.04 on amd64 and arm64. Use an x86-64 host with KVM for the worker.

```sh
sudo add-apt-repository -y ppa:vladtemian/zipci
sudo apt-get update
sudo apt-get install -y zipci
```

If the PPA is still publishing, download the [amd64 worker package](https://github.com/vtemian/zipci/releases/download/v0.1.1/zipci_0.1.1_amd64.deb) and check it against [SHA256SUMS](https://github.com/vtemian/zipci/releases/download/v0.1.1/SHA256SUMS). From the download directory, install it with `sudo apt-get install ./zipci_0.1.1_amd64.deb`. Continue with [server setup](#server).

### Homebrew

Install the client on macOS or Linux with Git and OpenSSH available.

```sh
brew install vtemian/tap/zipci
```

[GitHub Releases](https://github.com/vtemian/zipci/releases) also offers standalone archives, static Linux packages and checksums.

## Server

On the Ubuntu worker, run this once as your existing SSH user with administrator privileges. ZipCI invokes `sudo` internally.

```sh
zipci server setup
```

Setup installs missing tools, grants the worker KVM access, creates a sealed demo snapshot and verifies it as the worker user. A root session uses the dedicated `zipci` account. Setup leaves SSH keys and policy unchanged. See [what setup installs](first-worker.md) and the [trust model](snapshots.md#trust-model).

## Client

For agent onboarding or a repository with GitHub Actions, follow the [conversion guide](github.md#onboard-with-an-agent). The steps below create a starter pipeline.

Use an existing SSH alias with noninteractive access to the worker account and a verified host key. Replace `ci` below with that alias. Start from a trusted Git repository with at least one commit and no existing ZipCI pipeline.

```sh
zipci client doctor
zipci client setup --host ci
zipci client init
zipci client check --pipeline zipci.toml
zipci client plan --connection default --pipeline zipci.toml
zipci client run --connection default --pipeline zipci.toml
```

The starter pipeline writes an artifact and verifies its contents in a second job. With an empty cache, both jobs execute. Repeat the last command without changing the inputs to see two hits and zero executions.

Client setup verifies the worker and saves its snapshot identity under `~/.config/zipci/connections/default` without sending repository files. After setup, planning works offline. ZipCI separates caches by connection and checkout path. Keep each connection within one trust boundary.

Already have a [pipeline](pipelines.md)? Skip initialization. Omit `--pipeline` to use the configuration committed at the selected revision. Job inputs always come from Git.

## Automation

Use `--dry-run` on server setup to preview changes. Use `--json` for machine-readable output and check the exit code. In JSON mode, server setup requires root or noninteractive `sudo` access. Completed runs report `passed`, `executed`, `hits` and per-job results. A failed preflight can exit before producing a run report.

[Cache behavior](caching.md) · [Multiple workers](workers.md) · [GitHub integration](github.md)
