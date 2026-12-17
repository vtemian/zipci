# Balance test shards

Use [automatic shard selection](shard-capacity.md) to weigh available slots and measured setup cost. To select a fixed maximum yourself, follow the steps below.

Run the [individual tests](pipelines.md#cache-individual-tests) once to learn
their timings. Preview how ZipCI would group them on the same connection. Replace `NAME` with the connection returned by onboarding.

```sh
zipci client optimize --connection NAME --target unit --shards 4 --json
```

To review a concrete candidate, write a new file, then check its graph.

```sh
zipci client optimize --connection NAME --target unit --shards 4 --output candidate.toml
zipci client check --pipeline candidate.toml
zipci client graph --pipeline candidate.toml
zipci client plan --connection NAME --pipeline candidate.toml --json
```

The optimizer reads the tracked pipeline at `HEAD` unless given `--rev` or
`--pipeline`. It runs locally, without executing the workflow or contacting
a worker. Use `--state DIR` instead of `--connection NAME` for local timing
history. Omit `--target` to review all jobs. Only suites declaring `cases` or
`discover` can be sharded. ZipCI keeps the file discovery rule so new
tracked tests participate on the next commit.

## How grouping works

You can also configure a suite directly. This example uses synthetic times.

```toml
[jobs.unit]
cache = true
inputs = ["src", "pyproject.toml"]
command = 'python -m pytest -q -- "$ZIPCI_TEST"'
cases = [
    { name = "parse", test = "tests/parse.py", inputs = ["tests/parse.py"] },
    { name = "write", test = "tests/write.py", inputs = ["tests/write.py"] },
    { name = "read", test = "tests/read.py", inputs = ["tests/read.py"] },
]

[jobs.unit.shards]
count = 2
timings_ms = { parse = 90, write = 50, read = 40 }
```

The longest case goes first. Each subsequent case joins the lightest group.
Here `unit__shard_1` runs `parse` and `unit__shard_2` runs `read` and `write`.
Each group has an estimated cost of 90 ms. These sums guide placement.
Measure the actual job with your workload.

- Request 1–64 groups. ZipCI creates at most one group per case and never
  drops a case. Names break timing ties. With no measurements, it balances
  counts and returns `null` for the duration. Unknown cases use the median
  measured cost of current cases, rounded to the upper middle sample.
- `--timings costs.json` accepts per-case costs in milliseconds, for example
  `{"unit__parse":90,"unit__read":40,"unit__write":50}`. With `--shards`,
  explicit measurements override successful per-case run history, then
  values already saved in the pipeline. Exports freeze these estimates.
  The scheduler reads local timings for priority without changing group
  membership. A grouped run records only group totals. Remove `shards`
  and rerun individual cases to refresh per-case measurements.
- A group shares one VM, workspace, timeout and cache entry. Each member
  runs in its own shell with its selector in `ZIPCI_TEST`. A failing member
  fails the group even if later members pass. Keep cases independent.
  Reuse is finer with individual cases, especially when only one test changes.
- A consumer with `needs = ["unit"]` waits for every group. Review explicit
  artifact paths before adopting the candidate. A grouped output is now
  under `$ZIPCI_DEPS/unit__shard_1/parse/`, for example. Group numbers can
  change with new tests or revised estimates. ZipCI blocks grouping when it
  detects a literal reference to a disappearing member. Review dynamic paths,
  existing shard references and the timeout yourself.

## Review inferred inputs and dependencies

`zipci client optimize --json` reports tracked literal paths and common
Rust, JavaScript, Python and Go project files. It also suggests missing
`needs` edges for literal `$ZIPCI_DEPS/build/...` references to known jobs.
These are static hints. They can miss computed paths and include words from
quoted text. Review fixtures, generated files and monorepo boundaries.

`--apply-hints` only adds missing paths and edges to the proposed pipeline.
It never narrows `inputs = ["."]` or enables caching. An invalid graph, a
cycle or a missing selected file stops publication. `--output` creates a
fresh TOML file, preserving pipeline settings but losing comments. Existing
files are never replaced. `--dry-run` always leaves the filesystem untouched.
