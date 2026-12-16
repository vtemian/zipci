# Benchmark your pipeline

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
