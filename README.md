# ZipCI

Self-hosted CI for trusted projects on bare metal. Run independent jobs in parallel, restore a fresh Firecracker microVM on a cache miss and skip SSH and VM startup on a local hit.

## Worker

[Install ZipCI](docs/install.md#ubuntu) on an x86-64 Ubuntu machine with KVM. Run once from your SSH account with sudo access.

```sh
zipci server setup
```

## Client

Run from a Git repository on macOS or Linux. Replace `ci` with your worker’s SSH alias.

```sh
brew install vtemian/tap/zipci
zipci client onboard --host ci --verify
```

ZipCI validates an existing pipeline, converts a GitHub Actions workflow or creates a starter. It runs two sample jobs, repeats them from cache and flags missing tools. Review the pipeline before running your project.

## Coding agents

Install the [ZipCI skill](skills/zipci/SKILL.md) with `zipci client skill --install codex` or choose `claude` or `agents`. Ask the agent to convert your test workflow, check the worker and suggest safe cache settings.

[Installation](docs/install.md) · [Pipelines](docs/pipelines.md) · [Caching](docs/caching.md) · [Workers](docs/workers.md) · [GitHub Actions](docs/github.md) · [Benchmarks](docs/benchmarks.md) · [MIT](LICENSE)
