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
