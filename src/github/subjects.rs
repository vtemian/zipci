//! Read commit subjects from a trusted local Git repository.
use super::{HISTORY, git, valid_sha};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::Stdio,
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
            let subjects = lookup(&self.git_dir, &missing).unwrap_or_default();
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
}

// Read one SHA and NUL-delimited subject at a time. Drain long subjects without
// retaining the rest, so they cannot crowd out later commits on the same page.
fn read_subjects(
    mut input: impl BufRead,
    missing: &BTreeSet<&str>,
) -> io::Result<BTreeMap<String, String>> {
    let mut subjects = BTreeMap::new();
    let mut id = [0; 41];
    let mut raw = Vec::new();
    while !input.fill_buf()?.is_empty() {
        input.read_exact(&mut id)?;
        if id[40] != 0 {
            return Err(io::Error::other("invalid Git subject record"));
        }
        raw.clear();
        input.by_ref().take(1024).read_until(0, &mut raw)?;
        if !raw.ends_with(&[0]) {
            input.skip_until(0)?;
        }
        let Ok(sha) = std::str::from_utf8(&id[..40]) else {
            continue;
        };
        let title: String = String::from_utf8_lossy(&raw)
            .chars()
            .filter(|&c| !crate::client_api::unsafe_char(c))
            .take(200)
            .collect();
        if missing.contains(sha) && !title.trim().is_empty() {
            subjects.insert(sha.to_owned(), title);
        }
    }
    Ok(subjects)
}

pub(super) fn lookup(
    git_dir: &Path,
    missing: &BTreeSet<&str>,
) -> io::Result<BTreeMap<String, String>> {
    if missing.is_empty() || !missing.iter().all(|sha| valid_sha(sha)) {
        return Ok(BTreeMap::new());
    }
    let mut child = git()
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .arg("--git-dir")
        .arg(git_dir)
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
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped Git output");
    let result = read_subjects(BufReader::new(stdout), missing);
    if child.wait()?.success() {
        result
    } else {
        Ok(BTreeMap::new())
    }
}

#[test]
fn large_subject_does_not_consume_the_next_record() -> io::Result<()> {
    let first = "a".repeat(40);
    let second = "b".repeat(40);
    let output = format!("{first}\0{}\0{second}\0Next subject\0", "é".repeat(100_000));
    let wanted = BTreeSet::from([first.as_str(), second.as_str()]);
    let titles = read_subjects(output.as_bytes(), &wanted)?;
    assert_eq!(titles[&first], "é".repeat(200));
    assert_eq!(titles[&second], "Next subject");
    Ok(())
}
