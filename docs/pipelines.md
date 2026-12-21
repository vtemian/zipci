# Pipelines

Commit one of `zipci.toml`, `zipci.yml` or `zipci.yaml` at the repository root. See [the TOML example](../zipci.toml) or try this YAML pipeline.

```yaml
tasks:
  build:
    run: 'cat Cargo.toml > "$ZIPCI_OUT/manifest"'
    inputs: [Cargo.toml]
    cache: true
  verify:
    run: 'test -s "$ZIPCI_DEPS/build/manifest"'
    needs: [build]
    inputs: []
    cache: true
```

TOML uses `[jobs.build]` and `command`. YAML uses `tasks` and `run`. Each job runs under `/bin/sh -ec`. Write regular files to `$ZIPCI_OUT` for consumers to read under `$ZIPCI_DEPS/JOB`. Workspaces are private to each VM.

- `inputs` accepts literal repository-relative files or directories. A directory includes every tracked file below it. Use `["."]` for the full checkout or `[]` for none. YAML defaults to the full checkout. TOML requires an explicit list.
- `cache` defaults to false. Enable it for deterministic jobs. Keep it off for deployments, live checks and other side effects. Include scripts, fixtures, lockfiles and configuration when narrowing inputs.
- `--repo DIR` and `--rev COMMIT` select a repository and revision. Uncommitted edits are excluded. `--pipeline FILE` overrides the workflow with a local TOML or YAML file. `--target JOB` selects the job and its prerequisites. `zipci graph` emits Graphviz DOT.

## Follow job output

A terminal running `zipci client run` receives job output on stderr as the
guest writes it. Set `ZIPCI_LIVE=1` for live output through a pipe, or set
`ZIPCI_LIVE=0` for completion logs. Secret jobs always use protected streaming.
JSON summaries stay on stdout. A cache hit has no new command log.

Matching coordinators, workers and guest snapshots support up to 16 MiB per
live job, including each member of a batch. For larger logs ZipCI reserves
the last 64 KiB for a truncation notice and the final output. That portion
arrives at completion. Use a matching batch helper for extended batch logs.
Older guests and completion logs retain the first 256 KiB. When live output
falls back to a legacy limit, the coordinator warns that the log may be cut
short. Protected jobs require compatible workers and guests.

## Give a trusted job access to secrets

List the environment variable names the job needs. Keep the values outside Git.
A deployment script can read its token from the environment without putting it
in the command line.

```toml
[jobs.deploy]
inputs = ["scripts/deploy.sh"]
secrets = ["DEPLOY_TOKEN"]
command = 'sh scripts/deploy.sh'
```

In YAML, use `secrets: [DEPLOY_TOKEN]` under the task. Leave `cache` off and
omit `batch_group`. Each protected job runs in its own guest. Other jobs can
still use caching and batching.

On the coordinator, set `ZIPCI_SECRETS_DIR` to an absolute directory outside
the checkout and caches. Use an owned private directory (mode 0700) and one
owned private regular file per name (mode 0600 or 0400). For the example,
place the token in `DEPLOY_TOKEN` inside that directory. Links are rejected.
Use dedicated directories for different trust scopes. Any trusted pipeline
given access to the directory can request any key in it.

- Use at most 16 distinct names, each 1–64 uppercase ASCII letters, digits
  or underscores starting with a letter. Runtime and shell settings such as
  `PATH`, `ZIPCI_*` and `LD_*` are reserved.
- Values must be 1–4096 UTF-8 bytes after removal of one final LF or CRLF.
  Tabs and newlines are allowed. Other control characters are rejected.
- Checking and planning validate declarations without reading values. Missing
  or unsafe secrets stop the job before submission. Update the worker and
  rebuild its guest snapshot before enabling this feature. Protected jobs
  refuse incompatible peers.
- Values travel separately from the input manifest over the authenticated
  worker connection and guest socket. Only the job process and its descendants
  receive those variables. ZipCI masks literal matches in command logs and
  rejects artifacts containing a literal match in a path or file. The same
  checks apply to failure diagnostics.

Run only trusted code with credentials, including its dependencies, build
tools and scripts. Literal matching cannot prevent deliberate disclosure or
identify arbitrary transformations such as encoding, splitting a value across
files or printing fragments. Avoid command tracing and passing secrets to
tools as command-line arguments.

## Share deterministic fixtures

Declare a cacheable producer and give consumers a dependency on it.

```toml
[jobs.orders]
inputs = ["scripts/orders.sh"]
cache = true
fixture = { version = "v1", outputs = ["orders.csv"] }
command = 'sh scripts/orders.sh > "$ZIPCI_OUT/orders.csv"'

[jobs.pricing]
inputs = ["scripts/test-pricing.sh"]
needs = ["orders"]
command = 'sh scripts/test-pricing.sh "$ZIPCI_DEPS/orders/orders.csv"'
```

The optional `fixture` table works in TOML and YAML. Its version accepts 1–64 ASCII letters, digits, underscores or hyphens. List the exact regular files relative to `$ZIPCI_OUT`. ZipCI rejects missing or undeclared files before caching a result or accepting a hit. It checks paths and artifact digests. Keep checks for the meaning of the data in the consumer.

Bump the fixture version to regenerate data when the format changes. The producer's cache key also includes its inputs, command and runtime. A consumer depends on the output digest, so identical bytes and modes still allow reuse. Generate only deterministic fixtures and isolate caches by trust scope.

The [shared fixtures example](../examples/shared-fixtures/zipci.toml) generates a CSV once. Pricing and billing then run in parallel, each with a private copy. If the generator reruns and produces identical files, both checks can still hit their caches. When adapting it, list every script and data file the generator reads in its `inputs`.

## Scheduling

`--jobs` sets a slot budget of 1–64, default 2. A job costs one slot unless it sets `slots`. A larger job can take the entire budget. The scheduler prefers higher `priority`, then the longest estimated remaining chain of dependent jobs. It learns durations from successful executions in local state. Unknown durations appear as `estimate_ms: 0` in plans. Scheduling hints leave cache keys unchanged and provide no resource isolation.

### Share a guest across short jobs

Set `batch_group = "unit"` on each compatible job or suite to opt in. This works best for many short tests with overlapping inputs.

```toml
[jobs.parser]
cache = true
batch_group = "unit"
inputs = ["src", "tests/parser.sh"]
command = "sh tests/parser.sh"

[jobs.writer]
cache = true
batch_group = "unit"
inputs = ["src", "tests/writer.sh"]
command = "sh tests/writer.sh"
```

ZipCI checks each cache entry first. With one slot and two misses, this example uses one guest. With two free slots, the jobs run in parallel. Editing only `tests/parser.sh` reruns just the parser. An unchanged replay starts no VM.

For CPU-bound groups, try a snapshot with fewer vCPUs. Several single-slot
jobs can otherwise start more runnable threads than the host can serve.
Pass `--profiles DIR --batch-profile small` to `plan`, `run` or `benchmark`
to select `DIR/small/profile.toml` for jobs with a `batch_group` and no
explicit profile. Other jobs keep their existing profiles. The selection
also applies to a lone miss and to targeted runs, so cache identity stays
consistent as the number of misses changes. Use a snapshot with the same
tools and enough memory, and compare the full workflow and test summaries.
Small guests can slow down individually parallel tests.

- Only cacheable, single-slot jobs with no downstream consumers can share a guest. They must have the same group, dependencies, profile, bundles and input observation mode. Each group uses one slot per active guest.
- ZipCI adapts to remaining misses and the slot budget. It runs up to six jobs in sequence per guest, aiming to keep two waves available for parallel work. It uses local history to avoid grouping more than a minute of estimated work. Oversized input sets fall back to individual launches.
- Each job keeps its own inputs, cache key, time limit, log, outputs and result. A failed command does not invalidate successful siblings. An incomplete guest response fails the batch. ZipCI never retries a partially executed batch on its own. See [benchmark counters](benchmarks.md) to compare physical launches with logical jobs.
- A static x86-64 Linux ZipCI can act as its own guest helper. Other clients run jobs individually unless you pass `--batch-helper FILE` with a trusted, matching static Linux build to `run` or `benchmark`.

**Use only trusted, independent jobs.** The helper creates fresh workspaces, dependency copies, home and temporary directories. The guest filesystem, services and absolute paths remain shared. Jobs must tolerate a private `TMPDIR` and changing paths. Avoid jobs that leave background work, use shared databases or depend on VM state. Budget guest space for the input union, one working copy, the helper, logs and all outputs. The input and output transfers each have a 2 GiB limit for the entire batch. Compare test counts and output digests against individual launches before enabling a group.

## Cache individual tests

Use `cases` for named tests or `discover` for tracked test files. Each member gets a separate cache entry, workspace and result. By default each miss restores a separate VM. Choose cases for expensive, independently runnable tests. When setup dominates, keep related tests in the same file or shard.

```toml
[jobs.unit]
cache = true
inputs = ["src", "tests/__init__.py"]
command = 'python -m unittest "$ZIPCI_TEST"'
cases = [
    { name = "parse", test = "tests.test_parse.Parser.test_empty", inputs = ["tests/test_parse.py"] },
    { name = "write", test = "tests.test_write.Writer.test_new", inputs = ["tests/test_write.py"] },
]

[jobs.verify]
inputs = []
needs = ["unit"]
command = 'echo "Both tests passed"'
```

ZipCI exports the selector as `ZIPCI_TEST`. Quote it as one argument. Use a runner that fails when a selector matches nothing, or verify its output explicitly. ZipCI checks that the command references the variable and relies on its exit status. It cannot infer whether a test framework actually selected a test.

- `zipci check` validates the expanded graph. `--target unit` selects both members. `--target unit__parse` selects one. Each selection includes its prerequisites.
- Shared inputs belong to the suite. Add the test file and any private fixtures to each case. Changing a common module can rerun every member. When two cases read the same test file, editing that file invalidates both. Changing just one selector leaves its sibling eligible for reuse.
- A downstream `needs = ["unit"]` waits for every member. Outputs are available under `$ZIPCI_DEPS/unit__parse` and `$ZIPCI_DEPS/unit__write`. Reports and plans include a `suites` map for expanded jobs.
- Keep case names stable. Explicit identifiers take the form `suite__case`, with at most 64 letters, digits, hyphens or underscores. The limit is 256 job definitions and 4,096 jobs after expansion.

For automatic discovery, this YAML creates one job per tracked file matching the literal suffix anywhere under `tests` at the selected Git revision. The selector is the repository-relative file path, which ZipCI includes in the job's inputs. Generated identifiers include a path hash, so adding a file leaves the other names stable.

```yaml
tasks:
  unit:
    cache: true
    inputs: [src, tests/conftest.py]
    discover: {dir: tests, suffix: ".spec.py"}
    run: 'python -m pytest -q -- "$ZIPCI_TEST"'
```

Use either `cases` or `discover`. Empty suites fail validation. YAML defaults to the full tree, so specify common inputs explicitly. Include all configuration, fixtures and support files needed for representative results. The fixed-selector history comparison script understands explicit cases and rejects dynamic discovery.

### Run a test command once per shard

When interpreter startup or fixture loading dominates, pass a group of selectors to one test runner. For example, split all matching files into two pytest invocations.

```toml
[jobs.unit]
cache = true
inputs = ["src", "tests/conftest.py", "pyproject.toml"]
discover = { dir = "tests", suffix = "_test.py" }
shards = { count = 2, batch = true }
command = 'python -m pytest -q -- "$@"'
```

ZipCI supplies each selector as a separate positional argument in stable case-name order. Use the literal `"$@"` and your runner's end-of-options marker where supported. The command must check every selector and return a failure if any case fails. A batch has one workspace, one `ZIPCI_OUT` and one cache entry. Changing an input reruns its entire shard. A tool may still isolate files internally.

Enable batching only for tests that can share process state. Compare test identities, skips and failures against isolated runs first. Omitting `batch` keeps the default per-case shell, `ZIPCI_TEST` and per-case output directories within each shard. `zipci client optimize --shards N` preserves an explicit batch setting when rebalancing.

## Profiles and pinned files

`--profile FILE` sets the required default snapshot. Add `--profiles DIR` to allow named profiles. A job with `profile = "build"` in TOML or `profile: build` in YAML selects `DIR/build/profile.toml`. Treat the directory as an administrator-controlled allowlist.

For extra data files, use `--bundles DIR` and a job-level `bundles` mapping. Each key names a regular file in that directory. Its value pins the file's raw SHA-256 from `sha256sum`. ZipCI verifies the pin before execution and sends the file to `$ZIPCI_DEPS/.zipci/NAME`. Reserve `observer` for ZipCI. This TOML example expects `DIR/fixture` to contain exactly the three bytes `abc`.

```toml
[jobs.inspect]
inputs = []
command = 'cat "$ZIPCI_DEPS/.zipci/fixture"'
bundles = { fixture = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" }
```

## Plan a run and export artifacts

Inspect the expanded graph offline with `zipci client check --json` or `zipci client graph --json`. Each returns the commit, job count, `graph` keyed by job name and a `suites` map. Add `--target JOB` to see just that job and its prerequisites. Use the same `--rev`, `--pipeline` and `--target` options when planning and running. Omitting `--json` on graph prints DOT.

Install the CLI and [prepare a snapshot](snapshots.md) on your Linux KVM worker. Run these commands from the ZipCI checkout to try the example.

```sh
umask 077
profile=/srv/zipci/bundle/profile.toml
state="$HOME/.cache/zipci-example"
zipci plan --rev HEAD --profile "$profile" --state "$state"
zipci run --rev HEAD --profile "$profile" --state "$state" \
  --jobs 2 --artifacts results --report run.json
```

Use new paths for the artifact directory and JSON report on each run. The report includes the commit, overall verdict, execution and hit counts, elapsed milliseconds and per-job results. Repeat with the same state to reuse successful cacheable jobs.

For SSH use `zipci client plan --connection NAME --json` and `zipci client run --connection NAME --json`. In a completed run report, `executed` counts launched jobs including failures. `hits` counts reused results. `skipped` counts jobs that never started. A failed job with `reason: guest_exit` has an `exit_code`. For `execution_error` inspect private diagnostics. Skipped jobs list unmet dependencies in `waiting_for` or give `fail_fast` when dispatch stopped with their inputs ready. A retry with `--target JOB` includes prerequisites and can reuse cached successes. Check the process exit code even if `passed` is true because exporting artifacts can fail separately.

See [caching](caching.md) to interpret the plan and [SSH workers](workers.md) to run jobs on other hosts.

[Back to ZipCI](../README.md)
