//! Terminal GitHub publication relies on the run and its saved check identity.
use super::{HISTORY, Ledger, Phase, Run, archive, checks};
use anyhow::{Context, Result};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

impl Ledger {
    pub(super) fn retire(&mut self) -> Result<Vec<u64>> {
        let mut retired = Vec::new();
        while self.runs.len() > HISTORY {
            // If all slots are in use, reject the enqueue before persisting
            // either the delivery ID or a check's rerequested flag.
            let i = self
                .runs
                .iter()
                .position(|r| !r.phase.active() && !r.status_pending)
                .context("queue full, waiting for GitHub status delivery")?;
            retired.push(self.runs.remove(i).id);
        }
        Ok(retired)
    }
}

/// Alternate queued builds and outstanding deliveries whenever both are ready.
/// Only scheduling hints are in memory. Restarting retries the recorded result.
#[derive(Default)]
pub(super) struct Schedule {
    delayed: BTreeMap<u64, Instant>,
    before: Option<u64>,
    last_was_retry: bool,
}

impl Schedule {
    pub(super) fn defer(&mut self, id: u64) {
        self.delayed
            .insert(id, Instant::now() + Duration::from_secs(60));
    }

    pub(super) fn pick(&mut self, q: &mut Ledger, app: Option<u64>) -> Result<Option<Run>> {
        let now = Instant::now();
        self.delayed.retain(|_, until| now < *until);
        let queued = q.runs.iter().position(|r| r.phase == Phase::Queued);
        if queued.is_none() || !self.last_was_retry {
            // Rotate newest to oldest, wrapping once. A slow build can outlast
            // the retry delay so picking the newest every time is unfair.
            let due = q
                .runs
                .iter()
                .filter(|r| {
                    !r.phase.active() && r.status_pending && !self.delayed.contains_key(&r.id)
                })
                .max_by_key(|r| (self.before.is_none_or(|id| r.id < id), r.id));
            if let Some(run) = due {
                self.before = Some(run.id);
                self.last_was_retry = true;
                return Ok(Some(run.clone()));
            }
        }
        let Some(index) = queued else {
            return Ok(None);
        };
        let run = &mut q.runs[index];
        run.phase = Phase::Running;
        run.started = Some(archive::now()?);
        run.check = app.map(|id| checks::Check::new(run.id, id)).transpose()?;
        self.last_was_retry = false;
        Ok(Some(run.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Config, Target};
    use std::fs;

    fn target(id: u64) -> Target {
        Target {
            sha: format!("{id:040x}"),
            review: None,
        }
    }

    #[test]
    fn busy_queue_and_repeated_failures_do_not_starve_other_deliveries() -> Result<()> {
        let mut q = Ledger {
            record_only: false,
            last_ping: None,
            repo: "demo/app".into(),
            branch: "main".into(),
            runs: vec![],
        };
        for id in 1..=7 {
            q.add(target(id), None, None, None)?;
            if id <= 3 {
                let run = q.get(id)?;
                run.phase = Phase::Failure;
                run.status_pending = true;
            }
        }
        let mut schedule = Schedule::default();
        for expected in [3, 4, 2, 5, 1, 6, 3, 7] {
            let item = schedule.pick(&mut q, Some(42))?.unwrap();
            assert_eq!(item.id, expected);
            if expected <= 3 {
                // All publications are eligible again by the next build.
                assert_eq!(item.phase, Phase::Failure);
                assert!(item.status_pending && item.started.is_none() && item.check.is_none());
            } else {
                assert_eq!(item.phase, Phase::Running);
                assert!(item.started.is_some() && item.check.is_some());
                q.get(expected)?.phase = Phase::Stale;
            }
        }
        for expected in [2, 1, 3] {
            assert_eq!(schedule.pick(&mut q, None)?.unwrap().id, expected);
            schedule.defer(expected);
        }
        assert!(schedule.pick(&mut q, None)?.is_none());
        // A restart forgets retry delays but never reopens a completed build.
        let recovered = Schedule::default().pick(&mut q, None)?.unwrap();
        assert_eq!(recovered.phase, Phase::Failure);
        assert!(recovered.status_pending && recovered.started.is_none());
        Ok(())
    }

    #[test]
    fn pending_deliveries_survive_rollover_and_apply_backpressure() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg: Config = toml::from_str(&format!(
            "repo='demo/app'\nbranch='main'\nlisten='127.0.0.1:8080'\nstate='{}'\nsecret_file='/unused'\ntoken_file='/unused'",
            root.path().display()
        ))?;
        cfg.update(|q| {
            for id in 1..=HISTORY as u64 {
                q.add(target(id), None, None, None)?;
                let run = q.get(id)?;
                run.phase = Phase::Success;
                run.status_pending = id != 3;
                run.status_sent = id == 3;
            }
            q.get(1)?.check = Some(checks::Check::new(1, 42)?);
            Ok(())
        })?;
        let next = cfg.update(|q| q.add(target(999), None, None, None))?;
        let path = root.path().join("runs.json");
        let before = fs::read(&path)?;
        let mut saved: Ledger = serde_json::from_slice(&before)?;
        assert_eq!(saved.runs.len(), HISTORY);
        assert!(saved.get(1)?.check.is_some());
        assert!(saved.get(1)?.status_pending && saved.get(2)?.status_pending);
        assert!(saved.get(3).is_err());
        assert_eq!(archive::detail(root.path(), 3)?["phase"], "success");
        assert_eq!(saved.get(next)?.phase, Phase::Queued);
        let push = serde_json::json!({"repository":{"full_name":"demo/app"},
            "ref":"refs/heads/main", "deleted":false, "after":target(1000).sha});
        let enqueue = || cfg.enqueue("push", "delivery", [1; 32], push.to_string().as_bytes());
        assert_eq!(enqueue(), 503);
        assert_eq!(fs::read(path)?, before);
        cfg.update(|q| {
            let run = q.get(1)?;
            run.status_sent = true;
            run.status_pending = false;
            Ok(())
        })?;
        assert_eq!(enqueue(), 202);
        assert_eq!(enqueue(), 204);
        assert_eq!(archive::detail(root.path(), next + 1)?["phase"], "queued");
        Ok(())
    }
}
