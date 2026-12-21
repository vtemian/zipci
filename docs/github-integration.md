# Run ZipCI from GitHub

Use one listener per **trusted repository and branch** on a configured [Firecracker worker](first-worker.md). Protect the branch. A push to that branch authorizes execution of its pipeline and code. PRs are disabled until you explicitly opt in.

## Configure the service user

Install Git, OpenSSH and curl. Give a dedicated worker account a read-only SSH deploy key for the repository and a verified `github.com` host key. Check that `git ls-remote git@github.com:example/app.git refs/heads/main` works as that account without prompting. Use a trusted system PATH and a private parent directory for state.

## Set up from an agent

Use the [development build](install.md#development-build). Work as the unprivileged service account in a private directory outside the checkout. The example uses `$HOME/zipci-app`. Provision `status.token` there as an owner-only regular file, mode `0600` or `0400`, with [commit statuses write](https://docs.github.com/en/rest/commits/statuses#create-a-commit-status) and, for PRs, [pull requests read](https://docs.github.com/en/rest/pulls/reviews#get-a-review-for-a-pull-request). Keep credential values out of the repository, environment, commands, logs and chat.

Use the remote profile path from `zipci client connections --json`, especially when onboarding provisioned an environment. The example uses the starter profile. Adjust `--jobs` for the worker. Verify the intended pipeline is present on the trusted branch. An uncommitted conversion on a laptop is invisible to the listener. Alternatively pass `--pipeline /absolute/worker/FILE` for a reviewed, administrator-managed file.

```sh
dir="$HOME/zipci-app"
cfg="$dir/github.toml"
zipci server github init --config "$cfg" --repo example/app --branch main \
  --profile /srv/zipci/bundle/profile.toml --token-file "$dir/status.token" --dry-run --json
```

Check the proposed repository, branch, profile and events. Add `--approver ID` for each explicitly authorized PR reviewer. Repeat without `--dry-run` to validate the private files and create the config and random `github.toml.key`. Use `--secret-file FILE` for an existing private key. Repeating the same settings preserves the key. Conflicting settings require review. The default state directory is `github.toml.state` beside the config.

```sh
zipci server github check --config "$cfg" --online --json
zipci server github serve --config "$cfg"
```

Without `--online`, check validates local files and reads the saved state without creating it. Online checks also verify repository identity with the status token and look up the branch SHA over SSH. Only a real run tests status writes. Verify that SHA and the pipeline before enabling events. Run `serve` under a supervisor as described below, then continue with [Connect events](#connect-events) in another session.

## Manual configuration

Alternatively create three regular files owned by that account, each mode `0600` or `0400`, under an administrator-controlled directory.

* `webhook.key` contains a unique random webhook secret of at least 32 bytes. Use the same value in the repository webhook settings.
* `github.token` contains a repository-scoped GitHub token with [commit statuses write](https://docs.github.com/en/rest/commits/statuses#create-a-commit-status) and, for PRs, [pull requests read](https://docs.github.com/en/rest/pulls/reviews#get-a-review-for-a-pull-request). Keep both credentials out of the repository, guest, environment and command line.
* `github.toml` selects the repository, branch and private files. Use the exact owner and repository capitalization GitHub sends.

```toml
repo = "example/app"
branch = "main"
listen = "127.0.0.1:8080"
state = "/var/lib/zipci/example-main"
secret_file = "/etc/zipci/webhook.key"
token_file = "/etc/zipci/github.token"
jobs = 2
# profile = "/srv/zipci/bundle/profile.toml"
# pipeline = "/etc/zipci/pipeline.toml"
# approvers = [123456]
```

State is created with mode `0700`. Use distinct directories for different listeners. By default the runner reads the pipeline at the verified commit. Set `pipeline` to pin an administrator-managed file instead. All paths in the configuration must be absolute. The profile and optional pipeline must be regular files without group or other write access. Protect their owners and parent directories against replacement. Follow the [snapshot trust model](snapshots.md#trust-model) for the other bundle files.

```sh
zipci server github serve --config /etc/zipci/github.toml
```

Run this foreground command under a supervisor that terminates the whole service group on failure. Restart after rotating the webhook secret. The token is read for each API request.

## Connect events

Forward only HTTPS `POST /github` through a TLS reverse proxy to the loopback address. Buffer requests, preserve the original bytes and signature headers, and supply one `Content-Length`. Limit bodies to 25 MiB. Chunked requests are rejected. For manual setup choose JSON and **Pushes** in GitHub webhook settings.

For agent setup, check `listener_active` with `zipci server github check --json --config FILE`. It reports ownership of the listener lock, even during startup. Verify the HTTPS route separately. Preview registration offline, then apply only for the authorized destination using a separate private, repository-scoped [Webhooks write token](https://docs.github.com/en/rest/repos/webhooks#create-a-repository-webhook). Only the registration command needs this token.

```sh
dir="$HOME/zipci-app"
cfg="$dir/github.toml"
url=https://ci.example.org/github
zipci server github connect --config "$cfg" --url "$url" --dry-run --json
zipci server github connect --config "$cfg" --url "$url" --admin-token-file "$dir/hooks.token" --json
zipci server github check --config "$cfg" --json
```

Registration creates a hook or returns an existing active hook with matching URL, event set, JSON and TLS settings. It never updates or deletes hooks. A matching registration cannot confirm the secret. Compare the returned `hook_id` with a **fresh** `last_ping.hook_id` and `last_ping.received_at` (Unix seconds) after GitHub delivers a signed ping. Existing hooks can be [pinged again](https://docs.github.com/en/rest/repos/webhooks#ping-a-repository-webhook). Check a subsequent authorized delivery for the expected SHA, successful execution and status publication.

To allow PRs, set `approvers` to trusted numeric GitHub user IDs and also select [Pull request reviews](https://docs.github.com/en/webhooks/webhook-events-and-payloads#pull_request_review). Look up IDs with `gh api users/LOGIN --jq .id`. An approval authorizes **the entire reviewed commit**, including workflow changes. A submitted approval must name the current head of an open, non-draft, same-repository PR targeting the configured branch. Reviewers must trust all submitted code. Forks, ordinary PR events and reviews of earlier commits never start runs.

Each accepted delivery enters a local queue. ZipCI fetches only the configured branch or PR head from the configured repository and compares its tip with the signed SHA. For PRs it checks the live head and exact approval through GitHub before and after the fetch, then again after GitHub accepts the pending status. A failed check or inability to publish pending status prevents execution. If approval changes during publication, the runner closes the pending status with an error. Revocation after the final check requires manual cancellation.

## Operate runs

```sh
zipci server github list   --config /etc/zipci/github.toml --json
zipci server github show   --config /etc/zipci/github.toml --id 1 --json
zipci server github logs   --config /etc/zipci/github.toml --id 1
zipci server github cancel --config /etc/zipci/github.toml --id 1
zipci server github rerun  --config /etc/zipci/github.toml --id 1
```

Run those commands on the worker or use the saved SSH connection from a client. The SSH login must have access as the service user. Specify the absolute config path on the worker. Remote commands return JSON. Substitute the actual connection and paths.

```sh
cfg=/home/ci/zipci-app/github.toml
zipci client github check --connection team --config "$cfg" --json
zipci client github list --connection team --config "$cfg" --json
zipci client github show --connection team --config "$cfg" --id 1 --json
```

- Verify `repo`, `branch`, `matches_connection` (profile path and fingerprint) and `listener_active`. A stopped listener leaves queued runs waiting. Match `run.target.sha` and the PR number before acting. `show` includes `report.jobs` for completed runner attempts. The report can be null for active, older or interrupted runs and failures before scheduling. Inspect `run.failure_stage` and private logs.
- For an authorized retry use `zipci client github rerun --connection team --config "$cfg" --id 1 --target test --json`. A target must be a job from that report. It includes prerequisites and uses a separate status such as `zipci/push/test`. Omitting `--target` repeats the original selection. Retry a full attempt to update the full status. All reruns get new IDs and repeat trust checks.
- Use `logs --id ID` and `cancel --id ID` with the same connection and config. Cancellation stops queued work or kills the active fetch or runner process group. API calls in progress may take time to return. Poll `show` while the phase is `queued`, `running` or `cancelling`. If a write times out, inspect `list` before repeating it.

GitHub receives `zipci/push` or `zipci/pull-request` commit statuses. A nonzero runner exit reports `failure`, including failures to start a VM. Listener errors, timeouts and active cancellations report `error`. Stale runs detected before posting and queued cancellations publish nothing. Logs are available to the service account and may contain sensitive or untrusted job output.

Inspect `phase`, `status_pending` and `status_sent` with `list --json`. The listener saves a terminal result and its pending delivery together. It tries each status up to three times. Failed terminal updates retry while idle after a minute or on restart, for the latest retained result per commit and context. A crash before local confirmation can repeat a status. Recovery never reruns a job to deliver its result.

One listener processes one run at a time with parallel jobs. The queue admits up to 64 active runs and retains 256 records, each with up to 2 MiB of log output and a separate job report when available. Replay protection survives restart for retained deliveries. Interrupted runs are marked as errors. Pushes and each PR number have separate caches. Monitor cache and Git mirror disk usage separately. Run control uses SSH. There is no public logs endpoint.

Run the offline integration fixture with `cargo test --locked --test github_cli`. It uses two loopback servers, a temporary Git repository, synthetic credentials and a deliberately absent VM to exercise both cache hits and misses.

## Test locally before configuring GitHub

Run this as the unprivileged user on a worker with a sealed test snapshot. From a ZipCI checkout, pass the path to your built binary.

```sh
python3 tests/github_cli.py /usr/bin/zipci --kvm-profile /srv/zipci/bundle/profile.toml
```

The fixture uses a temporary repository, a signed loopback webhook and a local stand-in for the GitHub API. Both the push and approved PR must start fresh guests for the same commit, then the PR rerun must hit its own cache. It also checks stale approvals, cancellation and pending status recovery. It never contacts GitHub. Omit `--kvm-profile` to run the transport and queue tests without KVM.
