//! Worker routing is an operator decision. A tracked pipeline can request a
//! named profile, never an SSH target, remote path or worker executable.
use crate::{Pipeline, name_ok, remote};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{collections::BTreeSet, fs, path::Path};

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct Worker {
    pub name: String,
    host: String,
    program: String,
    profile: String,
    profiles: Option<String>,
    input_cache: Option<String>,
    slots: usize,
}

impl Worker {
    pub fn bind<'a>(&'a self, named: Option<&'a str>, identity: &'a str) -> remote::Remote<'a> {
        remote::Remote {
            host: &self.host,
            program: &self.program,
            profile: &self.profile,
            profiles: self.profiles.as_deref(),
            input_cache: self.input_cache.as_deref(),
            named,
            identity,
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pool {
    workers: Vec<Worker>,
}
impl Pool {
    pub fn single(&self, name: &str) -> Result<&Worker> {
        ensure!(
            self.workers.len() == 1
                && self.workers[0].name == name
                && self.workers[0].host != "local",
            "expected one worker matching the connection name"
        );
        Ok(&self.workers[0])
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).context("reading worker inventory")?;
        ensure!(text.len() <= 1024 * 1024, "worker inventory exceeds 1 MiB");
        let pool: Self = toml::from_str(&text).context("reading worker inventory")?;
        pool.validate()?;
        Ok(pool)
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=64).contains(&self.workers.len()),
            "expected 1–64 workers"
        );
        let mut names = BTreeSet::new();
        for w in &self.workers {
            ensure!(
                name_ok(&w.name) && names.insert(&w.name),
                "invalid or duplicate worker name {:?}",
                w.name
            );
            ensure!(
                (1..=64).contains(&w.slots),
                "worker {} requires 1–64 slots",
                w.name
            );
            ensure!(
                w.input_cache.as_deref().is_none_or(remote::path_ok),
                "worker {} invalid input cache path",
                w.name
            );
            remote::validate(&w.host, &w.program, &w.profile, w.profiles.as_deref())
                .with_context(|| format!("invalid worker {}", w.name))?;
        }
        Ok(())
    }
    pub fn limit(&self) -> usize {
        self.workers.iter().map(|w| w.slots).sum::<usize>().min(64)
    }
    pub fn check(&self, pipeline: &Pipeline) -> Result<()> {
        for (name, job) in &pipeline.jobs {
            ensure!(
                self.workers.iter().any(
                    |w| w.slots >= job.slots && (job.profile.is_none() || w.profiles.is_some())
                ),
                "{name}: no worker supports this slot count and profile configuration"
            );
        }
        Ok(())
    }
}

// One scheduler owns the counters. Reservations happen after the cache lock
// and the second lookup. Every dispatched job releases its own reservation.
pub(crate) struct Capacity<'a> {
    inventory: &'a [Worker],
    used: Vec<usize>,
}
impl<'a> Capacity<'a> {
    pub fn new(pool: Option<&'a Pool>) -> Self {
        let inventory = pool.map_or(&[][..], |p| p.workers.as_slice());
        Self {
            inventory,
            used: vec![0; inventory.len()],
        }
    }

    pub fn available(&self, slots: usize, named: bool) -> Option<usize> {
        if self.inventory.is_empty() {
            return Some(0); // Default in-process executor uses the CLI slot budget.
        }
        self.inventory
            .iter()
            .enumerate()
            .filter(|(i, w)| w.slots - self.used[*i] >= slots && (!named || w.profiles.is_some()))
            .min_by_key(|(i, w)| (self.used[*i] * 4096 / w.slots, w.slots - self.used[*i]))
            .map(|(i, _)| i)
    }
    pub fn reserve(&mut self, index: usize, slots: usize) -> Option<&'a Worker> {
        let w = self.inventory.get(index)?;
        self.used[index] += slots;
        debug_assert!(self.used[index] <= w.slots);
        Some(w)
    }
    pub fn release(&mut self, index: usize, slots: usize) {
        if !self.inventory.is_empty() {
            self.used[index] -= slots;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const INVENTORY: &str = r#"
[[workers]]
name = "builder"
host = "build-1"
program = "/opt/bin/zipci"
profile = "/srv/default.toml"
profiles = "/srv/profiles"
slots = 3
[[workers]]
name = "small"
host = "build-2"
program = "/opt/bin/zipci"
profile = "/srv/default.toml"
slots = 1
"#;
    #[test]
    fn weighted_reservations_consider_worker_boundaries() -> Result<()> {
        let pool: Pool = toml::from_str(INVENTORY)?;
        pool.validate()?;
        assert_eq!(pool.limit(), 4);
        let mut cap = Capacity::new(Some(&pool));
        assert_eq!(cap.available(1, true), Some(0));
        assert_eq!(cap.available(1, false), Some(1));
        assert_eq!(cap.reserve(0, 2).unwrap().name, "builder");
        assert_eq!(cap.available(2, false), None);
        cap.reserve(1, 1);
        assert_eq!(cap.available(1, false), Some(0));
        cap.release(0, 2);
        assert_eq!(cap.available(3, true), Some(0));
        Ok(())
    }
    #[test]
    fn reject_ambiguous_admission_and_unsafe_ssh_configuration() {
        for bad in [
            INVENTORY.replace("small", "builder"),
            INVENTORY.replace("build-1", "-F"),
            INVENTORY.replace("build-1", "host;echo"),
            INVENTORY.replace("slots = 3", "slots = 0"),
            INVENTORY.replace("/opt/bin/zipci", "./zipci"),
            INVENTORY.replace("/opt/bin/zipci", "/opt/zipci && touch /tmp/unwanted"),
        ] {
            assert!(toml::from_str::<Pool>(&bad).unwrap().validate().is_err());
        }
    }
}
