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

If the PPA is still publishing, download the [amd64 worker package](https://github.com/vtemian/zipci/releases/download/v0.1.2/zipci_0.1.2_amd64.deb) and check it against [SHA256SUMS](https://github.com/vtemian/zipci/releases/download/v0.1.2/SHA256SUMS). From the download directory, install it with `sudo apt-get install ./zipci_0.1.2_amd64.deb`. Continue with [server setup](#server).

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

Setup installs missing tools, grants the worker KVM access, creates a sealed shell snapshot and verifies it as the worker user. A root session uses the dedicated `zipci` account. Setup leaves SSH keys and policy unchanged. See [what setup installs](first-worker.md) and the [trust model](snapshots.md#trust-model).

## Client

Use an existing SSH alias with noninteractive access to the worker account and a verified host key. Replace `ci` below with that alias. Start at the root of a trusted Git repository with at least one commit.

```sh
zipci client onboard --host ci --verify
```

This checks your pipeline, enrolls the worker and tests the connection. When there is one GitHub Actions workflow, ZipCI imports it. If there are several, choose a path with `--workflow .github/workflows/test.yml`. With no workflow it creates the starter. Existing pipelines are validated in place. See [conversion and supported steps](github.md#convert-in-place).

Verification uses a separate temporary checkout. It sends a fixed pair of jobs, checks the artifact passed between them, then repeats the run against the same temporary cache. Expect two executions followed by two local hits and zero executions. No source from your repository leaves the client during onboarding.

The guest tool check compares common commands in the pipeline to tools available on the guest PATH. It cannot see inside every script, verify every dependency or guarantee a project will pass. If tools are missing, use a [snapshot](snapshots.md) prepared for your project. Repeating server setup preserves an existing snapshot.

Review the pipeline before running trusted jobs. With the default connection and a TOML pipeline, use the following command.

```sh
zipci client run --connection default --pipeline zipci.toml
```

Repeat to check cache reuse. Only jobs with caching enabled can hit. Once the pipeline is committed, omit `--pipeline` to use the configuration at the selected revision. Job inputs always come from Git.

### Other starting points

- **Preview offline** with `zipci client onboard --dry-run --json`. To convert locally, omit `--dry-run`. Neither command requires a worker.
- **Verify an existing connection** with `zipci client verify`. This uses the same fixed sample and works outside a repository.
- **Keep connections separate** with `--connection NAME`. Use a new name for a new worker or a changed snapshot identity. Setup stores the pinned identity under `~/.config/zipci/connections/NAME` and separates caches by connection and checkout path.
- **Use a custom worker** with `--host ALIAS --program /opt/zipci/zipci --profile /srv/ci/bundle/profile.toml`. Paths and host must come from the operator. Onboarding never reads a worker address from a repository.

## Agent setup

Print the instructions with `zipci client skill` or install them for your coding agent.

```sh
zipci client skill --install codex
```

Choose `codex` for `$CODEX_HOME/skills` (default `~/.codex/skills`), `claude` for `~/.claude/skills` or `agents` for `~/.agents/skills`. The command installs only `zipci/SKILL.md`. It preserves existing edits. Restart the agent to discover the skill. You can also give an agent the [instructions directly](../skills/zipci/SKILL.md).

## Automation

Use `--json` for machine-readable output and check the exit code. Server setup supports `--dry-run` and needs root or noninteractive sudo in JSON mode. Onboarding reports `preview`, `validated`, `configured`, `worker_verified`, `review_tools` or `blocked` in `status`. Treat `review_tools` as a request to check missing commands before running the project. Job runs report `passed`, `executed`, `hits` and per-job results. A failed preflight can exit before producing a run report.

[Cache behavior](caching.md) · [Multiple workers](workers.md) · [GitHub integration](github.md)
