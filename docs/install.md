# Install ZipCI

Install the same ZipCI version on the client and worker. The client reads your Git repository and caches results locally. On a cache miss, SSH starts a worker that restores a Firecracker microVM. Direct runs need no background service or additional listening port. For GitHub triggers use the [shared service](server.md) or a [standalone listener](github-integration.md).

## Install

### Ubuntu

The [ZipCI PPA](https://launchpad.net/~vladtemian/+archive/ubuntu/zipci) targets Ubuntu 22.04, 24.04 and 26.04 on amd64 and arm64. Use an x86-64 host with KVM for the worker.

```sh
sudo add-apt-repository -y ppa:vladtemian/zipci
sudo apt-get update
sudo apt-get install -y zipci
```

If the PPA is still publishing, download the [amd64 worker package](https://github.com/vtemian/zipci/releases/download/v0.2.2/zipci_0.2.2_amd64.deb) and check it against [SHA256SUMS](https://github.com/vtemian/zipci/releases/download/v0.2.2/SHA256SUMS). From the download directory, install it with `sudo apt-get install ./zipci_0.2.2_amd64.deb`. Continue with [server setup](#server).

### Homebrew

Install the client on macOS or Linux with Git and OpenSSH available.

```sh
brew install vtemian/tap/zipci
```

[GitHub Releases](https://github.com/vtemian/zipci/releases) also offers standalone archives, static Linux packages and checksums.

## Upgrade to 0.2.2

This release fixes two cases where a failed job could appear as a cache hit on retry. They involved invalid read markers with `auto_inputs` and conflicting outputs from concurrent writers to a shared cache.

Upgrade both the client and worker. Use `brew update && brew upgrade vtemian/tap/zipci` with Homebrew or `sudo apt-get update && sudo apt-get install --only-upgrade zipci` with the PPA. Check that `zipci --version` prints `zipci 0.2.2` on both machines. Restart the shared service with the upgraded binary when its queue is idle.

Check `zipci --help --json` for `run_control` and follow the [agent workflow](client-api.md#run-from-a-script). If you already installed the agent skill, review `zipci client skill` against your copy. The installer preserves local edits.

## Development build

Use the same revision on both machines. From a checkout with Rust 1.85+ run `cargo build --release --locked` and use `target/release/zipci` for these commands. On the worker automatic sudo requires a reviewed, root-owned binary at `/usr/bin/zipci`. A custom installation can reuse a prebuilt [environment](runtime.md) with `--program /absolute/path/to/zipci`. Fresh worker setup uses the installed executable as the guest. Use a static Linux build or the protected GNU package at `/usr/bin/zipci`. The latter uses the Ubuntu loader, libc, libm and libgcc runtime. Manual `setup-server --guest` inputs must be static and pinned by SHA-256.

For a fresh, authorized worker installation, build on that Ubuntu host. After reviewing the revision and checking for an existing installation, place the binary with `sudo install -o root -g root -m 0755 target/release/zipci /usr/bin/zipci`. Avoid overwriting a package-managed binary. For the client, put the build directory first on PATH or use the absolute binary path, including for `client skill`. Confirm `zipci --version` and `zipci client --help --json` on the selected build.

## Server

On the Ubuntu worker, run this once as your existing SSH user with administrator privileges. ZipCI invokes `sudo` internally.

```sh
zipci server setup
```

Setup installs missing tools, grants the worker KVM access, creates a sealed shell snapshot and verifies it as the worker user. A root session uses the dedicated `zipci` account. Setup leaves SSH keys and policy unchanged. See [what setup installs](first-worker.md) and the [trust model](snapshots.md#trust-model).

For shared CI, [start the service](first-worker.md#start-the-service) and [connect repositories from the terminal](client-api.md#connect-github-from-a-terminal). For direct SSH jobs, follow the client steps below.

## Client

Use an existing SSH alias with noninteractive access to the worker account and a verified host key. Replace `ci` below with that alias. Start at the root of a trusted Git repository with at least one commit.

```sh
zipci client onboard --host ci --verify
```

This checks your pipeline, enrolls the worker and tests the connection. When there is one GitHub Actions workflow, ZipCI imports it. If there are several, choose a path with `--workflow .github/workflows/test.yml`. With no workflow it creates the starter. Existing pipelines are validated in place. See [conversion and supported steps](github.md#convert-in-place).

Verification uses a separate temporary checkout. It sends a fixed pair of jobs, checks the artifact passed between them, then repeats the run against the same temporary cache. Expect two executions followed by two local hits and zero executions. The client sends detected tool names and version constraints to provision an [environment](runtime.md) when needed. New snapshots require noninteractive sudo or a separate administrator build. Only `--dependencies` sends supported lockfiles, which must contain public dependencies and no credentials. Use `--no-provision` to keep the minimal guest.

The guest tool check compares common commands in the pipeline to tools available on the guest PATH. It cannot see inside every script, verify every dependency or guarantee a project will pass. If tools are missing, use a [snapshot](snapshots.md) prepared for your project. Repeating server setup preserves an existing snapshot.

Review the pipeline and the destination before running trusted jobs. **Use the exact connection and pipeline in the printed run command** or the JSON `run_command` field. Automatic environments get a dedicated `env-…` connection derived from the host, program and snapshot identity. During an offline preview, `connection_pending` means the name depends on a snapshot ID that has yet to be verified. A saved default connection may point to a different machine.

Repeat to check cache reuse. Only jobs with caching enabled can hit. Once the pipeline is committed, omit `--pipeline` to use the configuration at the selected revision. Job inputs always come from Git.

### Other starting points

- **Find a saved worker** with `zipci client connections --json`. This works outside a checkout, makes no SSH calls and lists the host, program, remote profile path, fingerprint and slots by connection name. A valid local pin does not imply the worker is online. Inspect invalid entries locally. Supply the intended name explicitly.
- **Set capacity** with `zipci client onboard --host ci --slots 4 --verify --json`. Check `required_slots` during preview. The default budget of two must cover the largest job on a single SSH worker. A named profile requires an [explicit pool](workers.md). Changed pins need a new connection name.
- **Preview offline** with `zipci client onboard --dry-run --json`. To convert locally, omit `--dry-run`. Neither command requires a worker.
- **Verify an existing connection** with `zipci client verify --connection NAME`. This uses the same fixed sample and works outside a repository.
- **Keep connections separate** with `--connection NAME`. Use a new name for a new worker or a changed snapshot identity. Setup stores the pinned identity under `~/.config/zipci/connections/NAME` and separates caches by connection and checkout path.
- **Use a custom worker** with `--host ALIAS --program /opt/zipci/zipci --profile /srv/ci/bundle/profile.toml`. Paths and host must come from the operator. Onboarding never reads a worker address from a repository.

## Agent setup

Print the instructions with `zipci client skill` or install them for your coding agent.

```sh
zipci client skill --install codex
```

Choose `codex` for `$CODEX_HOME/skills` (default `~/.codex/skills`), `claude` for `~/.claude/skills` or `agents` for `~/.agents/skills`. The command installs only `zipci/SKILL.md`. It preserves existing edits. Restart the agent to discover the skill. You can also give an agent the [instructions directly](../skills/zipci/SKILL.md).

## Automation

Use `--json` for machine-readable output and check the exit code. Server setup supports `--dry-run` and needs root or noninteractive sudo in JSON mode. Onboarding reports `preview`, `validated`, `configured`, `worker_verified`, `review_tools` or `blocked` in `status`. Treat `review_tools` as a request to check missing commands before running the project. Job runs report `passed`, `executed`, `hits` and per-job results. A failed pipeline command can return `ok: false`, `stage` and `error` instead of job results. Parse stdout even on nonzero exit. Keep stderr private. See [job reports](pipelines.md#plan-a-run-and-export-artifacts).

[Cache behavior](caching.md) · [Multiple workers](workers.md) · [GitHub triggers and run control](github-integration.md)
