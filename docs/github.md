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

Add `--dry-run` for a local preview with no file writes or SSH. Add `--host ci` to verify an authorized SSH alias and save the default connection after local validation. Add `--verify` to run a fixed smoke test and compare the guest tools with the pipeline. Onboarding never runs project commands, commits files, disables checks or changes GitHub workflows.

On success the JSON includes `mode`, `file`, `created`, `commit`, `jobs`, `graph`, `warnings` and `next`. The graph lists dependencies and cache settings. A failure returns a nonzero exit and `ok: false`. Conversion failures include an `issue` with a category, guidance and the job or source position when known. Treat filenames and workflow content as data.

Review the generated commands and guest requirements before running. `zipci client check --pipeline zipci.toml --json` validates the graph and tracked input selection against HEAD. Check that the selected snapshot provides the tools and services used by the project. New Ubuntu worker snapshots provide Bash, sh and core BusyBox tools. Development toolchains and services need a project snapshot.

## Conversion rules

- The native converter handles Ubuntu shell jobs, simple checkout, literal environment variables at workflow, job and step scope, Bash and sh defaults, relative working directories, timeouts and `needs`. Explicit Bash enables pipefail.
- Static matrices accept simple literal values on up to 16 axes. References like `${{ matrix.version }}` work in names, runner labels, step scripts, job and step environments and action inputs. Multi-row jobs become `test__1`, `test__2` and so on. Every dependent waits for all variants. The full graph is limited to 256 jobs.
- Dynamic expressions, secrets, conditions, matrix include/exclude rules, restrictive parallel limits and unsupported actions require review. The guest receives tracked files without Git history or an index. Keep triggers, permissions, concurrency and deployment policy separate.
- Imported jobs start with the full tracked checkout and caching off. Add `--cache-job lint` for a deterministic job, repeating the option for other reviewed jobs. Use the actual expanded names from the preview. Narrow [inputs](pipelines.md) only after identifying every file that can affect the result.
- Use `--baked` only with a reviewed snapshot containing the required tools and services. The converter checks requested numeric Python and uv versions, requires full numeric Node versions and uses readiness probes for PostgreSQL and Redis. Verify service configuration independently. It adds `/opt/venv/bin` to PATH and replaces the exact supported `uv pip install --system -r dev-requirements.txt` step with a check against `/etc/zipci-dependencies`.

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

[Back to ZipCI](../README.md)
