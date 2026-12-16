# ZipCI

ZipCI is a self-hosted CI runner written in Rust. Independent jobs run in parallel, each in a fresh microVM restored from a Firecracker snapshot. **Cache hits skip VM startup entirely.**

## Try it without KVM

Use Git and stable Rust on macOS or Linux to validate the [example pipeline](zipci.toml) and print its dependency graph.

```sh
git clone https://github.com/vtemian/zipci.git
cd zipci
cargo run --locked -- check
cargo run --locked -- graph
```

## Run the example

[Set up a Linux KVM worker](docs/snapshots.md), then run this from the checkout. Use **trusted commits only** and a private cache per repository and trust level.

```sh
umask 077
zipci run --profile /srv/zipci/bundle/profile.toml --state "$HOME/.cache/zipci-example"
```

Repeat on the same commit to see two cache hits and zero VM launches.

[Pipelines](docs/pipelines.md) · [Caching](docs/caching.md) · [SSH workers](docs/workers.md) · [GitHub Actions migration](docs/github.md) · [Benchmarks](docs/benchmarks.md) · [MIT license](LICENSE)
