# Compare ZipCI builds on one worker

Use this to check a change to the runner itself: build two or more `zipci` binaries, run the same workloads through each on one [KVM worker](snapshots.md) and compare. To measure your own pipeline with one build, [run a benchmark](benchmarks.md) instead.

The lab creates disposable Git repositories and a fresh state directory per trial under `--work`. It writes nothing else. It starts real Firecracker microVMs and never falls back to another runtime.

```sh
B=$(sudo scripts/lab-bundles.sh /srv/lab /srv/lab/bin/zipci-before /srv/lab/firecracker /srv/lab/kernel)
sudo python3 scripts/perf-lab.py \
  --variant before,/srv/lab/bin/zipci-before,$B \
  --variant after,/srv/lab/bin/zipci-after,$B \
  --work /srv/lab/work/run-1 --trials 5 > run-1.json
```

`scripts/lab-bundles.sh LAB ZIPCI FIRECRACKER KERNEL` builds two BusyBox snapshots under `LAB` with `ZIPCI` as the guest agent, and prints their profiles. It needs root, KVM, Firecracker v1.18.0, `mkfs.ext4`, a static BusyBox and about 1.3 GiB. Set `BUSYBOX` when the static binary is not `/usr/bin/busybox`. The script refuses to replace a bundle that exists.

The bundles are readable by root only, so run the lab as root too. Use copies of the Firecracker binary and kernel, a directory no service reads, and a worker whose other tenants can spare the CPU.

Each `--variant` is `LABEL,ZIPCI,SMALL_PROFILE,BIG_PROFILE`. Give every variant the same two profiles unless the change is in the guest. The small profile has one vCPU and 128 MiB. The big one has two vCPUs, 1,024 MiB and a 700 MiB temporary filesystem for outputs. Keep `--work` on a filesystem with room for about 1 GiB.

## What each workload measures

| Workload | Shape | Phases |
| --- | --- | --- |
| `restore` | 24 independent jobs that copy one small file | cold, warm |
| `concurrent` | Four processes run `restore` at once on one empty state | 4-writers-cold |
| `shared-restore` | `restore` with `--shared-cache` | publish, import into an empty state, warm |
| `graph` | 240 jobs in six layers, each needing two results from the layer above | cold, warm, unrelated edit, leaf edit, root edit, repeat |
| `artifact` | One 128 MiB file through Git, a producer, the cache and a consumer | cold, warm, consumer edit, repeat |
| `shared-artifact` | `artifact` with `--shared-cache` | publish, import, warm |
| `inputs` | Eight jobs that each select the same 4,000 files | cold, warm, one-file edit, repeat |
| `outputs` | Eight jobs with a 48 MiB result each, and one small unrelated job | cold, warm, note edit, repeat |

Cold means an empty ZipCI state. Git objects, the snapshot and the page cache stay as they are. `--jobs` sets the slots per run and defaults to four.

Select workloads with `--only`, once per name: `restore`, `graph`, `artifact`, `inputs`, `outputs`, `concurrent` or `shared`. `shared` runs both `shared-restore` and `shared-artifact`.

## What the lab checks

A faster build that changes a result is a failure, so the run stops with an error when any of these differ.

- The number of jobs executed in each phase, against the count the workload defines.
- The artifact digests of one build across trials.
- The artifact digests of all builds for the same phase.
- A shared cache import that executes a job, or a warm repeat that does.

## Read the result

Variants alternate order between trials and run back to back inside each trial, so drift on the host reaches all of them. Before each sequence the lab waits until at most `--max-busy` of the CPU time is in use, 25% by default. After `--patience` seconds it measures anyway. The load is sampled once, before the first phase of a sequence, and recorded as `host_busy` on every sample of that sequence. `busy_samples` in the summary counts the samples whose sequence started above the limit. On a shared host, compare the minimum as well as the median.

`summary` has one row per workload, phase and variant with `median_ms`, `min_ms`, `max_ms`, `retries` and `phase_median_ms`. Wall time covers one `zipci run` process from start to exit.

`phase_median_ms` comes from `benchmark.phases` in the run report, which ZipCI adds when `ZIPCI_BENCHMARK_METRICS=1`. Each entry is the total host time spent in that phase and how often it ran. Jobs overlap, so a total can exceed the wall time.

| Phase | Covers |
| --- | --- |
| `git_rev_parse`, `git_ls_tree`, `pipeline_config`, `selections` | Reading the commit, its file list and the pipeline |
| `lookup`, `cache_verify` | Finding a result and hashing it. `lookup` includes `cache_verify` |
| `vm_spawn`, `vm_snapshot_load`, `vm_handshake` | Starting Firecracker, loading the snapshot and reaching the guest |
| `vm_send`, `input_manifest`, `input_send` | Sending the request and the input files. `vm_send` includes `input_send` |
| `vm_wait`, `vm_receive`, `vm_teardown` | Waiting for the command, receiving outputs and killing the VM. Since `487599c` the wait for the killed process happens off the job slot and is not counted |
| `output_digest`, `output_store`, `shared_publish` | Hashing and storing the result |
| `guest_read`, `guest_materialize`, `guest_command` | Time inside the guest, from its own report |

With metrics enabled, a retried VM start also prints its stage, the error and the last line of the Firecracker log.

## Measured on 2026-12-24

One worker with a Ryzen 5 3600 (12 threads), 62 GiB, Linux 6.8.0-60, ext4 and Firecracker v1.18.0. Nine static `x86_64-unknown-linux-musl` builds ran with `--jobs 4`, five trials each, on the same two snapshots. The guest agent in both snapshots is the `694a3be` build.

**The worker was never idle.** Other tenants kept it between 43% and 100% busy, 87% at the median, so every sample started above the 25% limit. Read differences under about 15% as noise. The minimum is the better estimate of what a build can do.

Wall time of one `zipci run` in milliseconds, as median (minimum).

| Workload | Phase | Jobs run | v0.2.1 `694a3be` | Cache fixes `8da10c8` | All changes `901136d` |
| --- | --- | ---: | ---: | ---: | ---: |
| restore | cold | 24 | 361 (334) | 368 (314) | 189 (145) |
| restore | warm | 0 | 14.5 (10.8) | 12.2 (11.4) | 9.9 (8.8) |
| concurrent | 4-writers-cold | 24 | 257 (204) | 224 (213) | 186 (149) |
| shared-restore | publish | 24 | 380 (343) | 375 (336) | 227 (127) |
| shared-restore | import | 0 | 25.0 (23.4) | 24.6 (17.5) | 19.9 (18.0) |
| shared-restore | warm | 0 | 16.3 (15.3) | 15.9 (13.6) | 10.5 (6.6) |
| graph | cold | 240 | 3,446 (3,192) | 3,714 (3,356) | 1,998 (1,608) |
| graph | warm | 0 | 64.3 (44.9) | 67.1 (55.8) | 41.9 (35.3) |
| graph | unrelated | 0 | 53.1 (45.9) | 70.3 (62.5) | 38.1 (35.5) |
| graph | leaf-edit | 1 | 116 (109) | 126 (101) | 73.9 (61.3) |
| graph | root-edit | 21 | 475 (438) | 458 (427) | 279 (189) |
| graph | repeat | 0 | 53.0 (47.0) | 64.6 (60.7) | 39.0 (28.3) |
| artifact | cold | 2 | 2,783 (2,071) | 2,082 (1,709) | 2,374 (1,766) |
| artifact | warm | 0 | 107 (101) | 106 (95.2) | 112 (102) |
| artifact | consumer-edit | 1 | 982 (789) | 761 (647) | 827 (515) |
| artifact | repeat | 0 | 103 (99.0) | 109 (95.8) | 104 (96.3) |
| shared-artifact | publish | 2 | 2,976 (2,401) | 2,769 (2,031) | 2,808 (2,002) |
| shared-artifact | import | 0 | 437 (392) | 419 (392) | 449 (392) |
| shared-artifact | warm | 0 | 307 (294) | 292 (284) | 105 (95.3) |
| inputs | cold | 8 | 966 (842) | 1,064 (951) | 724 (654) |
| inputs | warm | 0 | 24.1 (16.0) | 20.3 (16.2) | 19.9 (18.4) |
| inputs | one-file-edit | 8 | 995 (691) | 993 (934) | 631 (589) |
| inputs | repeat | 0 | 24.5 (21.5) | 22.7 (21.7) | 20.9 (16.2) |
| outputs | cold | 9 | 1,658 (1,568) | 1,776 (1,606) | 1,592 (1,508) |
| outputs | warm | 0 | 307 (287) | 306 (300) | 101 (87.1) |
| outputs | note-edit | 1 | 366 (353) | 373 (344) | 120 (109) |
| outputs | repeat | 0 | 307 (271) | 296 (291) | 90.5 (88.2) |

All nine builds executed the expected jobs in every phase and produced identical artifacts. The cache fixes in `8da10c8` change which results may be reused and cost nothing measurable. A separate pass of 60 alternating warm `graph` runs per build gave a median of 49.4 ms for `694a3be`, 48.1 ms for `8da10c8` and 22.9 ms for `901136d`.

Each build adds one change to the one above it.

| Commit | Change | Measured where it applies | Before (ms) | After (ms) |
| --- | --- | --- | ---: | ---: |
| `487599c` | Do not hold a job slot until a killed Firecracker has exited | `restore` cold, 24 VMs | 368 | 199 |
| `34f813f` | Queue Git blob requests and send inputs in 256 KiB writes | `inputs` cold, 8 × 4,000 files | 972 | 802 |
| `c724d72` | Poll for the API socket with a short backoff | `vm_snapshot_load` per VM in `restore` | 9.0 | 6.0 |
| `f7c0e43` | Publish a warm hit without rehashing the shared entry | `shared-artifact` warm | 304 | 115 |
| `d59fba7` | Keep Git blob readers between jobs | `input_send` per job in `graph` cold | 5.2 | 1.3 |
| `0ae15cd` | Write the report in one call | `graph` warm, 240 hits | 74.5 | 37.6 |
| `901136d` | Verify ready cached results on several threads | `outputs` warm, 8 × 48 MiB | 300 | 101 |

The reader change moves time more than it removes it. A restored guest is not ready for its inputs any sooner, so `vm_wait` grows by most of what `input_send` saves, and the wall time of `graph` cold stays within noise. The report was costing one system call per JSON token, 26,519 writes for 240 jobs and 1,948 after.

Review changes landed after these measurements, in `5b8b68f`. A second run of five trials compared it with `694a3be` and `901136d` on a worker 85% busy at the median. It was level with `901136d` or faster in every phase and produced the same artifacts. Median wall time in milliseconds:

| Phase | `694a3be` | `901136d` | `5b8b68f` |
| --- | ---: | ---: | ---: |
| `restore` cold | 343 | 188 | 178 |
| `graph` cold | 3,142 | 1,834 | 1,865 |
| `graph` warm | 68.8 | 35.2 | 31.2 |
| `graph` root-edit | 424 | 249 | 215 |
| `inputs` cold | 996 | 746 | 724 |
| `outputs` warm | 295 | 99.4 | 94.2 |
| `shared-artifact` warm | 299 | 108 | 105 |

### What still costs time

- **A VM cycle is about 29 ms of host time** for a trivial job: 7.5 ms to load the snapshot, 4 ms to reach the guest, 15 ms until the command returns, of which the command itself takes 6 ms. This is Firecracker and the guest, not the scheduler.
- **A verified hit hashes the whole result**, about 0.75 ms per MiB. A warm run with a 128 MiB result takes 105 ms however fast the rest is.
- **A dependency travels into guest memory**, about 3.5 ms per MiB: 452 ms to send 128 MiB in `artifact` consumer-edit. The guest spends nearly all of that reading the bytes and writing them to pages it touches for the first time.
- **Some VM starts fail** on this worker with `Failure during vcpu run: Out of memory` from KVM and are restored again after 250 ms. Every build retried between one and six times in about 1,700 starts. A separate pass of 7,200 small VMs retried three times.

### Reproduce

```sh
cargo zigbuild --release --locked --target x86_64-unknown-linux-musl   # at each commit
B=$(sudo scripts/lab-bundles.sh "$LAB" "$LAB/bin/zipci-694a3be" "$LAB/inputs/firecracker" "$LAB/inputs/kernel")
sudo python3 scripts/perf-lab.py \
  --variant base,$LAB/bin/zipci-694a3be,$B --variant fixes,$LAB/bin/zipci-8da10c8,$B \
  --variant reap,$LAB/bin/zipci-487599c,$B --variant pipe,$LAB/bin/zipci-34f813f,$B \
  --variant poll,$LAB/bin/zipci-c724d72,$B --variant offer,$LAB/bin/zipci-f7c0e43,$B \
  --variant pool,$LAB/bin/zipci-d59fba7,$B --variant report,$LAB/bin/zipci-0ae15cd,$B \
  --variant ahead,$LAB/bin/zipci-901136d,$B \
  --work "$LAB/work/t7" --trials 5 --patience 8 > t7.json
```

The binaries measured have these SHA-256 prefixes: `694a3be` 89f4cd38ab47c421, `8da10c8` 9f2eb9a90091d0b9, `487599c` e821f1c4296d58dd, `34f813f` 870d58b7346f14e9, `c724d72` b0972f781aa30426, `f7c0e43` f1e8eb06d690b750, `d59fba7` e70faf823b3a21e9, `0ae15cd` 4aec27ead93be54a, `901136d` f87780c7436c4ff9. A rebuild will differ unless the toolchain matches.

[Back to ZipCI](../README.md)
