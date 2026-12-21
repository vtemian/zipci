# Distribute jobs over SSH

The coordinator reads Git, resolves the graph, checks the cache, schedules misses and stores verified outputs. Each miss opens one SSH session, checks the worker's snapshot identity and streams the selected files to Firecracker. A warm run needs no worker connections. The coordinator can run on macOS or Linux. Install the CLI with `cargo install --locked --path .` from the ZipCI checkout. Workers require Linux KVM, a compatible snapshot and the same ZipCI release.

1. Provision the [snapshot](snapshots.md) on each compatible host. Use a dedicated, unprivileged worker account with KVM access. Verify the sealed files and protect them against replacement. Copy the trusted profile manifest to the coordinator. It only needs the manifest for remote jobs.
2. Configure SSH aliases, identities and known host keys on the coordinator. Use simple aliases such as `ci-east`, with the username in SSH config. Verify batch access before submitting work. Keep the worker inventory and SSH configuration under operator control, outside the checkout.
3. Save a private TOML inventory, for example `/etc/zipci/workers.toml`.

```toml
[[workers]]
name = "east"
host = "ci-east"
program = "/usr/local/bin/zipci"
profile = "/srv/zipci/base/profile.toml"
slots = 4

[[workers]]
name = "west"
host = "ci-west"
program = "/usr/local/bin/zipci"
profile = "/srv/zipci/base/profile.toml"
slots = 4
```

```sh
umask 077
zipci run --workers /etc/zipci/workers.toml \
  --profile /etc/zipci/base/profile.toml \
  --state "$HOME/.cache/zipci/example" --report first.json
```

Run a disposable end-to-end check with `python3 scripts/worker-smoke.py --workers /etc/zipci/workers.toml --profile /etc/zipci/base/profile.toml`. It discovers two test files, checks artifact transfer to a dependent job, verifies a warm replay and edits a single file. The guest needs `cat` and `sort`.

With a pool, the default global budget is the sum of worker slots up to 64. Use `--jobs` to cap it. Each job must fit a single worker. Reservations last through output receipt and cache publication. A worker name appears on executed and failed jobs in the report. The reserved host `local` invokes the given worker program directly on the coordinator, still using Firecracker. Omit `--workers` for the in-process executor. The [benchmark tool](../scripts/benchmark.py) accepts `--workers` and defaults to two slots unless you pass `--jobs`.

For named snapshots, supply `--profiles DIR` on the coordinator and `profiles = "/srv/zipci/profiles"` on each eligible worker. Each configured directory must contain the same named manifests. A worker without `profiles` only receives default-profile jobs. With `auto_inputs`, use `--observer FILE` to provide a pinned Linux guest executable when the coordinator binary is incompatible. The coordinator also supplies pinned bundles. Writable disks require worker scratch space on the same reflink-capable filesystem.

**Trust boundary.** Only use workers trusted with all selected source, artifacts and results. SSH uses strict host-key checking, batch mode and no forwarding. ZipCI checks the declared snapshot fingerprint and disk/network policy before transmitting the command or source. Provisioning must verify actual image bytes. Program and profile paths must be simple absolute paths without spaces or shell syntax. The worker command uses binary standard input and output, so keep login banners and wrapper diagnostics off standard output.

A failed connection, mismatched profile or truncated transfer fails the job. The coordinator never resubmits an uncertain execution. Inspect a disconnected worker before rerunning side effects. Keep host-level limits on each worker. Slot budgets apply per coordinator invocation and cannot prevent oversubscription across separate invocations. Each miss pays for a fresh SSH session and file transfer. Benchmark your actual network and test durations before distributing small jobs.

## CPU quotas on Linux

When a worker can run on more CPUs than its cgroup quota allows continuously,
parallel VMs can exhaust the quota early and stall together. Try
`ZIPCI_CPU_AFFINITY=quota` in the worker's environment. For local execution,
set it on `zipci run`. For SSH, set it in the remote `zipci worker`
environment. The GitHub service clears this variable when starting a run.

ZipCI narrows its existing CPU mask to Rust's available parallelism estimate,
preferring one hardware thread per core when Linux exposes the topology.
The default keeps the inherited mask. The setting leaves quotas and job slots
unchanged. Benchmark the full workflow on your host, especially if other
workers share the same CPUs or the quota permits useful short bursts.

## Reuse inputs on a worker

For a high-latency link or large shared files, add this optional entry to each applicable `[[workers]]` block.

```toml
input_cache = "/var/lib/zipci/example/inputs"
```

Create the directory on the worker first, owned by its service account with mode `0700`. Use a separate directory for each repository and trust boundary. The directory retains private source, dependency artifacts, observers and bundles by content hash. Protect the parent directories and monitor disk usage. There is no automatic eviction. Remove obsolete entries only while that worker is idle.

On a result miss, the coordinator hashes the input files and sends a manifest. The worker requests missing SHA-256 blobs and verifies bytes before passing the files to the guest. Different jobs can reuse identical content, including a common file with different executable permissions. A corrupt blob fails the run. The job still runs in a fresh VM even if all its input files are present. A result hit bypasses this exchange entirely.

This option trades local hashing and temporary disk space for lower network traffic. Budget for the full input set in temporary storage on the coordinator and worker. The default streams files without retaining them on the worker. Compare the two modes with fresh result caches and inspect the transfer byte counts in the run log.

See [profiles and pinned files](pipelines.md#profiles-and-pinned-files) and [sharing trusted results](caching.md#sharing-trusted-results).

[Back to ZipCI](../README.md)
