# Use a ZipCI service from the command line

Install `curl` and save a trusted service origin and optional default repository alias in `~/.config/zipci/client.toml`. Use `--config FILE` to choose another trusted configuration.

```toml
server = "https://ci.example.org"
repo = "demo"
token_file = "token"
```

Save the service access token in a separate file owned by you with mode 0600 or 0400. Relative token paths resolve beside the config file. Only literal loopback addresses such as `http://127.0.0.1:8080` may use plain HTTP. The client connects directly and rejects redirects.

## Run from a script

Use [ZipCI 0.2.1](install.md) on the client and worker. Restart the service after upgrading the worker. Inspect `zipci --help --json` offline. Its `run_control` object lists commands, permissions, flags, phases, log cursors and exit codes. Use `zipci service repos --json` to confirm the repository alias, branch and write access. Keep the same server and alias for the entire run. IDs are local to a repository.

This Bash example uses `jq` and an already approved repository. Run it from a checkout at the intended, pushed branch tip. A webhook is optional for manual starts.

```bash
set -euo pipefail
opts=(--repo demo --json)
sha=$(git rev-parse --verify HEAD)
run=$(zipci start --sha "$sha" "${opts[@]}")
id=$(jq -er '.id' <<<"$run")
zipci status "$id" "${opts[@]}"

code=0
result=$(zipci wait "$id" --timeout 120 "${opts[@]}") || code=$?
jq '{id,phase,timed_out,failure_stage,status_sent,error,
     failed:[.jobs[]? | select(.status=="failed") | .name]}' <<<"$result"
exit "$code"
```

`start` resolves the configured branch on the server. Omit `--sha` to run its current tip. Supply a full lowercase SHA to require that exact tip. A mismatch returns HTTP 409 without queuing work. The worker verifies the tip again at fetch time and marks a moved revision `stale`. PR runs still require the configured GitHub event and trust policy. Use `--target JOB` for one job and its prerequisites under a separate check.

A matching queued or running branch attempt returns its existing ID with `reused: true`. New starts return `reused: false`. A cancelling attempt cannot be reused. Wait for it to finish before starting again. Completed runs can run again. After an interrupted write, check `zipci runs --sha "$sha" --repo demo --json` before repeating it. Match the desired job scope, PR and attempt.

`status ID` returns the current run and jobs immediately. A successful read exits zero even for failed CI. `wait ID` polls until execution finishes or the deadline passes. Its default is 300 seconds. Set `--timeout` to 1 through 86400 seconds. Each invocation prints one JSON document with `--json`.

| Wait exit | Meaning | Next action |
| --- | --- | --- |
| 0 | Run succeeded | Check `status_sent` if GitHub publication matters. |
| 2 | Run ended in `failure`, `error`, `stale` or `cancelled` | Inspect `phase`, `failure_stage` and `jobs`. |
| 124 | Deadline reached | Read `timed_out: true` and the last snapshot if available. Resume waiting on the same ID. |
| 1 | Command or request failed | Inspect `error` and `http_status` when present. |

A timeout never requests cancellation. To stop an authorized run, use `zipci stop ID --repo demo --json` and check its final phase. A queued attempt can go directly to `cancelled`. A running attempt can return `cancelling` first.

## Connect GitHub from a terminal

On a fresh worker, [server setup](first-worker.md) creates a private client config for the default loopback listener. Start the server under the worker account. In a second shell on that worker, run the following commands. The examples use Bash and `jq`.

```bash
service_dir=/srv/zipci/dashboard
client="$service_dir/client.toml"
zipci service status --config "$client" --json
zipci service repos --config "$client" --json
```

The owner can administer all repositories. Keep `owner.token` private. For routine work use separate [repository-scoped access](server.md). A customized installation may return a null `client_config`. Create a trusted client file as shown above using the actual listener and bearer file. The client never searches a checkout for credentials.

If disconnected, supply a separate private GitHub token file. The service needs Contents read, Commit statuses write and Pull requests read for PRs. Restrict it to the intended repositories. Both user tokens and installation tokens work. A job-scoped Actions token lasts only for that job. For a persistent service rotate expiring credentials before expiry by atomically replacing the worker's `github.token` with a worker-owned file of mode 0600. A connected status means a token is present. Verify access with discovery and the online check.

```bash
zipci service connect --github-token-file "$HOME/ci/github.token" --config "$client" --json
zipci service discover --page 1 --config "$client" --json
```

Skip connect when already configured. Increment the page while `more` is true. Choose a trusted repository, check its exact name and default branch, then preview its pipeline privately.

```bash
target=(--repository example/app --branch main --config "$client" --json)
preview=$(zipci service preview "${target[@]}") || exit 1
printf '%s\n' "$preview" | jq '{source,pipeline,digest}'
```

Review the source, complete pipeline, inputs, tool requirements, secrets and side effects before approval. The service uses the worker's shell profile unless the administrator sets an absolute `onboarding_profile` before starting it. For additional tools prepare a [runtime](runtime.md). If a conversion misses checks, [migrate the workflow](github.md) and review a new preview.

```bash
digest=$(printf '%s\n' "$preview" | jq -er .digest) || exit 1
zipci service approve "${target[@]}" --alias demo --digest "$digest"
zipci service repos --config "$client" --json
```

Approval pins the reviewed TOML and activates a queue. A changed preview, duplicate alias or duplicate repository and branch returns HTTP 409. Inspect current state before retrying. Repeat discovery through approval with a new alias for each repository.

The default policy runs pushes only. To opt in to same-repository PRs at approval time, append `--approver ID` for a trusted review or `--trusted-pr-author ID` for automatic runs by a trusted author. Both flags repeat. Verify numeric IDs with `gh api users/LOGIN --jq .id`. Enable automatic execution only for authors trusted to run code on this worker.

## Register and verify the webhook

Route HTTPS `POST /github/demo` to that same path on the shared listener, preserving the request body and signature headers. Keep management routes private. The alias path takes precedence over the standalone listener path shown by `github check`. The online check verifies credentials and branch identity. Use a separate, absolute, private Webhooks write token file for registration.

```bash
cfg="$service_dir/repositories/demo/repo.toml"
url=https://ci.example.org/github/demo
zipci server github check --config "$cfg" --online --json
zipci server github connect --config "$cfg" --url "$url" --dry-run --json
zipci server github connect --config "$cfg" --url "$url" --admin-token-file "$HOME/ci/hooks.token" --json
zipci server github check --config "$cfg" --json
```

Check the actual profile ID, branch SHA, event list and `listener_active`. Match the returned hook ID to a fresh `last_ping.hook_id` and `received_at`. Allow time for delivery. For an existing hook send a fresh ping with `gh api -X POST repos/example/app/hooks/HOOK_ID/pings`. Keep one dispatcher per repository.

By default the worker generates `webhook.key` and the CLI omits it from output.

### Register from a separate administrator machine

Alternatively keep GitHub hook administration off the worker. Use this path **instead of** the default approval and registration above. From the administrator machine, reach the private listener through a trusted connection such as SSH port forwarding. Configure a local client file with the forwarded loopback origin and an owner token obtained through your secret manager. Run discovery and preview from that same client. Keep the approved `target` and `digest` variables in this shell.

For the push-only policy, generate a unique key locally. The approval command sends it over the authenticated service connection and saves a copy in the worker's private repository directory. The private file on the administrator machine stays available for GitHub registration.

```bash
umask 077
key=$(mktemp) || exit 1
openssl rand -hex 32 > "$key" || exit 1
zipci service approve "${target[@]}" --alias demo --digest "$digest" --webhook-key-file "$key"
```

Check approval succeeded, then verify the listener with the worker-side `check --online` command above. Check existing hooks with `gh api --paginate repos/example/app/hooks --jq '.[] | [.id, .config.url]'`. For a new URL use an independent GitHub administrator session. Copy the event list from `check` exactly, including any opted-in PR events. Keep tracing disabled.

```bash
url=https://ci.example.org/github/demo
jq -n --rawfile key "$key" --arg url "$url" --argjson events '["push"]' \
  '{name:"web",active:true,events:$events,config:{url:$url,content_type:"json",
    insecure_ssl:"0",secret:($key | rtrimstr("\n"))}}' |
  gh api --method POST repos/example/app/hooks --input - --jq .id
```

Verify the new hook ID and signed ping on the worker. After verification remove only the temporary local key with `rm -- "$key"`. The CLI expects a private file with 64 random hex digits and never prints the key. If the registration result is uncertain, inspect existing hooks before trying again.

## Verify the first run

After an authorized push or eligible PR, match the commit SHA, PR and run ID. Substitute the observed ID, job name and a listed downloadable artifact path. Download only to a new file in a trusted directory.

```bash
opts=(--config "$client" --repo demo --json)
zipci runs "${opts[@]}"
zipci show 418 "${opts[@]}"
zipci logs 418 --job unit --follow "${opts[@]}"
zipci results 418 "${opts[@]}"
zipci artifact 418 --path unit/junit.xml --output ./report.xml "${opts[@]}"
```

Use `zipci wait 418 --timeout 120 "${opts[@]}"` to wait through queued, running and cancelling phases. Check `failure_stage`, `jobs`, `data_expired`, `status_pending` and `status_sent`. Verify the matching status on GitHub independently of the exit code of the CLI request.

## Select a repository

Pass `--repo ALIAS` to any run or deployment command to override the saved alias. The following examples assume the default client file and repository. `zipci runs` lists the latest 50 runs, newest first. Add `--sha SHA` to filter by exact commit before pagination. Use `zipci runs --before 418` for older runs or `zipci client runs --json` for the complete page as JSON.

## Read logs

```sh
zipci logs 418
zipci logs 418 --job django --follow
zipci client logs 418 --job django --page --json --offset 123
```

By default, the command prints available runner diagnostics. Use `--job` for one job’s output. Add `--follow` to poll until that stream finishes. Plain text filters terminal controls except tabs and newlines.

Use `--page` for exactly one request, including when no new output is available. It cannot be combined with `--follow`. With `--json`, each line contains one page with `text`, `offset` and `done`. To resume the same stream, pass the last `offset` unchanged. The cursor refers to compressed blocks and can differ from the length of the displayed text.

## Control a run

```sh
zipci rerun 418
zipci rerun 418 --failed
zipci rerun 418 --target unit
zipci cancel 418
```

A rerun requests a new attempt. Wait for a terminal attempt before retrying. Add `--failed` to reuse verified successes or `--target JOB` to retry one reported job with its prerequisites and a separate status. An unqualified retry retains the original scope. Follow the returned ID and verify the SHA and attempt. `cancel` is an alias for `stop`. Cancellation may return `cancelling` while the worker stops. Use `--json` for the returned run object. All commands also accept the `zipci client` prefix.

The client sends each request once. A nonzero exit with `--json` can include a JSON error. After an uncertain write, check `service status`, `service repos`, `runs` or `deploy list` as appropriate before repeating it. See [deployment controls](deployments.md#request-approve-and-roll-back) for opt-in environments.
