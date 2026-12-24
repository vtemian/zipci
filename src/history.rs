//! Worker-local timing hints. History affects ordering only, never result keys.
use crate::{Pipeline, name_ok};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    time::Duration,
};

// Pipeline timeouts are capped at one day. Bound untrusted or corrupt hints too.
pub(crate) const MAX_MS: u64 = 86_400_000;

#[derive(Debug, Deserialize, Serialize)]
struct Timing {
    samples: u64,
    last_ms: u64,
    estimate_ms: u64,
}

fn path(state: &Path, name: &str) -> PathBuf {
    // Job names are case-sensitive even on a case-insensitive filesystem.
    let id = Sha256::digest(name.as_bytes());
    state.join("history-v1").join(format!("{id:x}.json"))
}

fn read(file: &Path) -> Option<Timing> {
    let meta = file.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 1024 {
        return None;
    }
    let sample: Timing = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
    (sample.samples > 0
        && (1..=MAX_MS).contains(&sample.last_ms)
        && (1..=MAX_MS).contains(&sample.estimate_ms))
    .then_some(sample)
}

/// Record one successful execution, excluding cache lookups and scheduler wait.
/// Missing or unwritable history must never turn a successful job into a failure.
pub(crate) fn record(state: &Path, name: &str, elapsed: Duration) {
    if name_ok(name) {
        let ms = elapsed.as_millis().clamp(1, u128::from(MAX_MS)) as u64;
        let _ = update(&path(state, name), ms);
    }
}

fn update(file: &Path, ms: u64) -> io::Result<()> {
    let dir = file.parent().expect("timing file has a parent");
    fs::create_dir_all(dir)?;
    // Serialize the short read/modify/write across CLI processes. Readers
    // need no lock because the complete record is published by rename.
    let lock = File::options()
        .create(true)
        .append(true)
        .open(file.with_extension("lock"))?;
    // SAFETY: lock owns this descriptor until update returns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let prior = read(file);
    let sample = Timing {
        samples: prior
            .as_ref()
            .map_or(1, |old| old.samples.saturating_add(1)),
        last_ms: ms,
        // A 25% weight on the latest observation smooths occasional noisy runs.
        estimate_ms: prior.map_or(ms, |old| (old.estimate_ms * 3 + ms + 2) / 4),
    };
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serde_json::to_vec(&sample)?)?;
    tmp.persist(file)?;
    Ok(())
}

pub(crate) fn estimate(state: &Path, name: &str) -> Option<u64> {
    read(&path(state, name)).map(|sample| sample.estimate_ms)
}

/// Estimates in milliseconds. Zero denotes an unmeasured job.
pub(crate) fn estimates(state: &Path, pipeline: &Pipeline) -> BTreeMap<String, u64> {
    pipeline
        .jobs
        .keys()
        .map(|name| {
            let estimate = estimate(state, name).unwrap_or_default();
            (name.clone(), estimate)
        })
        .collect()
}

/// Return each job's estimated remaining critical path, in milliseconds.
/// Parallel branches compete on their longest path. A join counts only once.
/// Give unobserved jobs one millisecond so a cold graph favors deeper chains.
pub(crate) fn order(pipeline: &Pipeline, state: &Path) -> BTreeMap<String, u64> {
    let times = estimates(state, pipeline);
    let Ok(topo) = pipeline.order() else {
        return times;
    };
    let mut rank = BTreeMap::<String, u64>::new();
    for name in topo.into_iter().rev() {
        let score = times[name].max(1) + rank.get(name).copied().unwrap_or_default();
        rank.insert(name.to_owned(), score);
        for dep in &pipeline.jobs[name].needs {
            let tail = rank.entry(dep.clone()).or_default();
            *tail = (*tail).max(score);
        }
    }
    rank
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diamond() -> Pipeline {
        Pipeline::parse(
            r#"
[jobs.root]
command = "a"
inputs = []
[jobs.left]
command = "b"
inputs = []
needs = ["root"]
[jobs.right]
command = "c"
inputs = []
needs = ["root"]
[jobs.join]
command = "d"
inputs = []
needs = ["left", "right"]
"#,
        )
        .unwrap()
    }

    #[test]
    fn cold_ranks_are_read_only_and_favor_deeper_paths() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("missing");
        let jobs = diamond();
        assert!(estimates(&state, &jobs).values().all(|&x| x == 0));
        let ranks = order(&jobs, &state);
        assert_eq!(ranks["root"], 3);
        assert_eq!(ranks["left"], ranks["right"]);
        assert_eq!(ranks["join"], 1);
        assert!(!state.exists());
    }

    #[test]
    fn longest_chain_uses_smoothed_success_times_and_excludes_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, ms) in [
            ("root", 10),
            ("left", 60),
            ("left", 100),
            ("right", 40),
            ("join", 5),
        ] {
            record(root, name, Duration::from_millis(ms));
        }
        let jobs = diamond();
        let ranks = order(&jobs, root);
        assert_eq!(estimates(root, &jobs)["left"], 70);
        assert_eq!(ranks["left"], 75);
        assert_eq!(ranks["right"], 45);
        assert_eq!(ranks["root"], 85);
    }

    #[test]
    fn malformed_history_is_replaced_and_write_failures_are_nonfatal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = path(root, "left");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "broken").unwrap();
        assert_eq!(estimates(root, &diamond())["left"], 0);
        record(root, "left", Duration::ZERO);
        record(&file, "left", Duration::from_secs(30));
        assert_eq!(estimates(root, &diamond())["left"], 1);
    }

    #[test]
    fn concurrent_updates_keep_complete_samples() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| record(root, "left", Duration::from_millis(12)));
            }
        });
        let sample = read(&path(root, "left")).unwrap();
        assert_eq!(
            (sample.samples, sample.last_ms, sample.estimate_ms),
            (8, 12, 12)
        );
    }
}
