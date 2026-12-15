# ZipCI

ZipCI runs a committed Git pipeline on a self-hosted Linux KVM worker. Independent jobs can run concurrently. A cache miss restores a Firecracker microVM and streams selected blobs and dependency artifacts over vsock. A hit returns the cached outputs before starting Firecracker.

## Quickstart

Install Rust stable and Git, then run from this checkout:

```sh
cargo test --locked
cargo install --locked --path .
zipci check
```

The example in `zipci.toml` defines two independent jobs. Each receives only its declared files. Jobs write regular files under `$ZIPCI_OUT`. A job with `needs = ["first"]` receives those outputs under `$ZIPCI_DEPS/first`. Input paths are relative to the repository root. Commit pipeline changes before running them.

On a compatible Linux worker with a sealed snapshot bundle, use a private state directory for this repository and trust level:

```sh
umask 077
zipci run --rev HEAD --profile /srv/zipci/bundle/profile.toml \
  --state "$HOME/.cache/zipci-example" --jobs 2 --artifacts results
```

The output directory must be new. Repeating the run with a different output directory reuses successful cacheable jobs. ZipCI currently provides a local CLI. Webhook intake and deployment scheduling are outside this implementation.

## Partial caching

Run `zipci plan` against the same commit, pipeline, profile and state as `zipci run`. It prints JSON without launching Firecracker, acquiring locks or creating a cache.

```sh
zipci plan --rev HEAD --profile /srv/zipci/bundle/profile.toml \
  --state "$HOME/.cache/zipci-example"
```

| Status | Meaning |
| --- | --- |
| `hit` | A successful result exists and its output tree passed verification. |
| `miss` | The worker knows the final key and has no result for it yet. |
| `pending` | A prerequisite must produce its outputs before ZipCI can check this job. |
| `disabled` | This job runs on every invocation that reaches it. |

Compare the `recipe` fields of two plans to identify changed jobs even on an empty worker. A recipe includes the job name, command, timeout, dependency names, resolved Git paths, blob IDs and executable bits, the snapshot fingerprint, guest protocol version, disk policy and tunnel destination. The final `key` also depends on the actual output tree digest of each prerequisite. If a rebuilt library produces identical files, downstream tests can reuse their previous results. Schedule order, slot counts, the commit ID and unrelated files have no effect unless the job receives them as inputs. Cache format v2 intentionally starts cold after upgrading from v1.

- Use literal paths or directory names in `inputs`. The guest receives exactly their union. A parent directory includes **everything** under it. A job selecting `.` depends on the whole repository.
- Give independent suites separate jobs with stable names. Include their helpers, fixtures, lockfiles, scripts and configuration. If tests discover or import each other, keep the full discovery set together. Compare the selected tests with the original suite before narrowing inputs.
- Keep download and build steps separate. Publish only the files consumers need in `$ZIPCI_OUT`. For toolchains baked into a snapshot, verify the dependency lock against the image and rebuild the snapshot on changes.
- Use `cache = false` for jobs with side effects or live data unless an explicit freshness input defines how long a result stays valid. An uncached prerequisite still allows downstream reuse when its artifacts match.
- Use a separate private `--state` directory per repository and trust boundary. ZipCI verifies cached artifacts on read. A malformed record or digest mismatch stops the run. Quarantine the affected entry before retrying and investigate unexpected changes.

`--jobs` sets the number of scheduling slots. A job reserves one by default. Set `slots = 3` for a job that uses several processes, or `priority = 10` to run a long job earlier among ready jobs. Higher priorities run first when slots are available. Oversized jobs use all slots. These hints do not enforce CPU or memory limits. A job waiting for another process to publish a shared result occupies no slot.

Measure a partial run by warming one commit, editing a selected file on the next commit, comparing plans and counting actual launches. Record the CPU quota, concurrency, input scope and time from checkout to verdict separately from CLI timing. A completely warm repeat measures lookup costs alone.

## Snapshot recipe (2026-12-15)

Use a disposable x86_64 Linux KVM machine, Python 3.11+, strace, e2fsprogs, a static BusyBox, a compatible uncompressed Firecracker guest vmlinux with built-in virtio block, ext4 and virtio-vsock, and a static x86_64 Linux ZipCI binary. Use matching CPU features and the same Firecracker binary for creation and restore. Build Firecracker from commit `535f6894c13f93ea2f83e1037a06ffcdefd6c386` following its build instructions. Its snapshot-load API accepts the vsock and root-disk overrides ZipCI uses. [Pinned schema](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/src/firecracker/swagger/firecracker.yaml) · [Upstream build instructions](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/docs/getting-started.md)

Prepare the image in a fresh directory. Set FC, VMLINUX and BUSYBOX to the absolute paths of your reviewed binaries. Run from the ZipCI checkout:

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

Keep the three locked inputs and reviewed lock file to repeat the recipe. Fresh boots and filesystem creation can produce different bytes. Each generated bundle has its own identity. Install it in an administrator-owned directory, readable by the runner. Verify before use:

```sh
(cd "$work/bundle" && test "$(zipci fingerprint binary state memory rootfs)" = "$(sed -n 's/^id = "\(.*\)"/\1/p' profile.toml)")
sudo install -d -m 0755 /srv/zipci
sudo cp -R "$work/bundle" /srv/zipci/bundle  # destination must be new
sudo chown -R root:root /srv/zipci/bundle
sh scripts/smoke.sh /srv/zipci/bundle/profile.toml
```

The smoke script uses an isolated Git repository and checks artifact contents and Firecracker process counts. It covers two parallel cold jobs, a warm repeat, an unrelated edit, a single-job edit, and a downstream consumer with unchanged and changed producer outputs.

## Trust model

Run only reviewed jobs on a dedicated unprivileged worker. The guest executes shell commands, and the host starts Firecracker directly without a jailer, per-job host cgroups, or quotas for VM logs and cache growth. The recipe attaches no network device, shares a read-only root disk and mounts a fresh in-memory workspace. Snapshots capture RAM and machine state, including secrets, clocks and randomness. Create them before processing jobs and keep credentials out of the image and memory. Review [Firecracker's production host guidance](https://github.com/firecracker-microvm/firecracker/blob/535f6894c13f93ea2f83e1037a06ffcdefd6c386/docs/prod-host-setup.md).

The runner trusts the profile ID and cached records. Verify the fingerprint against a trusted provisioning record and protect every ancestor directory against replacement. Keep the bundle directory mode 0555, data and profile 0444, and executable 0555, owned by a different administrative account. Protect the input lock with the same trust boundary. Use separate mode-0700 state directories and worker accounts for distinct trust domains. Anyone able to write the state directory can supply cached artifacts. Enable caching only for deterministic jobs and declare all inputs. No performance measurements are published.

## Import a GitHub Actions workflow

Use Python 3 with PyYAML. Review the generated TOML and snapshot requirements before running any commands.

```sh
python3 scripts/import-actions.py .github/workflows/test.yml > /tmp/zipci-import.toml
zipci check --pipeline /tmp/zipci-import.toml
zipci graph --pipeline /tmp/zipci-import.toml
```

The importer converts Ubuntu shell jobs, simple checkout steps, environment variables, timeouts and job dependencies. It assumes the selected Git revision supplies the workspace. It rejects unresolved expressions, matrices, conditions and unsupported actions. Event triggers, permissions and cancellation policies require external orchestration. Use `--cache` only when every job is deterministic. Identical concurrent misses share an advisory lock on the worker. Use `--target JOB` to run a task and its transitive prerequisites. Graph output uses Graphviz DOT.

By default imported jobs receive the entire checkout and caching is off. To narrow a job's workspace, repeat `--input JOB=PATH` for every required file or directory. Use `--cache-job JOB` to cache specific deterministic jobs while keeping publishing steps uncached.

```sh
python3 scripts/import-actions.py .github/workflows/test.yml \
  --input compile=src --input compile=Makefile --cache-job compile > /tmp/compile.toml
zipci check --pipeline /tmp/compile.toml
```

With `--baked`, provision the requested Python and uv versions, a virtual environment at /opt/venv/bin, pinned Node when requested, and any declared PostgreSQL and Redis services in the guest. The supported dev-requirements installation uses a guest /etc/zipci-dependencies SHA-256 manifest checked from the job directory. Regenerate the bundle on dependency changes. Verify service versions, configuration and ports against the original workflow.

For Firecracker v1.18.0 use `scripts/snapshot.py --fixed-root` with the lock field firecracker_commit set to v1.18.0. Provision the reviewed disk at a permanent administrator-controlled path first. Its absolute path is embedded in the snapshot. The bundle links to that disk. Restrict its permissions and every ancestor like the bundle itself. The builder accepts `--cpus` and `--memory` in MiB for larger guests.

Optional profile field `https_host` forwards guest vsock port 8443 to TCP 443 on one operator-selected hostname. The guest can send arbitrary bytes to this endpoint. Use trusted jobs and a dedicated profile with isolated cache state. For clients using HTTP CONNECT, start `python3 guest-proxy.py HOST` in the guest and set https_proxy to http://127.0.0.1:18080. Clients perform certificate validation. Cache hits reuse earlier verdicts including results of network requests, so disable result caching where a live check is required.
