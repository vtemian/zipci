# ZipCI

ZipCI runs reviewed Git commits on self-hosted Linux KVM workers. Each uncached task starts from a Firecracker snapshot and receives selected Git files and dependency artifacts over vsock. A cache hit skips the VM entirely.

## Quickstart

Install Rust stable and Git. From this checkout, validate the example without KVM.

```sh
cargo test --locked
cargo install --locked --path .
zipci check
zipci graph
```

On a compatible worker, use a [sealed snapshot](#snapshot-recipe-2026-12-15) and a private state directory for this repository and trust level.

```sh
umask 077
profile=/srv/zipci/bundle/profile.toml
state="$HOME/.cache/zipci-example"
zipci plan --rev HEAD --profile "$profile" --state "$state"
zipci run --rev HEAD --profile "$profile" --state "$state" \
  --jobs 2 --artifacts results --report run.json
```

Use new paths for the artifact directory and JSON report on each run. The report includes the commit, overall verdict, execution and hit counts, elapsed milliseconds and per-job results. Repeat with the same state to reuse successful cacheable jobs.

### Benchmark your pipeline

On a KVM worker, pick two reviewed commits and a profile that already contains the required tools. [The benchmark driver](scripts/benchmark.py) requires Python 3.11+ on the host. **It executes real jobs**, including any job with side effects. Select a deterministic test target when your workflow also deploys or publishes.

```sh
python3 scripts/benchmark.py --profile "$profile" --jobs 4 \
  --rev HEAD~1 --repeats 3 --change HEAD
```

The driver pins each revision and checks the graph, then runs the baseline once with an empty result cache. It repeats that revision, runs each `--change` in order using the same state and removes the private temporary directory. Jobs with caching disabled still execute. Each JSON sample includes the commit, job count, hits, executions, runner time and wall time through CLI exit. Medians group the samples by phase.

The host already has the Git objects, snapshot and tools. These measurements exclude fetch, scheduling delays before invocation and preflight checks. For a hosted comparison, also measure submission through completion from the same client. Keep test commands, input changes and cache state aligned. Record runner resources, check the test counts and report startup separately from execution.

[The example pipeline](examples/benchmark.toml) runs the same test command as the `benchmark-tests` job in [GitHub Actions](.github/workflows/test.yml). It needs Git and Python 3.11+ inside the guest, plus an executable temporary directory. Run it from this checkout with `python3 scripts/benchmark.py --profile "$profile" --pipeline examples/benchmark.toml`. A fixed `--pipeline` overrides the tracked workflow for every revision. A full checkout on Actions and a selected workspace in ZipCI have different setup costs.

### Example measurements

On 2026-12-15, we ran `python3 tests/test_benchmark.py` at [2c35e6a](https://github.com/vtemian/zipci/commit/2c35e6a3c7fbe72e3e9c1f75491c2800313f60a8) three times on each setup. These three short tests exercise the benchmark driver, including failure handling. They measure a workload where setup time matters.

| Measurement in seconds | First | Second | Third | Median |
| --- | ---: | ---: | ---: | ---: |
| GitHub Actions job, created to completed | 12 | 9 | 8 | 9 |
| GitHub Actions Python step | 2 | 1 | 1 | 1 |
| ZipCI remote command including SSH, preflight, one fresh run and one cached repeat | 4.33 | 4.05 | 3.77 | 4.05 |
| ZipCI fresh result cache, CLI only | 2.72 | 2.66 | 2.41 | 2.66 |

The self-hosted worker already had the Git objects, a sealed Firecracker snapshot and Python 3.11.2. The public Actions job used `ubuntu-24.04` and checked out the repository each time. The remote command used a worker with four CPU cores of quota and a private temporary result cache. The SSH times include startup and cleanup. The CLI times exclude setup and removal of the temporary cache. The median for just the cached CLI repeat was 5.82 ms. Hardware, checkout strategy and timing boundaries differ. The measurements exclude push detection on ZipCI. This comparison does not predict full-build throughput.

See the [first](https://github.com/vtemian/zipci/actions/runs/49607106210/job/152765959696), [second](https://github.com/vtemian/zipci/actions/runs/49607106210/job/152767402044) and [third](https://github.com/vtemian/zipci/actions/runs/49607106210/job/152767891158) Actions jobs. To repeat the worker samples, run the following command three times on a prepared worker with the benchmark files at the measured revision.

```sh
python3 scripts/benchmark.py --profile "$profile" --pipeline examples/benchmark.toml \
  --rev 2c35e6a3c7fbe72e3e9c1f75491c2800313f60a8 --repeats 1
```

## Define a pipeline

Commit one of `zipci.toml`, `zipci.yml` or `zipci.yaml` at the repository root. See [the TOML example](zipci.toml) or try this YAML pipeline.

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

### Scheduling

`--jobs` sets a slot budget of 1–64, default 2. A job costs one slot unless it sets `slots`. A larger job can take the entire budget. The scheduler prefers higher `priority`, then the longest estimated remaining chain of dependent jobs. It learns durations from successful executions in local state. Unknown durations appear as `estimate_ms: 0` in plans. Scheduling hints leave cache keys unchanged and provide no resource isolation.

### Profiles and pinned files

`--profile FILE` sets the required default snapshot. Add `--profiles DIR` to allow named profiles. A job with `profile = "build"` in TOML or `profile: build` in YAML selects `DIR/build/profile.toml`. Treat the directory as an administrator-controlled allowlist.

For extra data files, use `--bundles DIR` and a job-level `bundles` mapping. Each key names a regular file in that directory. Its value pins the file's raw SHA-256 from `sha256sum`. ZipCI verifies the pin before execution and sends the file to `$ZIPCI_DEPS/.zipci/NAME`. Reserve `observer` for ZipCI. This TOML example expects `DIR/fixture` to contain exactly the three bytes `abc`.

```toml
[jobs.inspect]
inputs = []
command = 'cat "$ZIPCI_DEPS/.zipci/fixture"'
bundles = { fixture = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" }
```

## Understand partial caching

```sh
zipci diff --base HEAD~1 --rev HEAD
zipci plan --rev HEAD --profile "$profile" --state "$state"
```

`diff` lists added, modified and removed paths, including executable-bit changes. It applies the current pipeline's input selectors to both revisions. Use `plan` to account for commands, runtime policy, dependency outputs and the available cache. Planning reads state without launching VMs, acquiring locks or filling the cache.

| Plan status | Meaning |
| --- | --- |
| `hit` | A verified result exists. `source` identifies `local`, `shared` or `observed` reuse. |
| `miss` | The final key is known and no reusable result was found. |
| `pending` | ZipCI needs the output digests of the jobs in `waiting_for`. |
| `disabled` | The job runs whenever the scheduler reaches it. |

Compare `tree` for the Merkle root of the selected Git paths, object IDs and executable bits. Compare `recipe` to include job name, command, timeout, dependency names, snapshot fingerprint, runtime policy and any pinned files. The final `key` includes actual upstream artifact digests. If a rebuilt library produces identical files, downstream tests can reuse their previous results.

### Compare input sets before rolling out a change

[compare-inputs.py](scripts/compare-inputs.py) applies two fixed pipeline files to local Git history. Use Python 3.11 or newer. YAML files also require PyYAML. Validate both pipelines with `zipci check` first.

```sh
python3 scripts/compare-inputs.py before.toml after.toml --repo . --rev HEAD --count 100
```

The JSON counts how many first-parent changes touch each job, any job and every job. Use `--prefix test_` to focus on a suite or `--details` to see job names per commit. Renames include both paths. A short history yields fewer comparisons. Each job counts once per change, including jobs with caching disabled.

This read-only projection helps identify broad selectors. It omits command changes, runtime dependencies, observed reads, dependency outputs and cache availability. Validate any narrower selection by running the same tests and checking their IDs, verdicts and artifacts against a complete workspace.

### Optional input observation

Set `auto_inputs = true` with `cache = true` for trusted, deterministic jobs that read a private checkout. By default the Linux runner sends a copy of itself to the guest, so use a guest-compatible static binary and a kernel with inotify. Reserve `$ZIPCI_OUT/.zipci-reads-v1` for the observer.

Use `--observer FILE` with `run` and `plan` to pin a compatible, trusted static ZipCI binary for observation. Use an administrator-owned regular file protected from writes by the worker. Keep the same observer through host upgrades to preserve eligible cached results. Its SHA-256 is part of the cache key. Replacing it invalidates observed jobs, including exact hits for those jobs. Verify compatibility with a fresh run and a same-size input change after upgrading. The [benchmark driver](scripts/benchmark.py) accepts the same option.

On a full-key miss, a previous observation can permit reuse if all selected paths, sizes and executable bits still match and every file observed as opened or accessed has the same Git ID. A same-size edit to an unread file can then skip the job. The observation index stays local. A changed observer binary invalidates its keys.

Missing watches, overflow, tracked file writes or a lingering process group prevent new observation records. Exact caching still applies. Avoid observation for jobs that detach processes, inherit input descriptors or depend on untracked state. Validate the optimization against uncached runs before relying on it.

### Sharing trusted results

New cached artifacts with identical content and executable mode share read-only inodes within a store. Use a private POSIX filesystem with hard links and atomic rename. Never edit cached files in place.

Pass `--shared-cache DIR` to `run` and `plan` for an existing trusted mount distinct from `--state`. Use the same worker UID and isolate each repository and trust boundary. Runs publish exact results and copy verified shared hits into local state. Concurrent runs sharing local state coordinate misses without consuming a slot while waiting. Independent workers can still execute the same miss. A malformed record or digest mismatch stops the run. Investigate corruption before reusing the store.

## Snapshot recipe (2026-12-15)

Use a disposable x86_64 Linux KVM machine, Python 3.11+, strace, e2fsprogs, a static BusyBox, a compatible uncompressed Firecracker guest vmlinux with built-in virtio block, ext4 and virtio-vsock, and a static x86_64 Linux ZipCI binary. Use matching CPU features and the same Firecracker binary for creation and restore. Build Firecracker from commit `535f6894c13f93ea2f83e1037a06ffcdefd6c386` following its build instructions. Its snapshot-load API accepts the vsock and root-disk overrides ZipCI uses. [Pinned schema](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/src/firecracker/swagger/firecracker.yaml) · [Upstream build instructions](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/docs/getting-started.md)

Prepare the image in a fresh directory. Set FC, VMLINUX and BUSYBOX to the absolute paths of your reviewed binaries. Run from the ZipCI checkout.

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
work=$(mktemp -d)
mkdir -p "$work/root/bin" "$work/root/dev" "$work/root/tmp"
install -m 755 scripts/init "$work/root/init"
install -m 755 "$BUSYBOX" "$work/root/bin/busybox"
ln -s busybox "$work/root/bin/sh"
ln -s busybox "$work/root/bin/cat"
install -m 755 target/x86_64-unknown-linux-musl/release/zipci "$work/root/bin/zipci"
sudo mknod -m 600 "$work/root/dev/console" c 5 1
truncate -s 64M "$work/rootfs"
sudo mkfs.ext4 -q -F -d "$work/root" "$work/rootfs"
python3 - "$FC" "$VMLINUX" "$work/rootfs" > "$work/inputs.json" <<'PY'
import hashlib, json, sys
lock = {"firecracker_commit": "535f6894c13f93ea2f83e1037a06ffcdefd6c386"}
for name, path in zip(("binary", "kernel", "rootfs"), sys.argv[1:]):
    with open(path, "rb") as f:
        lock[name] = hashlib.file_digest(f, "sha256").hexdigest()
print(json.dumps(lock))
PY
python3 scripts/snapshot.py "$FC" "$VMLINUX" "$work/rootfs" "$work/inputs.json" "$work/bundle"
```

Keep the three locked inputs and reviewed lock file to repeat the recipe. Fresh boots and filesystem creation can produce different bytes. Each generated bundle has its own identity. Install it in an administrator-owned directory, readable by the runner. Verify before use.

```sh
(cd "$work/bundle" && test "$(zipci fingerprint binary state memory rootfs)" = "$(sed -n 's/^id = "\(.*\)"/\1/p' profile.toml)")
sudo install -d -m 0755 /srv/zipci
sudo cp -R "$work/bundle" /srv/zipci/bundle  # destination must be new
sudo chown -R root:root /srv/zipci/bundle
sh scripts/smoke.sh /srv/zipci/bundle/profile.toml
```

The first smoke script checks outputs and VM launch counts across cold, warm and partially cached runs. To test observation, exact hits across two local worker states, reports and a shared directory, run `bash scripts/cache-smoke.sh --profile /srv/zipci/bundle/profile.toml` with Bash, Python 3 and a guest kernel supporting inotify. Both scripts use disposable Git repositories.

For Firecracker v1.18.0, use `scripts/snapshot.py --fixed-root` with `firecracker_commit` set to `v1.18.0` in the input lock. Provision the read-only disk at a permanent administrator-controlled path before boot. The snapshot embeds the absolute path and the bundle links to it. Protect the disk and ancestors like the bundle. The builder also accepts `--cpus N` and `--memory MiB`.

## Trust model

Run only reviewed jobs on a dedicated unprivileged worker. The guest executes shell commands, and the host starts Firecracker directly without a jailer, per-job host cgroups, or quotas for VM logs and cache growth. The recipe attaches no network device, shares a read-only root disk and mounts a fresh in-memory workspace. Snapshots capture RAM and machine state, including secrets, clocks and randomness. Create them before processing jobs and keep credentials out of the image and memory. Review [Firecracker's production host guidance](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/docs/prod-host-setup.md).

The runner trusts the profile ID and cached records. Verify the fingerprint against a trusted provisioning record and protect every ancestor directory against replacement. Keep the bundle directory mode 0555, data and profile 0444, and executable 0555, owned by a different administrative account. Protect the input lock with the same trust boundary. Use separate mode-0700 state directories and worker accounts for distinct trust domains. Anyone able to write the state directory can supply cached artifacts. Enable caching only for deterministic jobs and declare all inputs.

An optional profile field `https_host` forwards guest vsock port 8443 to TCP 443 on one host. The guest can send arbitrary bytes to that endpoint. Isolate its cache and use only trusted jobs. For HTTP CONNECT clients, run `python3 guest-proxy.py HOST` in the guest and set `https_proxy=http://127.0.0.1:18080`. Clients verify certificates. Disable caching when a fresh response is required.

## Import GitHub Actions

The native importer writes TOML to standard output. Review the result before execution.

```sh
zipci import .github/workflows/ci.yml > imported.toml
zipci check --pipeline imported.toml
zipci graph --pipeline imported.toml
```

The supported subset covers Ubuntu shell jobs, simple checkout, environment variables, timeouts and job dependencies. Provide Bash and `env` in the guest. Expressions, matrices, conditions and unsupported actions require manual migration. Triggers, permissions and concurrency policy remain external.

- Imported jobs receive the full checkout with caching off. Edit `inputs` and `cache` per job, or pass `--cache` only if every job is deterministic.
- `--baked` assumes a reviewed snapshot containing the requested Python, uv, Node and service versions. Verify paths, ports, configuration and readiness checks. Pin Node to a full numeric version. The importer adds `/opt/venv/bin` to `PATH` and replaces the supported `uv pip install --system -r dev-requirements.txt` step with verification against `/etc/zipci-dependencies`. Rebuild the snapshot when dependency pins change.
- The optional [Python importer](scripts/import-actions.py) requires PyYAML and supports repeated `--input JOB=PATH` and `--cache-job JOB` for per-job overrides.

## Receive signed pushes

Use a TLS proxy that buffers each request and forwards a single body with a valid `Content-Length` after enforcing size and timeout limits. The listener rejects chunked transfer encoding and accepts up to 25 MiB per body.

```sh
zipci listen --listen 127.0.0.1:8080 --repo example/app \
  --ref refs/heads/main --secret-file /etc/zipci/webhook.key \
  --handler /usr/local/libexec/zipci-on-push
```

Keep the secret in a private regular file (mode 0600 or 0400). Use an absolute, administrator-controlled executable handler protected from group and other writes. The listener binds to loopback. Forward GitHub JSON push deliveries to `/github`. The receiver checks the HMAC-SHA256 signature, repository and branch and ignores deleted branches.

The handler receives the commit SHA as its sole argument. It must fetch and recheck the trusted branch tip before invoking ZipCI. HTTP 202 acknowledges queueing. The receiver runs one handler at a time and retains only the latest pending push. An active handler continues to completion. The queue and recent delivery history are in memory. Arrange reconciliation after restarts and handle failed checks externally.
