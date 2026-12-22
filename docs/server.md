# Run the ZipCI service

One ZipCI binary serves the console, GitHub webhooks and the authenticated HTTP API. Each repository has its own queue, SQLite database, compressed logs, artifacts and cache directories. The console is embedded in the binary.

## Start a fresh installation

Use a build that includes `zipci server start`. On an x86-64 Ubuntu KVM worker, run [setup](first-worker.md) once. Start the server as the unprivileged worker account in a session with KVM group access.

```sh
zipci server setup
zipci server start
```

Setup prepares the worker and creates private files in `/srv/zipci/dashboard`. It leaves existing settings and snapshots in place. Start checks `/etc/zipci/server.toml` first and otherwise uses `/srv/zipci/dashboard/server.toml`. Pass `--config FILE` to select a different file.

For headless setup, run `zipci service status --config /srv/zipci/dashboard/client.toml --json` in another worker shell and follow [Connect GitHub from a terminal](client-api.md#connect-github-from-a-terminal). This covers repository approval, webhook registration and operation without browser sessions. Keep the listener and credentials private.

## Optional console access

For a first visit from a laptop, forward the loopback port using the SSH alias of your worker.

```sh
ssh -N -L 127.0.0.1:8080:127.0.0.1:8080 ci
```

Open [the console](http://127.0.0.1:8080) and sign in with the contents of the private `owner.token` file beside the generated config. The owner can read and control every build. Keep the token out of URLs, shell history and chat.

Follow [Add a repository](console.md#add-a-repository). The GitHub token you provide is for repository discovery, HTTPS checkout and publishing statuses. It is independent of the ZipCI owner token and user sign-in. ZipCI saves it in `github.token` in the onboarding directory. Replace the file privately to rotate it.

Only approve trusted code. The wizard checks the default branch for a single `zipci.toml`, `zipci.yml` or `zipci.yaml`. Otherwise it tries up to six Actions workflows in filename order and previews the first supported conversion. It validates the pipeline again at approval. Unsupported workflows need [manual migration](github.md). A basic worker includes a shell. Select a suitable [runtime](runtime.md) for projects that need additional tools.

Approval pins the reviewed TOML and activates a queue immediately. The wizard displays the webhook secret once. An administrator can find the repository config, pinned pipeline and secret under `repositories/ALIAS/` in the onboarding directory. To change the pipeline, review the new file and replace the pinned `pipeline.toml` privately. To follow future changes to a tracked native pipeline instead, remove the `pipeline` setting from `repo.toml` and restart the service.

## Enable GitHub links and sign-in

For a dedicated public log viewer, run `zipci server start --config /etc/zipci/viewer.toml --viewer-only`.
Use `dispatch = false`, an HTTPS `public_url`, and GitHub sign-in with read grants only.
Omit tokens, onboarding and deployment environments. The server refuses incompatible
settings before opening the archive. It denies authorization headers, setup, webhooks
and mutations except sign-out. Keep the dispatch listener and operator API private.
For a complete example, see [Cloudflare Tunnel with optional Access](cloudflare.md).

Put a TLS reverse proxy in front of the loopback listener. Set top-level `public_url` to the external HTTPS origin without a trailing slash. Open the console through that origin so the browser can send Secure cookies. Preserve the request body and signature headers at `POST /github/ALIAS`. Allow JSON webhook bodies up to 25 MiB. Disable response buffering on log streams ending in `/events` and allow long-lived connections. Avoid logging authorization headers, cookies and OAuth callback query strings.

Configure a GitHub webhook for each alias. A push to the configured protected branch automatically queues the verified commit. For PRs, choose an explicit [review or trusted-author policy](github-integration.md#connect-events). Click the GitHub status link to open `/runs/ALIAS/ID`. For check summaries, job annotations and GitHub's rerun action, [configure a GitHub App](github-checks.md).

For browser sign-in, register a GitHub OAuth app with callback URL `https://ci.example.org/auth/github/callback` using your own origin. Save its client secret in a separate private file. The numeric GitHub IDs in the server configuration determine access. Use `gh api users/LOGIN --jq .id` to look them up. OAuth identifies a person. It never grants automatic access based on a GitHub organization or email address.

If GitHub is the only sign-in method, opening a run link in a signed-out browser starts GitHub sign-in immediately. After sign-in you return to the same run and selected job. The home page still offers a sign-in button. Servers with `[[tokens]]` keep the sign-in chooser on run links.

## Configure access and repositories

This is a manual configuration example for two existing repositories. Each value in `[repos]` points to a separate [repository config](github-integration.md#configure-the-service-user). A wizard-managed alias is discovered automatically and must be omitted from this table.

```toml
listen = "127.0.0.1:8080"
public_url = "https://ci.example.org"
# Optional for administrators adding trusted repositories in the console.
# onboarding = "/srv/zipci/dashboard"
# onboarding_profile = "/srv/zipci/bundle/profile.toml"

[repos]
app = "/etc/zipci/app.toml"
site = "/etc/zipci/site.toml"

[[tokens]]
file = "/etc/zipci/reader.token"
read = ["app", "site"]

[github]
client_id = "YOUR_OAUTH_CLIENT_ID"
secret_file = "/etc/zipci/oauth.secret"

[[github.users]]
id = 123456
read = ["site"]
write = ["app"]
```

Use regular files owned by the service account, mode `0600` or `0400`. Keep directories private and credentials outside repositories. Give each token at least 32 random printable characters without spaces. Use separate credentials per person. Keep at least one sign-in method configured. Restart after changing permissions or rotating login tokens to end existing sessions.

* `read` includes history, job logs, test reports and artifact downloads.
* `write` includes read access, manual branch starts, cancellation and reruns.
* `admin = true` grants build access across repositories and enables setup when an onboarding directory is configured.
* [Deployments](deployments.md) require explicit repository write and deploy or approval grants. Use separate people for requests and approvals.

Each repository starts its own worker. Configure [worker pools, profiles and job secrets](github-integration.md#choose-workers-and-job-credentials) per repository. Set top-level `dispatch = false` for a dashboard over existing repository state with separate queue workers. This disables integrated webhook receivers and onboarding. Only one dispatcher can own a repository at a time. Manual starts require a live dispatcher for that repository. Without one, the API returns HTTP 503.

## Follow a build

Choose a job in the [console](console.md) to watch or search its output. A cache hit links to the producing attempt when known. Jobs can write [artifacts and JUnit reports](results.md) to `$ZIPCI_OUT` before exiting, including on failure. Use a matching guest and SSH worker for live logs, failed artifacts and secret handling. Older guests can return output only at completion.

After [configuring the CLI](client-api.md), the same history and controls are available from a laptop.

```sh
zipci runs
zipci logs 418
zipci logs 418 --job django --follow
zipci rerun 418 --failed
zipci cancel 418
```

For API clients, send a ZipCI bearer token. Read `/api/repos` for authorized aliases and `/api/repos/ALIAS/runs` for history. Append `/ID` for job details, `/ID/events?job=NAME` for server-sent events, or `/ID/logs?job=NAME&offset=0` for JSON pages. Resume with the last event ID or the returned offset. Offsets are opaque cursors. Send `X-ZipCI-Request: 1` and JSON on mutations.

To [start a run](client-api.md#run-from-a-script), send `POST /api/repos/ALIAS/runs` with `{}` or optional fields `sha` (expected branch tip) and `target` (job). The service checks repository write access and resolves the configured branch. It returns the run summary with `id`, `phase`, `target.sha` and `reused`. A SHA mismatch returns 409. Record-only repositories reject writes. Use `GET /api/repos/ALIAS/runs?sha=SHA` to find attempts by commit. Use `POST /api/repos/ALIAS/runs/ID/cancel` with `{}` to request cancellation and read the run again to confirm the outcome.

## Operate the service

Use a supervisor that terminates the entire service group and runs the service with a trusted PATH. Keep the listener on loopback. Monitor GitHub publication failures, disk usage and the [retention window](github-integration.md#operate-runs). Logs and artifacts expire after 100 completed attempts by default. The metadata remains searchable. Back up the private repository state, ledger and SQLite files together while the service is stopped. Preserve the pinned configuration and credentials separately. Verify any [interrupted deployment](deployments.md#recovery) before proceeding.
