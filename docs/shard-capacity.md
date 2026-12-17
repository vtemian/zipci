# Choose a shard count for your worker

Run a [suite with individual cases](optimization.md) once to measure case
times. Then preview a split for one suite. This example assumes eight
available slots and 300 ms of shared setup per shard.

```sh
zipci client optimize --connection NAME --target unit --shards auto --jobs 8 --setup-ms 300 --json
```

Add `--output candidate.toml` to save a new pipeline for review. Then use
the same file for planning and execution.

```sh
zipci client plan --connection NAME --pipeline candidate.toml --jobs 8 --json
zipci client run --connection NAME --pipeline candidate.toml --jobs 8
```

The candidate pins an explicit count and measured case costs. Changes to
local history or worker capacity cannot silently regroup a given revision.
File discovery still runs at the requested Git revision. Repeat optimization
when the workload or worker changes. Use `--shards 4` for a fixed count.

## What to measure

- Set `--jobs` to the usable slot budget (1–64). Each shard consumes the
  suite's declared `slots`. For a multi-worker pool, account for whether each
  shard fits on a worker.
- Set `--setup-ms` to the cost paid once per shard, such as restoring a VM
  and starting a shared test runner. Use zero if setup is negligible. Leave
  work repeated for each case in the case cost.
- ZipCI checks `--timings` JSON first, local individual-case history second,
  then existing `shards.timings_ms`. Supply case work **excluding** setup in
  JSON or TOML. For example, `{"unit__parse":900,"unit__read":300}` gives
  two case costs in milliseconds. ZipCI subtracts setup from historical
  full-job times, with a 1 ms minimum. At least one measured case is required.
  New cases use the upper median of measured cases.

## How ZipCI decides

ZipCI tries every count that fits in one wave, up to the number of cases.
It balances each partition by longest case first and excludes any partition
whose estimated longest shard exceeds the suite timeout.

The JSON `capacity` section reports the chosen count and `longest_ms`,
including setup. The individual `shards[].estimate_ms` values exclude setup.
Independent jobs contribute their measured duration times their slots to
`parallel_slot_ms`. Prerequisites and downstream jobs cannot overlap the
suite. Independent jobs without history count toward `unmeasured_jobs` and
contribute zero estimated work.

The optimizer compares the longest shard with the time needed to process
all independent work plus the suite and one setup at full capacity. It takes
the larger value, then adds the slot cost of each extra setup divided by
capacity. The smallest `score_ms` wins, with ties favoring fewer shards.
This score helps compare partitions. Actual timing depends on cache hits,
job overlap, hardware and contention. Compare cold runs with identical test
IDs and outcomes before adopting the candidate.

The optimizer accepts local `--pipeline` files and writes candidates up to
8 MiB. Timing JSON is limited to 1 MiB. The default pipeline read directly
from a Git commit has a 1 MiB limit. For a larger generated pipeline, keep
using the explicit `--pipeline` path for planning and execution.
