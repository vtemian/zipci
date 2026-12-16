# ZipCI

ZipCI is a self-hosted CI runner written in Rust. Independent jobs run in parallel. Each cache miss restores a fresh Firecracker microVM. **Cache hits skip SSH and VM startup.**

## Worker

[Install ZipCI](docs/install.md#install) on an x86-64 Ubuntu host with KVM and existing SSH access. Run once from your SSH account with sudo access.

```sh
zipci server setup
```

## Client

[Give your agent the ZipCI skill](skills/zipci/SKILL.md) to convert GitHub Actions and check the pipeline. Builds from source also support [one-command onboarding](docs/github.md#convert-in-place).

For a smoke test, start in a Git repository with a commit and no pipeline. Replace `ci` with your worker’s SSH alias.

```sh
brew install vtemian/tap/zipci
zipci client setup --host ci
zipci client init
zipci client run --connection default --pipeline zipci.toml
```

Run the last command again for two cache hits. Use **trusted jobs only**.

[Ubuntu packages and setup](docs/install.md) · [Pipelines](docs/pipelines.md) · [Caching](docs/caching.md) · [Workers](docs/workers.md) · [GitHub Actions migration](docs/github.md) · [Benchmarks](docs/benchmarks.md) · [MIT](LICENSE)
