# Run ZipCI from GitHub

Use the [multi-repository server](server.md) for the web console and authenticated remote access. The standalone listener below handles one **trusted repository and branch** on a configured [Firecracker worker](first-worker.md). Protect the branch. A push to that branch authorizes execution of its pipeline and code. PRs are disabled until you explicitly opt in.

For optional [GitHub App checks](github-checks.md), choose automatic installation authentication or a managed token file to enable summaries, annotations and signed reruns.

## Configure the service user

Install Git, OpenSSH and curl. Give a dedicated worker account a read-only SSH deploy key for the repository and a verified `github.com` host key. Check that `git ls-remote git@github.com:example/app.git refs/heads/main` works as that account without prompting. For HTTPS instead, set `https_fetch = true` in the repository config and grant the API token read access to Contents. This skips the SSH key and rejects redirects. Use a trusted system PATH and a private parent directory for state.

Create three regular files owned by that account, each mode `0600` or `0400`, under an administrator-controlled directory.

* `webhook.key` contains a unique random webhook secret of at least 32 bytes. Use the same value in the repository webhook settings.
* `github.token` contains a repository-scoped GitHub token with [commit statuses write](https://docs.github.com/en/rest/commits/statuses#create-a-commit-status) and, for PRs, [pull requests read](https://docs.github.com/en/rest/pulls/reviews#get-a-review-for-a-pull-request). Keep both credentials out of the repository, guest and command line. HTTPS checkout passes the authorization header to the dedicated Git process through its private environment.
* `github.toml` selects the repository, branch and private files. Use the exact owner and repository capitalization GitHub sends.

```toml
repo = "example/app"
branch = "main"
listen = "127.0.0.1:8080"
state = "/var/lib/zipci/example-main"
secret_file = "/etc/zipci/webhook.key"
token_file = "/etc/zipci/github.token"
jobs = 2
# retention_attempts = 100
# profile = "/srv/zipci/bundle/profile.toml"
# pipeline = "/etc/zipci/pipeline.toml"
# approvers = [123456]
# trusted_pr_authors = [789012]
```

State is created with mode `0700`. Use distinct directories for different listeners. By default the runner reads the pipeline at the verified commit. Set `pipeline` to pin an administrator-managed file instead. All paths in the configuration must be absolute. The profile and optional pipeline must be regular files without group or other write access. Protect their owners and parent directories against replacement. Follow the [snapshot trust model](snapshots.md#trust-model) for the other bundle files.

```sh
zipci server github serve --config /etc/zipci/github.toml
```

Run this foreground command under a supervisor that terminates the whole service group on failure. Restart after rotating the webhook secret. The token is read for each API request.

## Connect events

Forward only HTTPS `POST /github` through a TLS reverse proxy to the loopback address. Buffer requests, preserve the original bytes and signature headers, and supply one `Content-Length`. Limit bodies to 25 MiB. Chunked requests are rejected. Select JSON and **Pushes** in GitHub webhook settings.

To allow PRs, set `approvers` to trusted numeric GitHub user IDs and also select [Pull request reviews](https://docs.github.com/en/webhooks/webhook-events-and-payloads#pull_request_review). Look up IDs with `gh api users/LOGIN --jq .id`. An approval authorizes **the entire reviewed commit**, including workflow changes. A submitted approval must name the current head of an open, non-draft, same-repository PR targeting the configured branch. Reviewers must trust all submitted code. Forks and reviews of earlier commits never start runs.

For automatic runs on trusted same-repository PRs, set `trusted_pr_authors` to numeric user IDs and subscribe to **Pull requests**. Only open, non-draft PRs targeting the configured branch qualify. ZipCI accepts `opened` and `synchronize` when the signed sender is also the allowlisted author. Each eligible head SHA starts once while retained. Use explicit review for other contributors and draft-to-ready transitions. Only grant automatic access to people you trust to run code on this worker. PRs cannot access push secrets or deployments.

Each accepted delivery enters a local queue. ZipCI fetches only the configured branch or PR head from the configured repository and compares its tip with the signed SHA. For PRs it checks the live head and applicable author or approval through GitHub before and after the fetch, then again after GitHub accepts the pending status. A failed check or inability to publish pending status prevents execution. If approval changes during publication, the runner closes the pending status with an error. Revocation after the final check requires manual cancellation.

## Operate runs

```sh
zipci server github list   --config /etc/zipci/github.toml --json
zipci server github history --config /etc/zipci/github.toml --json
zipci server github logs   --config /etc/zipci/github.toml --id 1
zipci server github logs   --config /etc/zipci/github.toml --id 1 --job unit --follow
zipci server github cancel --config /etc/zipci/github.toml --id 1
zipci server github rerun  --config /etc/zipci/github.toml --id 1
```

These commands are local to the worker. Use `--json` for agents. Reruns get new IDs and repeat the same trust checks. Cancellation stops queued work or kills the active fetch or runner process group. API calls in progress may take time to return.

GitHub receives `zipci/push` or `zipci/pull-request` commit statuses. A nonzero runner exit reports `failure`, including failures to start a VM. Listener errors, timeouts and active cancellations report `error`. Stale runs detected before posting and queued cancellations publish nothing. Logs remain local and may contain sensitive or untrusted job output.

Inspect `phase`, `status_pending` and `status_sent` with `list --json`. The listener saves a terminal result and its pending delivery together. It tries each status up to three times. Failed terminal deliveries become eligible again after one minute or on restart. The worker alternates queued builds with eligible retries and rotates through the backlog. A running build finishes before the next retry. Only the latest commit status for each SHA and context is retried. A crash before local confirmation can repeat a status. Recovery never reruns a job to deliver its result.

The listener keeps active runs and outstanding terminal deliveries in the 256-record dispatch ledger. Each GitHub App check has its own delivery. When every slot is occupied by one of these records, new webhook deliveries receive HTTP 503 and new reruns are refused. Restore GitHub access, verify that pending deliveries clear, then redeliver the rejected webhooks. Log and artifact expiration is independent of status delivery.

Use `--job NAME` for one job or `--follow` alone for runner diagnostics. When combined with `--json`, these options emit newline-delimited pages with text, a resume offset and a terminal flag. Each stream has its own compressed log under `attempts/ID/logs`, limited to 16 MiB of compressed data. A cache hit has no new output. Check `source_run` in the job history to find its original log when the producing attempt is known. A guest without live output support delivers its log at completion.

The private SQLite file `history.sqlite3` retains run metadata after the dispatch ledger retires a delivery. Use `history --id ID` to see an attempt, including its parent, start and finish times in Unix seconds. History lists 50 attempts per page, newest first. Pass `--before ID` with the oldest ID on a page for the next page. Back up this database with the ledger and restore them together.

Set top-level `retention_attempts` per repository to keep logs and artifacts for the latest 1–65,535 completed attempts by finish time, with higher IDs first on ties. The default is 100. Every terminal outcome counts. Set it to `0` to disable expiration before starting or upgrading the worker. The separate 2 MiB compatibility log used by plain `logs --id ID` still rolls off with the dispatch ledger.

The worker processes old attempts incrementally between runs and while idle. It preserves run and job history, active runs and the parent of each pending failed-only retry. Run details from `history --id ID` and the API show `data_expired: true` after expiration. A later retry can rebuild outputs that have expired. Expired artifacts also leave the flaky-test comparison window. Keep operator files outside the private state directory. Monitor disk usage separately for mirrors, caches and large attempts.

One listener processes one run at a time with parallel jobs. The queue admits up to 64 active runs and retains 256 records, each with up to 2 MiB of log output. Replay protection survives restart for retained deliveries. Interrupted runs are marked as errors. Pushes and each PR number have separate caches. Use the integrated [console](console.md) for authenticated logs, deployment controls and remote retries.

Run the offline integration fixture with `cargo test --locked --test github_cli`. It uses two loopback servers, a temporary Git repository, synthetic credentials and a deliberately absent VM to exercise both cache hits and misses.

## Test locally before configuring GitHub

Run this as the unprivileged user on a worker with a sealed test snapshot. From a ZipCI checkout, pass the path to your built binary.

```sh
python3 tests/github_cli.py /usr/bin/zipci --kvm-profile /srv/zipci/bundle/profile.toml
```

The fixture uses a temporary repository, a signed loopback webhook and a local stand-in for the GitHub API. Both the push and approved PR must start fresh guests for the same commit, then the PR rerun must hit its own cache. It also checks stale approvals, cancellation and pending status recovery. It never contacts GitHub. Omit `--kvm-profile` to run the transport and queue tests without KVM.

## Choose workers and job credentials

The repository config accepts an optional table with the same placement rules as a local run. Use absolute paths in trusted directories. Omit unused keys.

```toml
[execution]
workers = "/etc/zipci/workers.toml"
profiles = "/srv/zipci/profiles"
bundles = "/srv/zipci/bundles"
observer = "/opt/zipci/observer"
batch_helper = "/usr/bin/zipci"
batch_profile = "large"
secrets_dir = "/etc/zipci/app-secrets"
```

Without a pool the server runs locally with two slots. A pool defaults to its total capacity, up to 64 slots. Set top-level `jobs` to override this per repository. Use dedicated trusted hosts and account for simultaneous builds when assigning slots to different repositories. The coordinator can use the service account’s SSH agent to connect to the configured workers.

Only pushes to the protected branch and their retries can resolve [job credentials](pipelines.md#give-a-trusted-job-access-to-secrets). An approved PR still lacks the secrets directory. Keep it separate from webhook keys, API tokens, repository state and worker configuration. Jobs that require credentials always execute again on a failed-only retry.

## Record a local poller

Keep an existing trusted scheduler in charge of fetching, validating the branch tip and generating the pipeline. Create a private repository config with a new state directory separate from GitHub dispatch and the runner cache. Omit GitHub credentials.

```toml
record_only = true
repo = "example/app"
branch = "main"
listen = "127.0.0.1:0"
state = "/var/lib/zipci/recordings"
retention_attempts = 20
```

Wrap the foreground build once per actual launch. The scheduler supplies a verified full lowercase commit SHA and trusted executable. The recorder inherits the working directory and environment and passes arguments directly. It does not open a listener or contact GitHub.

```sh
zipci server github record --config /etc/zipci/local.toml --sha "$sha" -- /opt/ci/build "$sha"
zipci server github record --config /etc/zipci/local.toml --recover
```

The first command prints a run ID to stderr, archives combined output as runner diagnostics and returns the command's exit code on successful recording. A nested `zipci run` at that SHA also records job logs and artifacts. Use one run per invocation and keep secrets out of the output. The next recording or `--recover` marks interrupted attempts as errors and performs incremental retention without replaying them. A surviving foreground command holds the recording lock until it exits.

For a read-only [dashboard](server.md), set `dispatch = false` and map a repository alias to the same config. The recorder leaves status publication to your scheduler. Dashboard reruns, cancellation and deployment are disabled for recordings.
