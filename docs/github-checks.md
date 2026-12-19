# GitHub App checks

ZipCI reports commit statuses by default. To publish [GitHub check runs](https://docs.github.com/en/rest/checks/runs), configure a GitHub App for the repository. Each attempt gets its own check named `zipci/push` or `zipci/pull-request`.

## Setup

1. Install the App on the trusted repository. Grant **Checks** read and write, **Contents** read for pushes, and **Pull requests** read if PRs are enabled. Set `https_fetch = true` to check out code with the same installation credential, or use a read-only SSH deploy key.
2. Configure installation credentials in the private [repository configuration](github-integration.md). Choose one of the methods below. Use the numeric App ID for `checks_app_id`. The installation ID and OAuth client ID are separate identifiers.
3. Configure the App’s webhook secret to match `secret_file`. Forward the signed JSON payload to `/github/{alias}` for the integrated server or `/github` for the standalone repository listener. Subscribe to pushes and, if enabled, PRs or PR reviews. GitHub sends [check rerun requests](https://docs.github.com/en/webhooks/webhook-events-and-payloads#check_run) to the App with Checks write access. A repository webhook alone cannot deliver that action. Use one delivery source per event.
4. Restart the listener and verify a push check before changing required branch checks. Set the integrated server’s `public_url` to an HTTPS origin for links to authenticated ZipCI details.

### Automatic token renewal

Install `openssl` on the listener’s trusted PATH with access to `/dev/fd` and keep its clock synchronized. Configure the App’s installation ID and the absolute path to the App’s unencrypted RSA private key. Omit `token_file` in this mode.

```toml
checks_app_id = 123456
installation_id = 12345678
app_private_key_file = "/etc/zipci/github-app.pem"
```

Store the PEM in a protected directory outside checkouts and guest filesystems. It must be a regular file owned by the listener account, mode `0400` or `0600`, without links. Limit access carefully because the App key can authorize requests for other installations of the same App.

ZipCI [signs a short-lived JWT](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/obtaining-a-json-web-token-jwt-for-a-github-app) with OpenSSL. It [requests an installation token](https://docs.github.com/en/rest/apps/apps#create-an-installation-access-token-for-an-app) scoped to the configured repository with Checks write, Contents read and, when either PR policy is configured, Pull requests read. The token stays in memory. The next request within five minutes of expiry triggers renewal. Rotate the key atomically and restart the listener to force a fresh exchange.

### Externally managed installation token

To keep the App key off the listener, use a separate credential service to [generate and rotate the installation token](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-an-installation-access-token-for-a-github-app) before its one-hour expiry. Omit `app_private_key_file` and `installation_id` in this mode.

```toml
checks_app_id = 123456
token_file = "/etc/zipci/github-installation.token"
```

Replace the token file atomically with a regular file owned by the listener account, mode `0400` or `0600`. ZipCI reads it on each API request.

## What appears on GitHub

A verified attempt publishes an in-progress check before executing jobs. If publication fails, the worker stops before executing the pipeline. Terminal updates include the attempt number, job counts and, when available, [JUnit](results.md) counts and total test duration. Job logs, commands, test names, XML failure text and host paths stay private.

For up to 50 failed jobs, annotations point to the job definition in the tracked pipeline at the exact revision. ZipCI supports TOML job tables and simple YAML task keys. It omits locations it cannot resolve and skips annotations for operator-supplied pipelines.

## Reruns and recovery

A signed `check_run` event with action `rerequested` can start one new attempt per completed, published check retained in the 256-record dispatch ledger. The repository, App ID, check ID, external ID and commit SHA must match. ZipCI consumes the request and enqueues the new attempt together. Repeated deliveries are ignored. Request further attempts from the newest check.

Reruns use the original target and repeat the branch-tip or PR head and approval checks. A moved head or dismissed approval prevents execution. The listener ignores check creation and completion notifications.

Inspect `check_run_id`, `status_pending` and `status_sent` with `zipci server github history --config FILE --id ID --json`. A terminal publication retry never runs the build again. After an ambiguous create, ZipCI looks for its saved external ID among up to 100 checks for the same App and revision. If the list is incomplete and has no match, publication stays blocked. Resolve pending publications before removing `checks_app_id` or switching Apps. Confirm that the token has commit status write access when returning to the default mode.
