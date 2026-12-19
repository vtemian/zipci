//! Terminal GitHub publication relies on the run and its saved check identity.
use super::{HISTORY, Ledger};
use anyhow::{Context, Result};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Config, Phase, Target, archive, checks};
    use std::fs;

    fn target(id: u64) -> Target {
        Target {
            sha: format!("{id:040x}"),
            review: None,
        }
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
