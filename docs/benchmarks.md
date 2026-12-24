# Benchmark a trusted pipeline

See the [three-provider workload, methodology and measurements](matched.md) for a reproducible cold, incremental and warm comparison. To measure a change to ZipCI itself, [compare builds on one worker](lab.md).

Run a five-step cache check on a [prepared KVM worker](snapshots.md). The bundled example uses Git on the host and BusyBox in the guest.

```sh
zipci client benchmark --profile /srv/zipci/bundle/profile.toml --example
```

ZipCI creates four commits in a temporary Git repository, then repeats the last commit. It verifies artifact contents and the exact set of jobs that ran in every trial.

| Phase | Change | Jobs executed | Hits |
| --- | --- | --- | ---: |
| cold | Empty result cache | build, deps, test | 0 |
| change-1 | Edit one source file | build, test | 1 |
| change-2 | Update the lockfile | deps, test | 1 |
| change-3 | Edit an unrelated README | None | 3 |
| warm | Repeat the last commit | None | 3 |

## Measure your own jobs

**This runs real commands, including their side effects.** Review every commit and select a deterministic test target. Avoid publishing or deploying from a benchmark. A configured remote worker needs `--connection NAME --allow-remote` in place of `--profile FILE`. An explicit `--workers FILE` also requires `--allow-remote` because the client sends selected inputs and may incur costs.

```sh
zipci client benchmark --profile /srv/zipci/bundle/profile.toml --target test \
  --rev HEAD~1 --change HEAD --trials 3 --jobs 4 --json > zipci.json
```

The CLI resolves all commits before starting a job. It reads committed blobs without checking anything out. A change to the expanded job graph or test selection fails preflight. Use `--pipeline FILE` to apply one reviewed configuration to every revision. Each trial starts with an empty private result cache, applies each `--change` in order, then repeats the final revision. Omit `--change` for a cold and warm pair. Jobs with caching disabled run again. A fully cacheable warm repeat must execute zero jobs and launch zero VMs.

The client disables shared result caches and strips persistent input-cache paths from a temporary copy of the worker inventory. It removes the private state after each trial. For a local writable root disk, set `TMPDIR` to a trusted directory on the same reflink-capable filesystem as the disk. Cold here means an empty ZipCI cache. The Git objects, snapshot, guest tools and OS page cache may already be present. External services used by jobs may keep their own state.

## Read the report

`--json` includes each successful sample plus the median, minimum and maximum CLI wall time per phase. Job counts in the summary are totals across trials. Review job names, commit IDs, labels and fingerprints before sharing. The report excludes job logs, commands, working paths and file contents.

- `wall_ms` starts just before invoking `zipci client run` and ends when it exits. This includes SSH for a worker inventory. Repository preparation, preflight, hosted queues and push detection are outside that interval.
- `scheduler_ms` measures the scheduler itself. Each executed job has `queue_ms` from completion of its executed ancestors to dispatch, including lookups and waiting for slots. `critical_path_ms` sums execution time along the longest dependency chain. Cache hits add no execution time.
- `local_cpu_ms` includes the CLI and its waited descendants on the client machine. `input_bytes` and `output_bytes` count file payloads, excluding framing, logs and network overhead.
- `executor_calls` counts dispatches. Each runs one job or one batch. `batches` counts dispatches that ran multiple jobs in one guest. For example, six jobs in two groups of three produce six executions, two executor calls and two batches. Counts in the summary add up across trials.
- Jobs in a batch share `batch_id`, `batch_size` and `batch_elapsed_ms`. Count the elapsed time once per batch. Member `elapsed_ms` measures the job inside the guest. Its `start_ms` is an estimate based on batch dispatch and the durations of earlier members. The shared VM setup and transfers contribute to the batch duration.
- `vm_launches` counts local Firecracker starts including retries. `vm_setup_ms` sums setup time through the vsock handshake for each dispatch. Parallel starts overlap. Worker inventories return `null` for those metrics when work executes remotely. Zero executed jobs means zero VM launches.
- For an estimate, supply `--hardware '4 vCPU, 8 GiB' --hourly-usd 0.20 --utilization 0.65`. The sample estimate is wall hours × your total hourly rate ÷ utilization fraction. This assumes the whole pool is reserved for the run and excludes charges you omit from the rate.

## Compare GitHub Actions and RWX offline

Use the [matched Python suites](../examples/matched/) with the same test selection, commits, pinned runtime and cache scopes across providers. On ZipCI, add `--pipeline examples/matched/zipci.toml --toolchain examples/matched/toolchain.json --hardware 'worker description'` to the measurement command and omit `--target test`. Use the [collector](../examples/matched/collect.py) to verify downloaded output artifacts and normalize each provider’s evidence.

```sh
zipci client benchmark --from zipci.json --compare github-actions.json --compare rwx.json --json
```

This command reads local files. It never submits jobs or uploads source. You can compare either provider alone. The following abbreviated schema shows one sample. Supply every trial and phase, including warm, with a unique run ID per provider.

```json
{
  "version": 1,
  "provider": "github-actions",
  "hardware": "operator-recorded runner spec",
  "workload_sha256": "<reviewed expanded pipeline hash>",
  "toolchain_sha256": "<SHA-256 of the toolchain file>",
  "samples": [
    {
      "trial": 1,
      "phase": "cold",
      "commit": "<full Git commit ID>",
      "wall_ms": 1234,
      "passed": true,
      "output_sha256": "<aggregate artifact hash>",
      "run_id": "<provider run ID>"
    }
  ]
}
```

The importer checks successful, positive-duration runs, trial and phase coverage, commit IDs, toolchain and workload fingerprints, and matching artifact hashes. `output_sha256` hashes compact JSON mapping every job name to its artifact tree digest in sorted key order. An empty artifact alone cannot establish equal test coverage. Emit a deterministic test manifest or checksum and confirm the same tests ran. The operator supplies timing and hardware evidence. ZipCI does not authenticate provider records or attest the installed toolchain.

`provider_over_zipci` divides the provider median wall time by ZipCI’s median for that phase. Keep different timing boundaries, runner resources, cache conditions and Docker layer workloads separate. Warm hits measure avoided work. Use cold samples to evaluate execution speed.

## Legacy Python driver

Run the examples from the ZipCI checkout with `zipci` on your `PATH` and a [prepared snapshot](snapshots.md). The minimal BusyBox image supports the bundled `zipci.toml` example. The Python benchmark in the measurements section needs a separate profile with Git and Python 3.11+ in the guest.

On a KVM worker, pick two reviewed commits and a profile that already contains the required tools. [The benchmark driver](../scripts/benchmark.py) requires Python 3.11+ on the host. **It executes real jobs**, including any job with side effects. Select a deterministic test target when your workflow also deploys or publishes.

```sh
profile=/srv/zipci/bundle/profile.toml
python3 scripts/benchmark.py --profile "$profile" --jobs 4 \
  --rev HEAD~1 --repeats 3 --change HEAD
```

The driver pins each revision and checks the graph, then runs the baseline once with an empty result cache. It repeats that revision, runs each `--change` in order using the same state and removes the private temporary directory. Jobs with caching disabled still execute. Each JSON sample includes the commit, job count, hits, executions, runner time and wall time through CLI exit. Medians group the samples by phase.

The host already has the Git objects, snapshot and tools. These measurements exclude fetch, scheduling delays before invocation and preflight checks. For a hosted comparison, also measure submission through completion from the same client. Keep test commands, input changes and cache state aligned. Record runner resources, check the test counts and report startup separately from execution.

[The example pipeline](../examples/benchmark.toml) runs the same test command as the `benchmark-tests` job in [GitHub Actions](../.github/workflows/test.yml). It needs Git and Python 3.11+ inside the guest, plus an executable temporary directory. Run it from this checkout with `python3 scripts/benchmark.py --profile "$profile" --pipeline examples/benchmark.toml`. A fixed `--pipeline` overrides the tracked workflow for every revision. A full checkout on Actions and a selected workspace in ZipCI have different setup costs.

## Example measurements

On 2026-12-15, we ran `python3 tests/test_benchmark.py` at [2c35e6a](https://github.com/vtemian/zipci/commit/2c35e6a3c7fbe72e3e9c1f75491c2800313f60a8) three times on each setup. These three short tests exercise the benchmark driver, including failure handling. They measure a workload where setup time matters.

| Measurement in seconds | First | Second | Third | Median |
| --- | ---: | ---: | ---: | ---: |
| GitHub Actions job, created to completed | 12 | 9 | 8 | 9 |
| GitHub Actions Python step | 2 | 1 | 1 | 1 |
| ZipCI remote command including SSH, preflight, one fresh run and one cached repeat | 4.33 | 4.05 | 3.77 | 4.05 |
| ZipCI fresh result cache, CLI only | 2.72 | 2.66 | 2.41 | 2.66 |

The self-hosted worker already had the Git objects, a sealed Firecracker snapshot and Python 3.11.2. The public Actions job used `ubuntu-24.04` and checked out the repository each time. The remote command used a worker with four CPU cores of quota and a private temporary result cache. The SSH times include startup and cleanup. The CLI times exclude setup and removal of the temporary cache. The median for just the cached CLI repeat was 5.82 ms. Hardware, checkout strategy and timing boundaries differ. The measurements exclude push detection on ZipCI. This comparison does not predict full-build throughput.

See the [first](https://github.com/vtemian/zipci/actions/runs/49607106210/job/152765959696), [second](https://github.com/vtemian/zipci/actions/runs/49607106210/job/152767402044) and [third](https://github.com/vtemian/zipci/actions/runs/49607106210/job/152767891158) Actions jobs. To repeat the worker samples, set `profile` to the prepared Python profile and run this command three times with the benchmark files at the measured revision.

```sh
python3 scripts/benchmark.py --profile "$profile" --pipeline examples/benchmark.toml \
  --rev 2c35e6a3c7fbe72e3e9c1f75491c2800313f60a8 --repeats 1
```

[Back to ZipCI](../README.md)
