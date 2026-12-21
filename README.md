# ZipCI

Self-hosted CI for trusted projects on bare metal. Run independent jobs in parallel, restore a fresh Firecracker microVM on a cache miss and skip SSH and VM startup on a local hit.

## Operate CI through an agent

The [ZipCI skill](skills/zipci/SKILL.md) covers setup, pipeline edits, GitHub webhooks and run management. Use a matching [development build](docs/install.md#development-build) on client and worker for these controls. Build from this checkout with Rust 1.85+ and install the skill for your agent.

```sh
cargo build --release --locked
target/release/zipci client skill --install codex
```

Choose `claude` or `agents` for other skill directories. Restart the agent or give it the skill directly. Try these requests.

- “Preview ZipCI for this repository. Show the jobs, dependencies, required tools and blockers. Keep my existing checks.”
- “Verify the worker on SSH alias ci, plan the test job at this commit and run it if the tools match.”
- “Check our [GitHub listener](docs/github-integration.md) on connection team using /etc/zipci/app.toml. Diagnose run 42 and show which jobs need a retry.”

Agents can work offline through pipeline validation. Running jobs needs a trusted worker. Registering a webhook needs a reachable HTTPS endpoint and repository permissions. Keep credentials in private files on the worker.

## Worker

[Install ZipCI](docs/install.md#ubuntu) on an x86-64 Ubuntu machine with KVM. Run once from your SSH account with sudo access.

```sh
zipci server setup
```

## Run the CI service

With this development build, start the [server](docs/server.md) as the worker account.

```sh
zipci server start
```

Open the [console](docs/console.md) on the worker’s loopback port 8080, sign in with the private owner token and add a trusted repository. Review the pipeline and connect the GitHub webhook. A status link opens the exact run, where you can follow job logs, inspect tests, download artifacts and retry failures.

Already using Cloudflare? [Publish a read-only viewer through Tunnel](docs/cloudflare.md) with GitHub sign-in and optional Cloudflare Access. Use `zipci server cloudflare plan --config /etc/zipci/viewer.toml` to preview viewer and public app routes.

The [remote CLI](docs/client-api.md) also supports `zipci runs`, `zipci logs 418 --job django --follow`, `zipci rerun 418 --failed` and `zipci cancel 418`. Configure [GitHub App checks](docs/github-checks.md) or [deployment approvals](docs/deployments.md) when needed.

## Client

Run from a Git repository on macOS or Linux. Replace `ci` with your worker’s SSH alias.

```sh
brew install vtemian/tap/zipci
zipci client onboard --host ci --verify
```

ZipCI checks your pipeline, converts a GitHub Actions workflow or creates a starter. It runs two sample jobs twice to verify cache reuse. Review the proposed command before running project code.

**On main** · The 0.2.0 development build adds [automatic environments](docs/runtime.md), [test sharding](docs/optimization.md), [GitHub triggers](docs/github-integration.md) and a [three-runner benchmark](docs/matched.md). The published packages are 0.1.2.

[Installation](docs/install.md) · [Pipelines](docs/pipelines.md) · [Caching](docs/caching.md) · [Workers](docs/workers.md) · [GitHub Actions](docs/github.md) · [Benchmarks](docs/benchmarks.md) · [MIT](LICENSE)
