<h1 align="center">
  <img src="https://raw.githubusercontent.com/vtemian/zipci/main/.github/mark.svg" width="32" height="28" alt="" />
  ZipCI
</h1>

<p align="center">
  Self-hosted CI for trusted projects. Run jobs in parallel on your hardware and reuse passing results.
</p>

<p align="center">
  <a href="https://tryzipci.com/">Live Demo</a> &middot;
  <a href="#getting-started">Getting Started</a> &middot;
  <a href="docs/pipelines.md">Pipelines</a> &middot;
  <a href="#run-ci-from-an-agent">Agent Setup</a> &middot;
  <a href="docs/matched.md">Benchmarks</a>
</p>

---

> **Direct runs** use SSH to send work to a Linux worker. A local cache hit skips both SSH and VM startup.
>
> **Shared CI** adds GitHub triggers, a remote CLI and a web console for your team.

## What it looks like

In this [translation example](https://github.com/vtemian/zipci/tree/main/examples/translations), only the Spanish greeting changed. ZipCI reuses the English result and validates the Spanish file. Both files are valid JSON, but the comparison catches a missing `{name}` placeholder.

<p align="center">
  <img src="https://raw.githubusercontent.com/vtemian/zipci/main/.github/console.png" alt="Sample ZipCI run with a cached English check, a passing Spanish check and a failed comparison highlighting the missing {name} in es.json" />
</p>

## Getting Started

### Preview a pipeline

From the root of a trusted Git repository with at least one commit, install the client on macOS or Linux and preview your pipeline offline.

```sh
brew install vtemian/tap/zipci
zipci client onboard --dry-run --json
```

ZipCI checks an existing pipeline, previews a [GitHub Actions conversion](docs/github.md) or suggests a starter. The preview leaves your files untouched.

### Prepare a worker

[Install the same ZipCI version](docs/install.md#ubuntu) on an x86-64 Ubuntu machine with KVM. Run setup once on the worker as your SSH user with sudo access.

```sh
zipci server setup
```

### Verify the connection

Back in your repository, replace `ci` with your worker’s [SSH alias](docs/install.md#client).

```sh
zipci client onboard --host ci --verify
```

Verification runs two sample jobs twice. Expect two executions on the first pass and two local cache hits on the second. Review the pipeline and the exact command ZipCI prints before running your project.

### Share CI with your team

For [shared CI](docs/server.md), start the service as the worker account.

```sh
zipci server start
```

Check its status in a second shell on the worker.

```sh
zipci service status --config /srv/zipci/dashboard/client.toml --json
```

[Connect GitHub from the terminal](docs/client-api.md#connect-github-from-a-terminal) or [add a repository in the console](docs/console.md#add-a-repository). Review the pipeline before approval. Keep credentials in private files on the worker and use a reachable HTTPS endpoint for signed webhooks.

### Run CI from an agent

Install the [ZipCI skill](skills/zipci/SKILL.md) with `zipci client skill --install codex`. Choose `claude` or `agents` for other skill directories. Restart the agent and try “Preview this repository’s pipeline and show me any missing tools.”

For shared runs, [configure the CLI](docs/client-api.md) and choose an approved repository alias. Replace `demo` with that alias, `418` with the ID returned by `start` and `match` with your job name.

```sh
zipci --help --json
zipci service repos --json
zipci start --repo demo --json
zipci status 418 --repo demo --json
zipci logs 418 --repo demo --job match --page --json
zipci wait 418 --repo demo --timeout 120 --json
```

A timeout leaves the run active. Use `zipci stop 418 --repo demo --json` to cancel. See [scripting and exit codes](docs/client-api.md#run-from-a-script) for commit pinning and retries.

## Architecture

```text
zipci/
├── src/              CLI, pipeline planner, cache and Firecracker worker
│   ├── client_api/   Remote service commands and run monitoring
│   └── github/       Webhooks, run queues, checks and HTTP API
├── web/              Console and interactive pipeline demo
├── examples/         Sample pipelines and benchmark workloads
└── skills/zipci/     Instructions for coding agents
```

The client reads committed inputs and schedules independent jobs in parallel. For jobs with [caching](docs/caching.md) enabled, ZipCI checks the command, inputs, runtime and dependency outputs. On a miss, the worker restores a Firecracker microVM from a [snapshot](docs/snapshots.md) and runs the job.

| Task | Guide |
| --- | --- |
| Prepare builds | [Automatic environments](docs/runtime.md) · [Worker pools](docs/workers.md) · [Test sharding](docs/optimization.md) |
| Connect a team | [GitHub triggers](docs/github-integration.md) · [GitHub App checks](docs/github-checks.md) · [Cloudflare Tunnel](docs/cloudflare.md) |
| Inspect runs | [Console](docs/console.md) · [Test results and artifacts](docs/results.md) · [Deployment approvals](docs/deployments.md) |
| Measure cache reuse | [Run a benchmark](docs/benchmarks.md) · [Three-runner comparison](docs/matched.md) · [Compare builds on one worker](docs/lab.md) |

## Tech Stack

| Component | Technology |
| --- | --- |
| CLI and service | Rust, Tokio, Axum |
| Worker | Firecracker, Linux KVM |
| Run history | SQLite |
| Console | HTML, CSS, JavaScript |

## License

[MIT](LICENSE)
