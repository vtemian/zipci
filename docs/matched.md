# Compare one workload across three runners

Run two independent Python suites on the same pair of trusted, public Git commits. `codec` checks streaming zlib round trips and damaged checksums. `records` checks Unicode, JSON and binary payloads. Each suite validates its own digest and emits a single `result.json`. All three definitions use Ubuntu 24.04's `/usr/bin/python3` and check for CPython 3.12.3.

Choose the initial [workload](../examples/matched/zipci.toml) commit as `BASE` and the commit adding the 65,536-byte codec boundary as `EDIT`. Resolve both to full SHAs. Verify that only `examples/matched/codec.py` changed and that the pipeline, workflow definitions and toolchain are identical.

| Phase | Revision | Expected suite cache hits |
| --- | --- | --- |
| `cold` | `BASE` | None |
| `change-1` | `EDIT` | `records` |
| `warm` | `EDIT` | `codec` and `records` |

## Measured on 2026-12-16

The workload at [a9dd66a](https://github.com/vtemian/zipci/commit/a9dd66acde26a4ff29ad0730baf9364f5bc483b5) and [the one-file edit](https://github.com/vtemian/zipci/commit/ff5e2a73f73ba98b4b78f107a3eaad5fd60a8208) passed all 27 runs. The collector verified all 36 downloaded result files against ZipCI's aggregate digests. The changed phase reused only `records`. Warm runs reused both suites.

Median elapsed time over three trials, in milliseconds.

| Phase | ZipCI | RWX | GitHub Actions |
| --- | ---: | ---: | ---: |
| Cold results | 2,090 | 16,277 | 18,000 |
| One suite changed | 1,500 | 1,589 | 14,000 |
| Warm | 9.2 | 138 | 14,000 |

ZipCI measured local CLI wall time including startup on a prepared Ubuntu 24.04 worker with a Ryzen 5 3600, a three-core CPU quota, two concurrent microVMs and two vCPUs per guest. Initial provisioning and repository fetch were outside the timer. RWX measured provider start to completion, with two CPUs and 4 GB per suite. GitHub measured workflow creation through final update, including queueing, checkout, caching and artifact upload on two public Ubuntu 24.04 runners. GitHub timestamps have one-second resolution. Neither hosted time includes invoking the client.

The three systems used different machines and timing boundaries. The incremental medians differed by just 89 ms between ZipCI and RWX. Three trials of two small suites cannot establish a general ranking. Try your own workload before estimating savings.

<details>
<summary>Trial data and public workflow runs</summary>

Each cell lists cold, changed and warm durations in milliseconds.

| Trial | ZipCI | RWX | GitHub Actions |
| --- | --- | --- | --- |
| 1 | 2089.74 / 1499.96 / 5.91 | 27455 / 18292 / 138 | [18000](https://github.com/vtemian/zipci/actions/runs/49821874887) / [14000](https://github.com/vtemian/zipci/actions/runs/49822000745) / [16000](https://github.com/vtemian/zipci/actions/runs/49822236877) |
| 2 | 1968.08 / 1489.80 / 9.91 | 14750 / 1589 / 120 | [19000](https://github.com/vtemian/zipci/actions/runs/49822333055) / [20000](https://github.com/vtemian/zipci/actions/runs/49822444204) / [12000](https://github.com/vtemian/zipci/actions/runs/49822567539) |
| 3 | 2548.72 / 1664.53 / 9.17 | 16277 / 1539 / 185 | [14000](https://github.com/vtemian/zipci/actions/runs/49822652302) / [11000](https://github.com/vtemian/zipci/actions/runs/49822751710) / [14000](https://github.com/vtemian/zipci/actions/runs/49822833229) |

Expected aggregate output SHA-256 values

- Base `64179d29bc3d96491f944f39726f68b0bfc2a178a133a65e1753f3919e0c1c5a`
- Edit and warm `e5c304fe6d7342bbc9778b2bead03017ea6acb80a3647380932bc0ac8843a4be`

</details>

## Run ZipCI

Use an Ubuntu profile with Python and capacity for two concurrent VMs. The benchmark allocates an empty private result cache for each trial.

```sh
zipci client benchmark --profile "$PROFILE" --jobs 2 --trials 3 \
  --pipeline examples/matched/zipci.toml --toolchain examples/matched/toolchain.json \
  --hardware "$HARDWARE" --rev "$BASE" --change "$EDIT" --json > /tmp/zip.json
```

## Run the providers

External runs can incur charges. Use a clean clone of the public repository. The RWX CLI can upload uncommitted changes including untracked files. Keep all evidence outside the checkout. Use the same GitHub dispatch branch throughout so its caches remain visible. Review both definitions before running any code.

For each trial set `SCOPE` to a **new** unique name such as a UUID. Keep it unchanged for that trial's three phases. With `SHA` set to the revision for each phase, run the following and wait for each provider to complete before its next phase.

```sh
gh workflow run matched.yml -f revision="$SHA" -f trial="$SCOPE"
rwx run .rwx/matched.yml --init commit-sha="$SHA" --init trial="$SCOPE" --wait
```

The [GitHub workflow](../.github/workflows/matched.yml) uses separate result caches keyed by trial, suite and selected file hashes. The [RWX definition](../.rwx/matched.yml) uses the trial environment variable and [input filters](https://www.rwx.com/docs/filtering-files). Both providers can reuse setup layers across trials. Cold refers only to the suite result caches.

Record the full elapsed time of each provider run including setup, queueing and upload. Use one consistent timing boundary, such as provider creation to completion. Keep the run IDs, raw timestamps, runner details and logs. Check each GitHub checkout's actual SHA and the **Run suite** versus **Verify cache hit** steps. The GitHub event SHA can identify the dispatch branch instead of the selected workload. Check RWX's clone ref and each suite's cache status with `rwx results "$RUN" --json`.

## Verify downloaded results

For each provider run, set `RUN` to its ID and use the relevant download command.

```sh
gh run download "$RUN" --dir "/tmp/gha/$RUN"
```

```sh
mkdir -p "/tmp/rwx/$RUN/codec" "/tmp/rwx/$RUN/records"
rwx artifacts download "$RUN" result --task codec --output "/tmp/rwx/$RUN/codec/result.json"
rwx artifacts download "$RUN" result --task records --output "/tmp/rwx/$RUN/records/result.json"
```

Write `/tmp/gha/metadata.json` and `/tmp/rwx/metadata.json` with the following shape. Replace every placeholder with observed data and include one row per phase per trial in ZipCI sample order. Use `github-actions` or `rwx` as the provider. Count only the two suites in `hits`.

```json
{
  "provider": "github-actions",
  "hardware": "<runner and CPU details>",
  "samples": [
    {
      "trial": 1,
      "phase": "cold",
      "scope": "<trial name>",
      "commit": "<full workload SHA>",
      "run_id": "<provider ID>",
      "wall_ms": 0,
      "passed": true,
      "hits": []
    }
  ]
}
```

```sh
python3 examples/matched/collect.py /tmp/zip.json /tmp/gha/metadata.json > /tmp/gha.json
python3 examples/matched/collect.py /tmp/zip.json /tmp/rwx/metadata.json > /tmp/rwx.json
zipci client benchmark --from /tmp/zip.json --compare /tmp/gha.json --compare /tmp/rwx.json --json
```

The importer recomputes ZipCI's artifact digests from the downloaded bytes. It checks revision, phase, scope, cache hits, runtime and output agreement. It carries forward the reviewed ZipCI workload fingerprint. Provider metadata and timing remain operator supplied. Include raw evidence, setup differences and timing resolution with any published result. This small CPU workload measures end-to-end feedback on the named hardware. It cannot establish performance for unrelated builds or identify how much of a timing gap came from hardware.

Run the offline tests with `python3.12 tests/test_matched.py`. They use a temporary toolchain file for the local interpreter.
