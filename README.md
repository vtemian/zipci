# ZipCI

Self-hosted CI for trusted projects on bare metal. Run independent jobs in parallel, restore a fresh Firecracker microVM on a cache miss and skip SSH and VM startup on a local hit.

## Operate CI through an agent

An agent can start a build, check individual jobs, read logs and stop a run from a terminal. Use matching [development builds](docs/install.md#development-build) on the client and worker for these controls. After [configuring the CLI](docs/client-api.md), select the approved repository alias and keep the returned run ID.

```sh
zipci --help --json
zipci service repos --json
zipci start --repo demo --json
zipci status 418 --repo demo --json
zipci logs 418 --repo demo --job unit --page --json
zipci wait 418 --repo demo --timeout 120 --json
```

Replace `418` with the ID from `start`. Use `zipci stop 418 --repo demo --json` to cancel. A timeout stops waiting without cancelling the run. [Run from a script](docs/client-api.md#run-from-a-script) covers commit pinning, exit codes and retries.

Install the [ZipCI skill](skills/zipci/SKILL.md) with `zipci client skill --install codex` to give your agent setup and recovery instructions.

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

Start the [server](docs/server.md) as the worker account.

```sh
zipci server start
```

In another worker shell, check the service and [connect GitHub from the terminal](docs/client-api.md#connect-github-from-a-terminal).

```sh
client=/srv/zipci/dashboard/client.toml
zipci service status --config "$client" --json
zipci service repos --config "$client" --json
zipci service --help
```

Preview the pipeline and approve its exact digest before registering a signed webhook. Use `zipci show`, `zipci logs`, `zipci results` and `zipci artifact` to investigate runs. The [console](docs/console.md) is optional.

Already using Cloudflare? [Connect a shared tunnel or create one](docs/cloudflare.md#connect-an-existing-tunnel) with `zipci server cloudflare setup`. Add `--dry-run` to preview viewer routes, DNS and optional Access before applying changes.

The [remote CLI](docs/client-api.md) also supports `zipci runs`, `zipci logs 418 --job django --follow`, `zipci rerun 418 --failed` and `zipci cancel 418`. Configure [GitHub App checks](docs/github-checks.md) or [deployment approvals](docs/deployments.md) when needed.

## Client

Run from a Git repository on macOS or Linux. Replace `ci` with your worker’s SSH alias.

```sh
brew install vtemian/tap/zipci
zipci client onboard --host ci --verify
```

ZipCI checks your pipeline, converts a GitHub Actions workflow or creates a starter. It runs two sample jobs twice to verify cache reuse. Review the proposed command before running project code.

ZipCI 0.2.0 includes [automatic environments](docs/runtime.md), [test sharding](docs/optimization.md), [GitHub triggers](docs/github-integration.md) and a [three-runner benchmark](docs/matched.md).

[Installation](docs/install.md) · [Pipelines](docs/pipelines.md) · [Caching](docs/caching.md) · [Workers](docs/workers.md) · [GitHub Actions](docs/github.md) · [Benchmarks](docs/benchmarks.md) · [MIT](LICENSE)
