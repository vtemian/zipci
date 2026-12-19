//! Coalesce *misses*, never cache keys. One worker slot runs a short sequence
//! of independent leaf jobs. A declarative group is a trust boundary: members
//! must be safe to run sequentially in the same disposable guest.
use crate::{
    Blob, Inputs, Job, Pipeline, Prepared, Product, Run, Source,
    batch_guest::{Member, Outcome},
    blob_cache, explain, trace, wire, workers,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::PathBuf,
    time::{Duration, Instant},
};

pub(super) type Choice<'a> = (std::cmp::Reverse<(u32, u64)>, &'a String);
const MAX_BATCH: usize = 6;
const MAX_MANIFEST: usize = 8 * 1024 * 1024;

fn estimate((std::cmp::Reverse((_, duration)), _): Choice<'_>) -> u64 {
    duration
}

pub(super) struct Ticket<'a> {
    pub name: &'a String,
    pub job: &'a Job,
    pub selected: blob_cache::Selection<'a, 'a>,
    pub item: Prepared,
    pub lock: Option<File>,
    pub reason: explain::Finding,
}

pub(super) struct Delivered {
    pub output: PathBuf,
    pub reply: wire::Reply,
    pub duration: Duration,
}

pub(super) struct Completed<'a> {
    pub name: &'a String,
    pub reason: explain::Finding,
    pub result: Result<Product>,
    pub duration: Duration,
}

// Keep two waves of work to account for timing variance. With no spare
// parallelism, serializing several misses would delay the critical path.
fn width(count: usize, slots: usize) -> usize {
    if slots == 1 {
        count.min(MAX_BATCH)
    } else {
        count.div_ceil(2 * slots).clamp(1, MAX_BATCH)
    }
}

pub(super) struct Planner<'a> {
    pipeline: &'a Pipeline,
    parents: BTreeSet<&'a String>,
    // A planning hint only. Actual dispatch repeats lookup under the key lock.
    misses: BTreeMap<&'a String, bool>,
    slots: usize,
}

impl<'a> Planner<'a> {
    pub fn new(pipeline: &'a Pipeline, slots: usize) -> Self {
        Self {
            pipeline,
            parents: pipeline.jobs.values().flat_map(|j| &j.needs).collect(),
            misses: BTreeMap::new(),
            slots,
        }
    }

    pub fn peers(
        &mut self,
        first: Choice<'a>,
        waiting: &BTreeSet<Choice<'a>>,
        mut miss: impl FnMut(&'a String, &'a Job) -> Result<bool>,
    ) -> Result<Vec<Choice<'a>>> {
        let job = &self.pipeline.jobs[first.1];
        if job.batch_group.is_none() || self.parents.contains(first.1) {
            return Ok(vec![]);
        }
        let mut ready = Vec::new();
        // Exact dependencies guarantee every candidate is ready in the same
        // immutable graph frontier as the first miss. Check hits just once.
        for &candidate in waiting.iter().rev() {
            let name = candidate.1;
            let other = &self.pipeline.jobs[name];
            if self.parents.contains(name)
                || job.batch_group != other.batch_group
                || job.needs != other.needs
                || job.profile != other.profile
                || job.auto_inputs != other.auto_inputs
                || job.bundles != other.bundles
            {
                continue;
            }
            let missing = match self.misses.entry(name) {
                std::collections::btree_map::Entry::Occupied(e) => *e.get(),
                std::collections::btree_map::Entry::Vacant(e) => *e.insert(miss(name, other)?),
            };
            if missing {
                ready.push(candidate);
            }
        }
        let size = width(ready.len() + 1, self.slots);
        let mut seconds = job.timeout_secs;
        let mut ms = estimate(first);
        // Pair earlier jobs with short ones. Leaf critical-path ranks are
        // historical durations (1 ms until measured). Never bundle a known
        // long tail or exceed the one-day worker transport limit.
        ready.sort_by_key(|&pick| estimate(pick));
        Ok(ready
            .into_iter()
            .filter(|pick| {
                let next = &self.pipeline.jobs[pick.1];
                if seconds + next.timeout_secs > 86400 || ms.saturating_add(estimate(*pick)) > 60000
                {
                    return false;
                }
                seconds += next.timeout_secs;
                ms += estimate(*pick);
                true
            })
            .take(size - 1)
            .collect())
    }
}

fn command(job: &Job) -> String {
    if job.auto_inputs {
        trace::command(&job.command)
    } else {
        job.command.clone()
    }
}

pub(super) fn probe(
    run: &Run<'_>,
    name: &str,
    job: &Job,
    inputs: &Inputs<'_>,
    done: &BTreeMap<String, Product>,
) -> Result<Prepared> {
    Prepared::new(
        name,
        job,
        run.options.executor(job, run.vm)?,
        run.options.observer,
        inputs,
        done,
    )
}

fn result_frames(root: &std::path::Path, count: usize, capture: bool) -> Result<Vec<Delivered>> {
    // All frames must be present and correctly framed before publishing any
    // individual result. wire::receive_files already enforces paths and sizes.
    ensure!(
        fs::read_dir(root)?.count() == count,
        "wrong batch result count"
    );
    (0..count)
        .map(|i| {
            let dir = root.join(i.to_string());
            let meta = dir.join("result.json");
            ensure!(
                meta.metadata()?.len() <= 2 * 1024 * 1024,
                "oversized batch outcome"
            );
            let outcome: Outcome = serde_json::from_slice(&fs::read(meta)?)?;
            let output = dir.join("outputs");
            let failed_outputs = outcome.code != 0 && output.try_exists()?;
            ensure!(
                !failed_outputs || capture,
                "unexpected failed batch outputs"
            );
            fs::create_dir_all(&output)?;
            ensure!(
                fs::read_dir(&dir)?.count() == 2,
                "unexpected batch result files"
            );
            ensure!(
                outcome.log.len() <= wire::LOG_LIMIT as usize * 3
                    && outcome.elapsed_ms <= 86_400_000 + 60_000,
                "invalid batch outcome"
            );
            if crate::benchmark::enabled() {
                if let Some(timings) = outcome.timings_us {
                    eprintln!(
                        "batch member timings (us): {}",
                        serde_json::to_string(&timings)?
                    );
                }
            }
            Ok(Delivered {
                output,
                reply: wire::Reply {
                    failed_outputs,
                    code: outcome.code,
                    log: outcome.log,
                },
                duration: Duration::from_millis(outcome.elapsed_ms),
            })
        })
        .collect()
}

pub(super) struct Batch<'a> {
    union: Vec<&'a Blob>,
    manifest: Vec<u8>,
    extra: Vec<(wire::Entry, Source<'a>)>,
    timeout: Duration,
}

impl Batch<'_> {
    fn extras(&self) -> Vec<(wire::Entry, Source<'_>)> {
        let mut files = self.extra.clone();
        files.push((
            wire::Entry {
                path: "deps/.zipci/batch.json".into(),
                size: self.manifest.len() as u64,
                executable: false,
            },
            Source::Observer(&self.manifest),
        ));
        files
    }
}

fn fits(entries: &[wire::Entry]) -> bool {
    wire::validate_entries(entries).is_ok() && wire::send(&mut std::io::sink(), &entries).is_ok()
}

impl Run<'_> {
    pub(super) fn prepare_batch<'a>(&'a self, tasks: &[Ticket<'a>]) -> Result<Option<Batch<'a>>> {
        if tasks.len() < 2 {
            return Ok(None);
        }
        let first = &tasks[0];
        let mut files: BTreeMap<&str, &Blob> = BTreeMap::new();
        for t in tasks {
            for b in t.selected.blobs {
                files.insert(&b.entry.path, b);
            }
        }
        let union: Vec<_> = files.values().copied().collect();
        let mut members = Vec::new();
        let mut timeout = Duration::ZERO;
        for t in tasks {
            let command = command(t.job);
            if command.len() >= 128 * 1024 {
                return Ok(None);
            }
            let input = t.selected.blobs;
            let omit = files
                .keys()
                .filter(|p| {
                    input
                        .binary_search_by(|b| b.entry.path.as_str().cmp(p))
                        .is_err()
                })
                .map(|p| p.to_string())
                .collect();
            members.push(Member {
                command,
                omit,
                timeout_secs: t.job.timeout_secs,
            });
            timeout += Duration::from_secs(t.job.timeout_secs);
        }
        let manifest = serde_json::to_vec(&members)?;
        if manifest.len() > MAX_MANIFEST {
            return Ok(None);
        }
        let helper = self
            .options
            .batch_helper
            .context("missing guest batch helper")?
            .verified_bytes()?;
        let mut extra = self.options.extras(first.job)?;
        extra.push((
            wire::Entry {
                path: "deps/.zipci/batch-runner".into(),
                size: helper.len() as u64,
                executable: true,
            },
            Source::Observer(helper),
        ));
        let batch = Batch {
            union,
            manifest,
            extra,
            timeout,
        };
        // Plan against the real wire header and payload, including artifacts,
        // before any command runs. Transfer validates again at send time.
        let entries: Vec<_> =
            crate::transfer_files(&batch.union, &first.item.deps, &batch.extras())?
                .into_iter()
                .map(|(entry, _)| entry)
                .collect();
        Ok(fits(&entries).then_some(batch))
    }

    fn combined(
        &self,
        tasks: &[Ticket<'_>],
        worker: Option<&workers::Worker>,
        out: &std::path::Path,
        batch: Batch<'_>,
    ) -> Result<Vec<Delivered>> {
        let first = &tasks[0];
        let extra = batch.extras();
        let timeout = batch.timeout;
        // The helper clears its environment before it launches each member.
        let cmd = if crate::benchmark::enabled() {
            r#"ZIPCI_BENCHMARK_METRICS=1 exec "$ZIPCI_DEPS/.zipci/batch-runner" batch-guest"#
        } else {
            r#"exec "$ZIPCI_DEPS/.zipci/batch-runner" batch-guest"#
        };
        let selected = first.selected.cache.select(&batch.union);
        let executor = self.options.executor(first.job, self.vm)?;
        let disk = worker.is_none().then(|| executor.source_disk()).flatten();
        let mut send = |s: &mut dyn std::io::Write| {
            crate::transfer(self.repo, selected, &first.item.deps, &extra, disk, s)
        };
        let names: Vec<_> = tasks.iter().map(|t| t.name.as_str()).collect();
        let mut logs = crate::live::Output::local(&names);
        let reply = match worker {
            Some(w) => w
                .bind(first.job.profile.as_deref(), executor.identity())
                .execute(cmd, timeout, out, &mut send, &mut logs)?,
            None => executor.execute(cmd, timeout, out, &mut |s| send(s), &mut logs)?,
        };
        ensure!(
            reply.code == 0,
            "batch helper exited {}: {}",
            reply.code,
            reply.log.escape_debug()
        );
        result_frames(out, tasks.len(), logs.failed_outputs())
    }

    pub(super) fn dispatch<'a>(
        &self,
        mut tasks: Vec<Ticket<'a>>,
        worker: Option<&workers::Worker>,
        batch: Option<Batch<'_>>,
    ) -> Vec<Completed<'a>> {
        let start = Instant::now();
        if tasks.len() == 1 {
            let t = tasks.pop().unwrap();
            let result = self.job(t.name, t.job, t.selected, t.item, t.lock, worker);
            return vec![Completed {
                name: t.name,
                result,
                reason: t.reason,
                duration: start.elapsed(),
            }];
        }
        for task in &tasks {
            eprintln!("{}: start", task.name);
        }
        let delivery = (|| -> Result<_> {
            let stage = tempfile::Builder::new()
                .prefix("batch-")
                .tempdir_in(self.scratch)?;
            let out = stage.path().join("outputs");
            fs::create_dir(&out)?;
            Ok((
                self.combined(
                    &tasks,
                    worker,
                    &out,
                    batch.context("missing prepared batch")?,
                )?,
                stage,
            ))
        })();
        // Keep the staging tree and all locks alive through validation. A
        // transport error cannot be retried: commands may have already run.
        match delivery {
            Ok((frames, _stage)) => tasks
                .into_iter()
                .zip(frames)
                .map(|(t, f)| {
                    let duration = f.duration;
                    let result = self.finish(t.name, t.job, t.selected, &t.item, f);
                    Completed {
                        name: t.name,
                        reason: t.reason,
                        result,
                        duration,
                    }
                })
                .collect(),
            Err(e) => tasks
                .into_iter()
                .map(|t| Completed {
                    name: t.name,
                    reason: t.reason,
                    result: Err(anyhow::anyhow!("batch execution: {e:#}")),
                    // We only know the shared batch wall time.
                    duration: Duration::ZERO,
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Reverse;

    #[test]
    fn accept_failure_artifacts_only_when_requested_and_keep_member_failed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("0");
        fs::create_dir_all(dir.join("outputs"))?;
        fs::write(dir.join("outputs/report"), "details")?;
        fs::write(
            dir.join("result.json"),
            r#"{"code":7,"elapsed_ms":1,"log":""}"#,
        )?;
        assert!(result_frames(root.path(), 1, false).is_err());
        let received = result_frames(root.path(), 1, true)?;
        assert_eq!(received[0].reply.code, 7);
        assert!(received[0].reply.failed_outputs);
        assert_eq!(fs::read(received[0].output.join("report"))?, b"details");
        Ok(())
    }

    #[test]
    fn oversized_union_falls_back_before_dispatch() {
        let entry = |path: &str| wire::Entry {
            path: path.into(),
            executable: false,
            size: wire::MAX_BYTES / 2 + 1,
        };
        let files = [entry("src/a"), entry("src/b")];
        assert!(fits(&files[..1]) && fits(&files[1..]));
        assert!(!fits(&files));
        let long = (0..2200)
            .map(|i| wire::Entry {
                path: format!("src/{i:04}/{}", "x".repeat(4000)),
                executable: false,
                size: 1,
            })
            .collect::<Vec<_>>();
        assert!(wire::validate_entries(&long).is_ok());
        assert!(!fits(&long));
    }

    fn fixture() -> Pipeline {
        let text = (0..8)
            .map(|i| {
                format!("[jobs.j{i}]\ninputs=[]\ncommand='true'\ncache=true\nbatch_group='unit'\n")
            })
            .collect::<String>();
        Pipeline::parse(&text).unwrap()
    }

    fn choices(p: &Pipeline) -> BTreeSet<Choice<'_>> {
        p.jobs.keys().map(|name| (Reverse((0, 1)), name)).collect()
    }

    #[test]
    fn cold_packs_leave_parallel_work_and_sparse_misses_stay_separate() -> Result<()> {
        let p = fixture();
        let mut jobs = choices(&p);
        let seed = jobs.pop_first().unwrap();
        let mut planner = Planner::new(&p, 2);
        let all = planner.peers(seed, &jobs, |_, _| Ok(true))?;
        assert_eq!(all.len(), 1);
        assert!(
            Planner::new(&p, 2)
                .peers(seed, &jobs, |n, _| Ok(n == "j4"))?
                .is_empty()
        );
        assert!(
            Planner::new(&p, 8)
                .peers(seed, &jobs, |_, _| Ok(true))?
                .is_empty()
        );
        assert_eq!(
            Planner::new(&p, 1)
                .peers(seed, &jobs, |_, _| Ok(true))?
                .len(),
            MAX_BATCH - 1
        );
        Ok(())
    }

    #[test]
    fn eligibility_never_probes_another_environment_or_a_producer() -> Result<()> {
        let mut p = fixture();
        let get = |i: usize| format!("j{i}");
        p.jobs.get_mut("j1").unwrap().batch_group = Some("other".into());
        p.jobs.get_mut("j2").unwrap().needs = vec![get(3)];
        p.jobs.get_mut("j4").unwrap().profile = Some("small".into());
        p.jobs.get_mut("j5").unwrap().auto_inputs = true;
        p.jobs
            .get_mut("j6")
            .unwrap()
            .bundles
            .insert("tool".into(), "f".repeat(64));
        p.validate()?;
        let mut jobs = choices(&p);
        let seed = jobs.pop_first().unwrap();
        let mut planner = Planner::new(&p, 1);
        let peers = planner.peers(seed, &jobs, |name, _| {
            assert_eq!(name, "j7");
            Ok(true)
        })?;
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].1, "j7");
        let parent = jobs.iter().copied().find(|c| c.1 == "j3").unwrap();
        assert!(
            planner
                .peers(parent, &jobs, |_, _| panic!("probed parent"))?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn history_and_deadlines_bound_a_batch() -> Result<()> {
        let mut p = fixture();
        p.jobs.get_mut("j7").unwrap().timeout_secs = 86_400;
        let mut jobs = choices(&p);
        let seed = jobs.pop_first().unwrap();
        let slow = jobs.pop_last().unwrap();
        let mut plan = Planner::new(&p, 1);
        let long = (Reverse((0, 60_001)), seed.1);
        assert!(plan.peers(long, &jobs, |_, _| Ok(true))?.is_empty());
        jobs.insert(slow);
        let peers = plan.peers(seed, &jobs, |_, _| Ok(true))?;
        assert!(!peers.is_empty() && !peers.contains(&slow));
        Ok(())
    }

    #[test]
    fn both_formats_enforce_explicit_cacheable_single_slot_groups() {
        let task =
            "tasks:\n  lint:\n    run: make lint\n    batch_group: checks\n    cache: true\n";
        let p = Pipeline::from_file("zipci.yml", task).unwrap();
        assert_eq!(p.jobs["lint"].batch_group.as_deref(), Some("checks"));
        for bad in [
            task.replace("cache: true", "cache: false"),
            task.replace("checks", "../../oops"),
            format!("{task}    slots: 2\n"),
            format!(
                "{task}    bundles:\n      batch-runner: '{}'\n",
                "1".repeat(64)
            ),
        ] {
            assert!(Pipeline::from_file("zipci.yml", &bad).is_err());
        }
    }
}
