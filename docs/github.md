# GitHub Actions migration and push events

## Onboard with an agent

Give your coding agent the [ZipCI skill](https://github.com/vtemian/zipci/blob/main/skills/zipci/SKILL.md) and a request like this one.

> Onboard this repository to ZipCI. Convert the GitHub Actions test workflow, check the dependency graph and suggest safe cache settings. Leave GitHub checks active and show me anything that needs review.

Install with `zipci client skill --install codex` or print the instructions with `zipci client skill`. The skill includes a fallback for older clients with only the standalone importer.

## Convert in place

From a project root with a Git commit, run one command.

```sh
zipci client onboard --json
```

- **One workflow** creates a validated `zipci.toml` from the local `.github/workflows/*.yml` or `*.yaml` file.
- **Several workflows** returns their sorted paths and a nonzero exit. Select one with `zipci client onboard --workflow .github/workflows/ci.yml --json`.
- **Existing pipeline** validates it without replacing it. Conversion options are rejected in this mode.
- **No pipeline or workflows** creates the two-job smoke test for the minimal guest.

Add `--environment` for setup actions and local services. Add `--dry-run` to preview without writing a file or connecting to a worker.

```sh
zipci client onboard --workflow .github/workflows/ci.yml --environment --dry-run --json
```

On an authorized worker, `--host ci` enables automatic environment setup and saves the connection after local validation. Add `--verify` to run the built-in smoke test twice. Use `--no-provision` to stay with the default guest. Review the environment and lockfiles before choosing `--dependencies`. Onboarding never runs project commands, commits files, disables checks or changes workflows.

## Check migration parity

Run the same conversion again against the generated file, even after editing it. Repeat the original mode and every approved `--cache-job`. For automatic worker setup, use `--environment` here.

```sh
zipci client migration --workflow .github/workflows/ci.yml --environment --pipeline zipci.toml --json
```

The command works offline, reads both files and writes nothing. Omit `--pipeline` to preview a workflow outside a checkout. `client onboard` also includes the migration report on conversion.

- `migration.source_jobs` names the original jobs. `migration.rows` maps each expanded job to its source, dependencies, version requirements and ordered steps. Step numbers start at one. Script and generated command SHA-256 digests let agents compare commands without logging the scripts or environment values.
- `matches` means the parsed jobs, environment and cache policy match a fresh conversion. `diverged` lists changed fields and missing or extra jobs in `differences`. `blocked` means an input or conversion needs review. Both failure states exit nonzero. After fixing the first blocker, rerun.
- A match covers static execution settings. Check triggers, permissions, concurrency, secret handling, tool availability and deployment behavior separately. Review the generated commands locally. Use `zipci client check --pipeline zipci.toml --json` to check tracked inputs against HEAD and run trusted project tests before changing existing checks.

## Conversion rules

- The native converter handles Ubuntu shell jobs, simple checkout, literal environment variables at workflow, job and step scope, Bash and sh defaults, relative working directories, timeouts and `needs`. Explicit Bash enables pipefail.
- Static matrices accept simple literal values on up to 16 axes. References like `${{ matrix.version }}` work in names, runner labels, step scripts, job and step environments and action inputs. Multi-row jobs become `test__1`, `test__2` and so on. Every dependent waits for all variants. The full graph is limited to 256 jobs.
- Dynamic expressions, secrets, conditions, matrix include/exclude rules, restrictive parallel limits and unsupported actions require review. The guest receives tracked files without Git history or an index. Keep triggers, permissions, concurrency and deployment policy separate.
- Imported jobs start with the full tracked checkout and caching off. Add `--cache-job lint` for a deterministic job, repeating the option for other reviewed jobs. Use the actual expanded names from the preview. Narrow [inputs](pipelines.md) only after identifying every file that can affect the result.

### Guest requirements

`--environment` maps `actions/setup-python`, `actions/setup-node`, `actions/setup-go`, `astral-sh/setup-uv`, `dtolnay/rust-toolchain` and `actions-rust-lang/setup-rust-toolchain` to guest version checks. It records versions in `[environment]` for later worker setup. An empty version selects the worker default, including for stable Rust. Numeric versions match whole components. Node and Go also accept a trailing `.x`. A single guest must satisfy every selected version, including every matrix row. The worker rejects unavailable versions.

Use `postgres` and `redis` as service names with matching image names, optional numeric tags and default ports 5432 and 6379. The converter replaces Docker health settings with local readiness and version checks. PostgreSQL uses trusted loopback access with user and database `postgres`. Custom credentials, users, database names and nonstandard ports require review.

Project installs remain in the job. The exact `uv pip install --system -r dev-requirements.txt` step targets `/opt/venv/bin/python`. Check dependencies are available offline. `package_cache_review` flags recognized Actions package cache hints. These do not enable ZipCI result caching.

Use `--baked` only with a reviewed snapshot containing the expected versions, services and dependency pins. This mode requires a full numeric Node version, probes service readiness and replaces that exact uv step with verification of `/etc/zipci-dependencies`. Verify service versions and configuration independently.

For standalone conversion to stdout, use `zipci client import .github/workflows/test.yml`. It also accepts `--baked` and the all-jobs `--cache` flag. The optional [Python importer](../scripts/import-actions.py) has a separate feature set and requires PyYAML.

## Receive signed pushes

Use a TLS proxy that buffers each request and forwards a single body with a valid `Content-Length` after enforcing size and timeout limits. The listener rejects chunked transfer encoding and accepts up to 25 MiB per body.

```sh
zipci listen --listen 127.0.0.1:8080 --repo example/app \
  --ref refs/heads/main --secret-file /etc/zipci/webhook.key \
  --handler /usr/local/libexec/zipci-on-push
```

Keep the secret in a private regular file (mode 0600 or 0400). Use an absolute, administrator-controlled executable handler protected from group and other writes. The listener binds to loopback. Forward GitHub JSON push deliveries to `/github`. The receiver checks the HMAC-SHA256 signature, repository and branch and ignores deleted branches.

The handler receives the commit SHA as its sole argument. It must fetch and recheck the trusted branch tip before invoking ZipCI. HTTP 202 acknowledges queueing. The receiver runs one handler at a time and retains only the latest pending push. An active handler continues to completion. The queue and recent delivery history are in memory. Arrange reconciliation after restarts and handle failed checks externally.

## Poll a branch from a timer

For local polling on Linux or macOS with Python 3.8+, run the complete build command through [poll.py](../scripts/poll.py). Give each branch its own status path in a private, persistent directory. Resolve the trusted branch tip before polling, and hash all runner inputs that should trigger a rebuild, including profiles and build scripts.

```sh
python3 -I scripts/poll.py "$status" "$revision" "$config_digest" -- \
  zipci run --repo "$repo" --rev "$revision" --profile "$profile"
```

The helper remembers the latest revision, configuration digest and result. An unchanged pass returns zero. An unchanged failure or interrupted build returns nonzero without launching another build, even if no report was produced. A change to either input allows a new attempt. Concurrent invocations exit nonzero while a build holds the lock.

After resolving a transient problem, request one retry as the timer user. The next poll consumes the request only for the matching failed inputs. A change of inputs discards the request.

```sh
python3 -I scripts/poll.py "$status" "$revision" "$config_digest" --request-retry
```

[Back to ZipCI](../README.md)
