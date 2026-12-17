//! Choose an explicit partition at review time. Planning and execution never
//! consult these hints, so changes in local history cannot move cache keys.

use super::{Case, Job, Pipeline, Shards, history};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Clone, Copy, Serialize)]
pub(super) struct Budget {
    pub jobs: usize,
    pub setup_ms: u64,
    parallel_slot_ms: u64,
    pub unmeasured_jobs: usize,
}

#[derive(Serialize)]
pub(super) struct Decision {
    #[serde(flatten)]
    pub budget: Budget,
    pub count: usize,
    pub longest_ms: u64,
    score_ms: u64,
}

impl Budget {
    pub fn read(
        cfg: &BTreeMap<String, String>,
        pipeline: &Pipeline,
        members: &BTreeMap<String, String>,
        state: &Path,
    ) -> Result<Self> {
        let target = cfg
            .get("--target")
            .context("--shards auto requires --target")?;
        let jobs = cfg
            .get("--jobs")
            .and_then(|v| v.parse().ok())
            .filter(|n| (1..=64).contains(n))
            .context("--shards auto requires --jobs 1–64")?;
        let setup_ms = cfg
            .get("--setup-ms")
            .and_then(|v| v.parse().ok())
            .filter(|&n| n <= history::MAX_MS)
            .context("--shards auto requires --setup-ms 0–86400000")?;

        // Ancestors must finish first. Descendants must wait for this suite.
        // Only unrelated jobs compete with it for slots. Count expanded
        // children individually because only they have execution history.
        let order = pipeline.order()?;
        let mut before = BTreeSet::from([target.as_str()]);
        let mut after = before.clone();
        for &name in order.iter().rev() {
            if before.contains(name) {
                before.extend(pipeline.jobs[name].needs.iter().map(String::as_str));
            }
        }
        for &name in &order {
            if pipeline.jobs[name]
                .needs
                .iter()
                .any(|d| after.contains(d.as_str()))
            {
                after.insert(name);
            }
        }
        let mut parallel_slot_ms = 0;
        let mut unmeasured_jobs = 0;
        let mut record = |id: &str, name: &str| {
            if before.contains(name) || after.contains(name) {
                return;
            }
            if let Some(ms) = history::estimate(state, id) {
                parallel_slot_ms += ms * pipeline.jobs[name].slots as u64;
            } else {
                unmeasured_jobs += 1;
            }
        };
        let suites: BTreeSet<_> = members.values().collect();
        for name in pipeline.jobs.keys().filter(|n| !suites.contains(n)) {
            record(name, name);
        }
        for (id, name) in members {
            record(id, name);
        }
        Ok(Self {
            jobs,
            setup_ms,
            parallel_slot_ms,
            unmeasured_jobs,
        })
    }

    pub fn choose(self, job: &Job, cases: &[Case], plan: &mut Shards) -> Result<Decision> {
        ensure!(
            !plan.timings_ms.is_empty(),
            "--shards auto requires case timings from history, --timings or the pipeline"
        );
        let lanes = (self.jobs / job.slots).min(cases.len());
        ensure!(lanes > 0, "job needs more slots than --jobs");
        let slots = job.slots as u64;
        let capacity = self.jobs as u64;
        let mut best: Option<Decision> = None;
        for count in 1..=lanes {
            plan.count = count;
            let groups = plan.assign(cases)?;
            let longest_ms = self.setup_ms + groups.iter().map(|g| g.estimate_ms).max().unwrap();
            if longest_ms > job.timeout_secs * 1000 {
                continue;
            }
            let work_ms: u64 = groups.iter().map(|g| g.estimate_ms).sum();
            // Estimate the unavoidable slot cost once. Charge extra setups
            // even when idle lanes might hide them, favoring fewer VMs.
            let floor =
                (self.parallel_slot_ms + slots * (work_ms + self.setup_ms)).div_ceil(capacity);
            let extra = (slots * (count - 1) as u64 * self.setup_ms).div_ceil(capacity);
            let score_ms = longest_ms.max(floor) + extra;
            if best.as_ref().is_none_or(|b| score_ms < b.score_ms) {
                best = Some(Decision {
                    budget: self,
                    count,
                    longest_ms,
                    score_ms,
                });
            }
        }
        let best =
            best.context("no estimated partition fits the suite timeout and available slots")?;
        plan.count = best.count;
        Ok(best)
    }
}
