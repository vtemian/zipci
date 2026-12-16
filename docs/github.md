# GitHub Actions migration and push events

## Import a workflow

From the ZipCI checkout, install the CLI with `cargo install --locked --path .`. The native importer writes TOML to standard output. Review the result before execution.

```sh
zipci import .github/workflows/test.yml > imported.toml
zipci check --pipeline imported.toml
zipci graph --pipeline imported.toml
```

The supported subset covers Ubuntu shell jobs, simple checkout, environment variables, timeouts and job dependencies. Provide Bash and `env` in the guest. Expressions, matrices, conditions and unsupported actions require manual migration. Triggers, permissions and concurrency policy remain external.

- Imported jobs receive the full checkout with caching off. Edit `inputs` and `cache` per job, or pass `--cache` only if every job is deterministic.
- `--baked` assumes a reviewed snapshot containing the requested Python, uv, Node and service versions. Verify paths, ports, configuration and readiness checks. Pin Node to a full numeric version. The importer adds `/opt/venv/bin` to `PATH` and replaces the supported `uv pip install --system -r dev-requirements.txt` step with verification against `/etc/zipci-dependencies`. Rebuild the snapshot when dependency pins change.
- The optional [Python importer](../scripts/import-actions.py) requires PyYAML and supports repeated `--input JOB=PATH` and `--cache-job JOB` for per-job overrides.

The example imports this repository’s [test workflow](../.github/workflows/test.yml). To run the imported commands, prepare a [snapshot](snapshots.md) with the workflow’s tools and dependencies. Adapt the [pipeline inputs](pipelines.md) before turning on caching.

## Receive signed pushes

Use a TLS proxy that buffers each request and forwards a single body with a valid `Content-Length` after enforcing size and timeout limits. The listener rejects chunked transfer encoding and accepts up to 25 MiB per body.

```sh
zipci listen --listen 127.0.0.1:8080 --repo example/app \
  --ref refs/heads/main --secret-file /etc/zipci/webhook.key \
  --handler /usr/local/libexec/zipci-on-push
```

Keep the secret in a private regular file (mode 0600 or 0400). Use an absolute, administrator-controlled executable handler protected from group and other writes. The listener binds to loopback. Forward GitHub JSON push deliveries to `/github`. The receiver checks the HMAC-SHA256 signature, repository and branch and ignores deleted branches.

The handler receives the commit SHA as its sole argument. It must fetch and recheck the trusted branch tip before invoking ZipCI. HTTP 202 acknowledges queueing. The receiver runs one handler at a time and retains only the latest pending push. An active handler continues to completion. The queue and recent delivery history are in memory. Arrange reconciliation after restarts and handle failed checks externally.

[Back to ZipCI](../README.md)
