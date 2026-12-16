# ZipCI

ZipCI is a self-hosted CI runner written in Rust. Jobs run in parallel as their dependencies finish. Each cache miss restores a fresh Firecracker microVM. **A cache hit skips SSH and VM startup.**

## Client · macOS or Linux

Use a Git repository with a commit and an SSH alias for a [provisioned worker](docs/install.md#server). On Ubuntu you can also [install from apt](docs/install.md#install).

```sh
brew install vtemian/tap/zipci
zipci doctor --json
zipci setup-client --host ci --json
zipci init
zipci plan --connection default --pipeline zipci.toml
zipci run --connection default --pipeline zipci.toml --json
```

Repeat the last command to see two hits and zero executions. To try it offline, run `zipci init` and `zipci check --pipeline zipci.toml` before connecting.

## Server · x86-64 Linux with KVM

[Set up the worker once](docs/install.md#server) using the same ZipCI version. Start with `zipci doctor --server --json` as the dedicated worker user. Use **trusted jobs only** and separate caches for each trust level.

[Install and automate](docs/install.md) · [Pipelines](docs/pipelines.md) · [Caching](docs/caching.md) · [Workers](docs/workers.md) · [GitHub Actions migration](docs/github.md) · [Benchmarks](docs/benchmarks.md) · [MIT](LICENSE)
