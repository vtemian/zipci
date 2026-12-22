# Deploy a successful push

Deployments are opt-in. The server selects a revision from a successful push run on the repository’s configured branch. Pull request runs are ineligible. A deployment request names an environment and run ID. The operator controls the executable, and the server supplies the recorded SHA and ref.

## Configure an environment

Add entries to the private config used by `zipci server start`. This example uses the repository alias `app` from the server’s `[repos]` table and two separate API credentials.

```toml
[[environments]]
repo = "app"
name = "production"
command = "/opt/zipci/bin/release"
timeout_secs = 600

[[tokens]]
file = "/etc/zipci/requester.token"
write = ["app"]
deploy = ["app"]

[[tokens]]
file = "/etc/zipci/reviewer.token"
write = ["app"]
approve = ["app"]
```

The same permission lists also work on each `[[github.users]]` entry. Each numeric GitHub ID or token file identifies one principal. Assign the credentials to different people. Requests and rollbacks require repository write access and `deploy`. Approvals and rejections require write access and `approve`. The requester cannot approve or reject their own request, including from another session using that credential.

Approval is required by default. Only an environment named `test` permits `approval = false` for immediate execution on request. Environments serialize pending and running work independently within each repository.

## Implement the command

Use an absolute path in a trusted, operator-managed directory outside all checkouts. The executable must be a regular file owned by root or the service account, with no group or public write permission and no setuid or setgid bits. Install a dedicated foreground program that accepts these arguments.

```text
--repo example/app --environment production --deployment-id 17 --run-id 418
--sha 94635dac12ffaf810f16278e9033b0157bf5e9d2 --ref refs/heads/main
```

ZipCI invokes the program directly from `/` with only `PATH=/usr/bin:/bin` in the environment. Standard input, output and error point to the null device. Keep any credentials and operational logs in protected, operator-managed locations. Select the release by its immutable SHA and verify its provenance. Avoid executing repository code or loading job-provided scripts in the privileged command.

Return zero after confirming the rollout. A nonzero exit, spawn error or timeout records failure. The default timeout is 600 seconds, configurable from 1 to 3,600. ZipCI kills the command’s process group on timeout. Keep all work in that group, wait for children, and preserve the inherited lock descriptor. Make the command idempotent for a given repository and deployment ID.

## Request, approve and roll back

From a [configured client](client-api.md) use `zipci deploy list --repo app --json`. Pass the same alias on each command or set it in the client file. An authorized requester uses `zipci deploy request 418 --environment production --repo app --json`. Record the returned deployment ID, for example 17. A separate reviewer verifies the run and full SHA with their own credentials before running `zipci deploy approve 17 --repo app --json` or `zipci deploy reject 17 --repo app --json`. Poll the list until terminal. To request the preceding successful revision of the current deployment use `zipci deploy rollback 17 --repo app --json`. Use `--before ID` with list to paginate.

All endpoints are relative to `/api/repos/{alias}/deployments`. Use an authenticated session or bearer token. POST requests require `Content-Type: application/json` and `X-ZipCI-Request: 1`.

| Request | JSON body | Result |
| --- | --- | --- |
| GET the collection | — | Configured environments and the latest 50 deployments. Use `?before=17` for earlier records. |
| POST to the collection | `{"environment":"production","run_id":418}` | A pending request, or a running deployment for an automatically approved test environment. |
| POST `/{id}/approve` | `{}` | Start the approved command. |
| POST `/{id}/reject` | `{}` | Close the request without running the command. |
| POST `/{id}/rollback` | `{}` | Request the previous successful revision of the current deployment, subject to the same approval policy. |
| POST `/{id}/confirm-applied` | `{}` | Record that the interrupted release took effect. |
| POST `/{id}/confirm-unchanged` | `{}` | Record that the interrupted release left the previous state in place. |

The response to each POST is a deployment record. Poll the collection for completion. An environment’s `current` is the latest confirmed successful deployment ID once recovery is complete. The current record’s `previous_id` identifies the rollback target. The new record’s `rollback_of` identifies the deployment being reversed. A stale rollback request or a conflicting change returns HTTP 409.

## Recovery

History is stored in each repository’s private `history.sqlite3`. One deployment-enabled service can hold that repository’s `deploy.lock` at a time. If the service dies while a foreground command is still running, that command retains the lock until it exits. Check for remaining commands before restarting. Never remove the lock file to bypass a live lock.

A restart closes an unapproved request as `interrupted`. No command ran, so the environment remains available. A deployment that reached `running` becomes `uncertain`. The external rollout may have completed before ZipCI saved its result. ZipCI never automatically replays it.

While any release is uncertain, the environment returns `current` as `null` and blocks new releases and rollbacks. The `uncertain` field includes the deployment to check, even on older history pages. Other environments remain available.

1. Run `zipci deploy list --repo app --json` and locate the uncertain deployment. Check the live revision and the release system’s audit trail against the deployment ID, run ID and full SHA. If the result is partial or ambiguous, keep the environment blocked until you can establish a known state.
2. A person other than the requester with repository `write` and `approve` must confirm the outcome, even for an automatic test deployment. Use `zipci deploy confirm-applied ID --repo app --json` for a verified rollout or `zipci deploy confirm-unchanged ID --repo app --json` if the previous state remained in place. Neither action runs the command.
3. Refresh the collection. ZipCI records the approver’s principal, outcome and reconciliation time. The deployment shows `reconciled` in Unix seconds and status `success` or `unchanged`. A second confirmation returns HTTP 409.

On upgrade, older interrupted releases with a start time also require reconciliation. Verify those in chronological order using the release history. ZipCI rebuilds the rollback target from confirmed successes, including any recovered deployment that took effect before a later recorded success.
