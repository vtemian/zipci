# Use the ZipCI console

Open the root URL of your ZipCI server and choose **Open console**, or
follow a run link from GitHub. Signed-in visitors go straight to the console.
Bookmark `/?signin=1` to skip the introduction or `/about` to revisit it.
The [site build demo](../examples/build-demo/README.md) runs in your tab.
Successful runs show the built page. Select **index.html** to expand it.
Select **Pipeline** to inspect a job or **Preview** to return to the page.
Edits and cached results stay in memory and disappear when you reload.

Sign in with one of the methods offered by that server. For token sign-in,
use a ZipCI access token from your administrator. Keep it out of URLs.
The console uses a session cookie and clears the token field after submission.
Use **Sign out** to end the session.

## Add a repository

Administrators with onboarding enabled can select **Add repository** on
the runs page. Setup opens automatically when the account has no repositories.

1. If prompted, connect a fine-grained GitHub token restricted to the
   repositories you plan to build. Grant metadata and contents read access
   and commit statuses write access.
2. Select a repository and preview the pipeline on its default branch.
   ZipCI looks for a native pipeline or an importable GitHub Actions workflow.
   Previewing a pipeline does not execute it.
3. Review the source and generated pipeline. Check the alias and approve
   only if you trust the code and future pushes to this branch.
4. Keep the final page open. In the GitHub repository settings, add a webhook
   using the payload URL and one-time secret. If ZipCI shows a relative path,
   configure an HTTPS reverse proxy and use the full public URL. Set the
   content type to `application/json`, subscribe to push events only and
   enable the webhook. Leaving the page clears the secret.

## Find a failed job

1. Choose a repository in the header. Filter **Runs** by status or search
   for a title, commit SHA, branch, PR number or run ID. Search covers the
   loaded runs. If nothing matches, **Clear filters** restores the loaded list.
   **Load older runs** expands it by up to 50 at a time.
   **Refresh** starts over with the newest page.
   **Created** shows when ZipCI queued the run. Open the run for its exact
   creation date and time. **Duration** excludes the initial wait for a worker.
   The overview compares the latest 30 loaded runs with a pass, failure or
   error and complete timing data. Filters affect only the list. Bars show
   duration from oldest to newest, scaled to the longest run in the sample.
   Select a bar to open the run or use the arrow keys and Enter.
2. Open a run. The **Jobs** view prefers a failed job if one exists. Select
   a job to update the URL and share a link to it with a teammate who has
   access. Select the failed count to show only failed jobs, or select it
   again to see all jobs. Search by name or status, including **Blocked** or
   **Cached**. The counts exclude **Runner diagnostics**.
3. For a blocked job, follow its dependencies to see what stopped the run.
   For a cached job, follow the source run link when available. If no job
   started, check **Runner diagnostics**.
4. The log follows live output. Scroll up or search to pause following.
   Select **Follow** to resume. **Jump to error** looks for common failure
   markers such as `FAILED` and `Traceback`. Check surrounding lines to
   confirm the cause.

The reader displays up to 200 lines or matching lines per page. **Earlier**
and **Later** move between pages. For large logs, **Previous part** and
**Next part** load separate sections to limit browser memory. Search and
error detection cover the loaded section. A long line may span two sections.
**Reconnect** resumes at the last received cursor if automatic retries fail.

## Retry or cancel

Writers can cancel a queued or running attempt. On a completed attempt,
**Rerun all** submits the pipeline again with the usual cache rules.
**Retry failed** executes the failed commands even if another run populated their cache.
It can reuse successful outputs from the prior attempt when
the job inputs and saved outputs still match. Missing or changed outputs
can cause additional jobs to run. Each rerun gets its own ID and a link
to its parent. The worker checks the target revision and approval again.

## Inspect test results and artifacts

Open **Tests** after a run finishes. Failures appear first. Search for a
case, suite, class, report path or job, or sort by duration. Total test
time adds case durations, which can overlap during parallel execution.

**History** shows prior matching outcomes, newest first. ZipCI compares
the job's report path, suite, class and case name across up to ten earlier
successful or failed runs on that branch or the same PR. Duplicate case
identifiers can prevent matching. **Flaky** means a case both passed and
failed in the comparison window. Check for code changes before treating it
as intermittent. Expand **Report warnings** to check for incomplete data.

Open **Artifacts** to search by job or path, sort by size and download
individual files. The server limits downloads to 32 MiB per file. Treat
downloaded files and log content as untrusted project output.

After the [repository retention window](github-integration.md#operate-runs)
closes, the console marks logs, test results and artifacts as expired.
Job outcomes, timings, dependencies and retry links remain available.

## Deploy a successful branch run

Open **Deployments** in the header to see each environment's current
deployment and history. Use **Older** to find earlier records.

To deploy, open a successful branch run, choose **View deployment options**
and verify the repository, commit and environment. Deployment controls
depend on your permissions and whether the environment is busy.
**Request approval** waits for a different authorized reviewer. Reviewers
can approve or reject pending requests from the deployment history.

**Roll back** uses the environment's previous successful revision and
creates a new deployment under the same approval policy. Confirm the
deployment numbers before proceeding.

## Check the console locally

The server embeds the files in `web/` at compile time. Rebuild the server
after changing them. For offline UI checks, run the browser tests directly.

```sh
python3 tests/test_console.py
```

Set `CHROME` to a Chromium or Chrome executable if discovery fails. The suite
uses a temporary browser profile, a loopback HTTP server, mocked API replies
and simulated log events. It needs no ZipCI credentials or worker.
