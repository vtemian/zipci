# Caching

ZipCI first checks for a successful result with the same job definition, selected files, runtime and dependency outputs. A hit skips the VM. Set `cache = true` only on deterministic jobs and include all inputs that can affect the result.

For cold runs, the [per-run Git blob cache](blob-cache.md) shares reads of large files between jobs. [Fixture producers](pipelines.md#share-deterministic-fixtures) can generate common data once for several consumers.

## Exclude reviewed files from a job

When a directory contains both production code and tests, a build that never needs
the tests can leave those files out of its workspace. Keep a separate job that
actually runs them.

```toml
[jobs.build]
inputs = ["lib"]
exclude_inputs = ["lib/parser.test.js"]
command = "node lib/build.js"
cache = true

[jobs.test]
inputs = ["lib"]
command = "node --test lib/parser.test.js"
cache = true
```

Each exclusion must name one tracked regular file selected through a directory
or `.`. A missing path, duplicate, direct include conflict or empty result is
an error. New files are included by default. The same paths feed the cache key,
diff, plan and guest checkout. YAML tasks accept the same field.

Check that a clean build produces identical outputs before adopting a narrower
selection. Keep files needed by discovery, generated code and dynamic imports.
Compare a test edit and a production edit with `zipci client diff`.

## Inspect a plan

Run the following commands in a repository with at least two commits. Use the same [snapshot profile](snapshots.md) and state directory as the run you want to inspect.

```sh
profile=/srv/zipci/bundle/profile.toml
state="$HOME/.cache/zipci-example"
zipci diff --base HEAD~1 --rev HEAD
zipci plan --rev HEAD --profile "$profile" --state "$state"
```

`diff` lists added, modified and removed paths, including executable-bit changes. It applies the current pipeline's input selectors to both revisions. Use `plan` to account for commands, runtime policy, dependency outputs and the available cache. Planning reads state without launching VMs, acquiring locks or filling the cache.

| Plan status | Meaning |
| --- | --- |
| `hit` | A verified result exists. `source` identifies `local`, `shared`, `observed` or `observed-content` reuse. |
| `miss` | The final key is known and no reusable result was found. |
| `pending` | ZipCI needs the output digests of the jobs in `waiting_for`. |
| `disabled` | The job runs whenever the scheduler reaches it. |

Compare `tree` for the Merkle root of the selected Git paths, object IDs and executable bits. Compare `recipe` to include job name, command, timeout, dependency names, snapshot fingerprint, runtime policy and any pinned files. The final `key` includes actual upstream artifact digests. If a rebuilt library produces identical files, downstream tests can reuse their previous results.

## Explain a miss

Use the same checkout and local state for both commands, including when a worker runs over SSH.

```sh
zipci client plan --connection default --json
zipci client run --connection default --json
```

Look at `jobs.<name>.cache_explanation` in the plan, run JSON or `--report` file. For example, an edit to a producer can change its output and cause a downstream miss even when the consumer's own files are unchanged.

```json
{"reasons":["upstream_changed"],"upstream":["build"]}
```

| Reason | What to check |
| --- | --- |
| `hit`, `pending`, `disabled` | Check `source`, `waiting_for` or the job's cache setting. |
| `first_run` | No previous successful execution was recorded here for this job. |
| `inputs_changed`, `selection_changed` | Compare selected paths, contents and modes. With unchanged selectors, `changes` lists added, removed and modified paths. Renames appear as removal and addition. |
| `upstream_changed` | The dependency names or artifact digests changed. Check the jobs listed in `upstream`. |
| `runtime_changed`, `command_changed`, `timeout_changed`, `bundles_changed`, `observer_changed` | Compare the snapshot and runtime policy, command, timeout, bundle pins or input observer. |
| `result_missing` | The prior successful key still matches. Check for eviction or a disconnected shared cache. |
| `key_changed`, `history_unavailable` | A key changed for an unclassified reason, or the local comparison record is unreadable. |

A miss can have several reasons. `previous_commit` identifies the last recorded **successful cacheable execution** of this job in the checkout, even across branches. Hits, failed executions and plans never replace it. ZipCI keeps a small atomic record under `--state` in `explain-v1/`, separate from shared cache objects. It stores fingerprints, the commit, timeout and dependency names, without command text or file contents. Reports may contain file names. Protect state and reports within the same trust boundary as the repository.

Diagnostics never determine reuse. A missing comparison record, an unavailable Git base or an unwritable diagnostics directory cannot block execution. `details_limited: true` signals incomplete evidence, for example after a selector change or when the previous commit has been pruned. ZipCI lists up to 16 changed paths per job and tracks individual dependencies for up to 128 inputs from other jobs. A plan or run reads at most eight Git diffs of up to 512 KiB each.

## Compare input sets before rolling out a change

[compare-inputs.py](../scripts/compare-inputs.py) applies two fixed pipeline files to local Git history. Use Python 3.11 or newer. YAML files also require PyYAML. Validate both pipelines with `zipci check` first.

```sh
python3 scripts/compare-inputs.py before.toml after.toml --repo . --rev HEAD --count 100
```

The JSON counts how many first-parent changes touch each job, any job and every job. Use `--prefix test_` to focus on a suite or `--details` to see job names per commit. Renames include both paths. A short history yields fewer comparisons. Each job counts once per change, including jobs with caching disabled.

This read-only projection helps identify broad selectors. It omits command changes, runtime dependencies, observed reads, dependency outputs and cache availability. Validate any narrower selection by running the same tests and checking their IDs, verdicts and artifacts against a complete workspace.

## Optional input observation

Set `auto_inputs = true` with `cache = true` for trusted, deterministic jobs that read a private checkout. By default the Linux runner sends a copy of itself to the guest, so use a guest-compatible static binary and a kernel with inotify. Reserve `$ZIPCI_OUT/.zipci-reads-v1` for the observer.

Use `--observer FILE` with `run` and `plan` to pin a compatible, trusted static ZipCI binary for observation. Use an administrator-owned regular file protected from writes by the worker. Keep the same observer through host upgrades to preserve eligible cached results. Its SHA-256 is part of the cache key. Replacing it invalidates observed jobs, including exact hits for those jobs. Verify compatibility with a fresh run and a same-size input change after upgrading. The [benchmark driver](../scripts/benchmark.py) accepts the same option.

After an exact miss, ZipCI can reuse a previous observation if all selected paths, sizes and executable bits still match and every file observed as opened or accessed has the same Git ID. A same-size edit to an unread file can then skip the job. The observation index stays local. A changed observer binary invalidates its keys.

A job can also declare files whose sizes it never uses without opening them. For example, a test suite might select all JSON fixtures but open only the ones named by the test.

```toml
[jobs.catalog]
command = "node --test tests/catalog.test.mjs"
inputs = ["tests", "fixtures", "src"]
cache = true
auto_inputs = true
content_only = ["fixtures/catalog.json"]
```

With this contract, changing the length of an unopened `fixtures/catalog.json` can produce an `observed-content` hit. Opening that file makes its complete Git blob ID mandatory. Paths, executable bits, other file sizes and all observed reads still have to match. The full key and files sent to the VM stay the same. The `observed_hits` total includes both kinds of observation.

Use the same field on YAML tasks. Each distinct selector must match at least one selected file in each expanded job. A directory covers its descendants, including future files. `.` covers the entire selection. Prefer exact paths. Inotify cannot see a metadata-only lookup such as `stat`. Keep the default size check if a test, dependency or tool can use file sizes without opening the files, including through directory summaries or size-based filtering.

To adopt this on a warm cache, run once on the original revision with the same pinned observer. A verified local exact hit can seed the new local index from its matching strict read record. A read-only `plan` cannot seed it. Without a matching record, expect a miss on the first resize. Verify the behavior with a changed unread file and a changed read file against a fresh state. Removing the option restores strict lookup immediately.

Missing watches, overflow, tracked file writes or a lingering process group prevent new observation records. Exact caching still applies. Avoid observation for jobs that detach processes, inherit input descriptors or depend on untracked state. Validate the optimization against uncached runs before relying on it.

## Sharing trusted results

New cached artifacts with identical content and executable mode share read-only inodes within a store. Use a private POSIX filesystem with hard links and atomic rename. Never edit cached files in place.

Pass `--shared-cache DIR` to `run` and `plan` for an existing trusted mount distinct from `--state`. Use the same worker UID and isolate each repository and trust boundary. Runs publish exact results and copy verified shared hits into local state. Concurrent runs sharing local state coordinate misses without consuming a slot while waiting. Independent workers can still execute the same miss. A malformed record or digest mismatch stops the run. Investigate corruption before reusing the store.

A result becomes reusable only after its job has passed every check: first in the shared cache, then in local state. A job that fails a check leaves nothing behind that a later run could hit. If the local store itself fails after the shared copy is written, the run fails and the checked result stays in the shared cache. When the shared cache already holds the key, the worker compares the recorded digest, file names, sizes and modes, and stops on a conflict. The worker that imports an entry verifies every byte before using it.

For finer control, [cache individual tests](pipelines.md#cache-individual-tests) or [reuse input files on SSH workers](workers.md#reuse-inputs-on-a-worker).

## How reuse is tested

```sh
cargo test --locked --test cache_adversarial
```

The suite drives the real CLI against a fake guest. Unless a scenario tells it to fail, diverge or misreport, its output is a pure function of the command and the bytes it received. Scenarios that expect a pass compare the artifacts with a cold run in an empty state, so a wrong hit shows up as a different artifact. Scenarios about corruption, failures and nondeterministic jobs assert what ran, what failed and what was left in the cache. It runs without KVM.

| Area | Scenarios |
| --- | --- |
| Stale inputs | Edits, reverts, renames, mode changes, excluded files, uncommitted worktree changes, changed commands and timeouts |
| Runner | A changed snapshot, disk policy, named profile or observer |
| Upstream | Changed artifact bytes or modes reach dependants, identical bytes stop the rebuild, two upstream results swap, a prerequisite with caching disabled |
| Observation | Missing, partial and malformed read markers, markers outside the selection, traces that point at another result |
| Stored results | Flipped, truncated, replaced, linked and missing files and records, locally and in a shared cache, alone or among many ready results |
| Concurrency | Several writers on one state and on a shared cache, a writer killed midway, a waiter taking over its lock, divergent outputs |
| Failures | Disconnects before and after submission, timeouts, partial outputs of a failed job, retries until a pass |
| Histories | Seeded random sequences of edits and reverts across a graph |

Two things are outside what it proves. Files under `--state` are inside the trust boundary: a trace whose list of reads was edited by hand, or a complete entry copied under another key, is trusted. Batch groups, worker pools, source disks, bundles, secrets and GitHub rerun records have their own tests and are not part of these scenarios.

[Back to ZipCI](../README.md)
