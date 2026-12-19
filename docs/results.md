# Run artifacts

Write files to `$ZIPCI_OUT` and run the pipeline with `--artifacts DIR`. Inspect the exported files locally.

```sh
zipci server results --artifacts DIR --json
zipci server results --artifacts DIR --download unit/report.xml > report.xml
```

Paths start with the job name. Downloads return raw bytes up to 32 MiB. The listing flags larger files and omits links and special files. It visits at most 4,096 entries, including directories, with at most 32 path components and 1,024 UTF-8 bytes per path. Warnings indicate skipped entries. A missing artifact directory produces an empty listing.

## JUnit reports

Configure the test runner to write UTF-8 JUnit XML under `$ZIPCI_OUT`. For example, a pytest job can run `pytest --junitxml="$ZIPCI_OUT/junit.xml"`. In the JSON response, `tests.cases` contains each test's job, report path, suite, class, name, status and duration in milliseconds. Errors count as failures. Total duration sums individual times and may exceed wall time. Missing times count as zero. The summary omits test output and failure text. The original XML remains a downloadable artifact.

ZipCI scans up to 128 XML files, 2 MiB per file, 8 MiB total and 4,096 cases per attempt. Malformed and oversized reports generate warnings. The parser rejects DTDs. Reporting never changes the job verdict.

## Flaky tests

Supply up to ten earlier artifact directories from the same project, pipeline, ref and visibility scope, newest first.

```sh
zipci server results --artifacts now --previous last --previous older --json
```

Each current case has a `history` of earlier outcomes for its job, report path, suite, class and name. Missing cases contribute no outcome. Duplicate identifiers within one attempt are ambiguous and that observation is ignored. Duplicate current cases have no history. A case is marked `flaky` if it both passed and failed within the comparison window, including the current run. Skips are shown in history and do not count as a pass or failure. A change to the tested code can also explain mixed outcomes.
