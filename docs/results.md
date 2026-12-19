# Run artifacts

Write files to `$ZIPCI_OUT` and run the pipeline with `--artifacts DIR`. Inspect the exported files locally.

```sh
zipci server results --artifacts DIR --json
zipci server results --artifacts DIR --download unit/report.xml > report.xml
```

Paths start with the job name. Downloads return raw bytes up to 32 MiB. The listing flags larger files and omits links and special files. It visits at most 4,096 entries, including directories, with at most 32 path components and 1,024 UTF-8 bytes per path. Warnings indicate skipped entries. A missing artifact directory produces an empty listing.
