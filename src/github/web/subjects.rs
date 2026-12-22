//! Resolve missing titles for local recordings without modifying the scheduler's ledger.
use crate::github::{HISTORY, commit_subject, git, valid_sha};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Mutex,
};

pub(super) struct Source {
    git_dir: PathBuf,
    cache: Mutex<BTreeMap<String, String>>,
}

fn untitled_sha(run: &Value) -> Option<&str> {
    if run["title"].as_str().is_some_and(|s| !s.trim().is_empty()) {
        return None;
    }
    run["target"]["sha"].as_str().filter(|s| valid_sha(s))
}

impl Source {
    pub(super) fn new(dir: PathBuf) -> Result<Self> {
        ensure!(
            dir.is_absolute(),
            "--record-source requires an absolute path"
        );
        // Use an explicit Git directory so a missing mirror never selects a parent repo.
        let dot_git = dir.join(".git");
        let git_dir = if dot_git.exists() { dot_git } else { dir };
        Ok(Self {
            git_dir,
            cache: Mutex::default(),
        })
    }

    // Called after authorization, in the same blocking task as the archive read.
    // Cache only hits so a later fetch by the scheduler can fill in missing commits.
    pub(super) fn fill(&self, runs: &mut [Value]) {
        let Ok(mut cache) = self.cache.lock() else {
            return;
        };
        let missing: BTreeSet<_> = runs
            .iter()
            .filter_map(untitled_sha)
            .filter(|sha| !cache.contains_key(*sha))
            .collect();
        if !missing.is_empty() {
            let subjects = self.lookup(&missing);
            if cache.len() + subjects.len() > HISTORY {
                cache.retain(|sha, _| runs.iter().any(|r| untitled_sha(r) == Some(sha.as_str())));
            }
            cache.extend(subjects);
        }
        for run in runs {
            if let Some(title) = untitled_sha(run).and_then(|sha| cache.get(sha)) {
                run["title"] = Value::String(title.clone());
            }
        }
    }

    fn lookup(&self, missing: &BTreeSet<&str>) -> BTreeMap<String, String> {
        let mut subjects = BTreeMap::new();
        let result = git()
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_NO_LAZY_FETCH", "1")
            .arg("--git-dir")
            .arg(&self.git_dir)
            .args([
                "log",
                "--no-walk=unsorted",
                "--ignore-missing",
                "--no-show-signature",
                "--no-notes",
                "-z",
                "--format=%H%x00%s",
            ])
            .args(missing)
            .arg("--")
            .output();
        let Ok(out) = result else { return subjects };
        if out.status.success() {
            // Missing objects can change the order and length of Git's output.
            let mut fields = out.stdout.split(|&b| b == 0);
            while let (Some(id), Some(raw)) = (fields.next(), fields.next()) {
                let Ok(sha) = std::str::from_utf8(id) else {
                    continue;
                };
                let title = commit_subject(raw);
                if missing.contains(sha) && !title.trim().is_empty() {
                    subjects.insert(sha.to_owned(), title);
                }
            }
        }
        subjects
    }
}
