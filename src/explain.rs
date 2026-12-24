//! Best-effort local diagnostics. A hint never makes a cache decision or supplies
//! a path to the executor. Plans and hits do not write history.
use crate::{Executor, Inputs, Job, Prepared, Repository, mix, name_ok, path_ok, trace};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
};

const MAX_RECORD: u64 = 24 * 1024;
const MAX_DEPS: usize = 128;
const MAX_PATHS: usize = 16;
const MAX_DIFF: u64 = 512 * 1024;
const MAX_BASES: usize = 8;

fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    commit: String,
    key: String,
    tree: String,
    selection: String,
    command: String,
    timeout_secs: u64,
    runtime: String,
    bundles: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixture: Option<String>,
    observer: Option<String>,
    upstream: String,
    // Preserve names for a normal graph and only a digest for huge fan-ins.
    deps: Option<BTreeMap<String, String>>,
}

impl Record {
    fn read(path: &Path) -> io::Result<Self> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        if !path.parent().unwrap().symlink_metadata()?.is_dir()
            || !path.symlink_metadata()?.is_file()
        {
            return Err(invalid());
        }
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(invalid());
        }
        let mut bytes = vec![];
        file.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RECORD {
            return Err(invalid());
        }
        let value: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if !matches!(value.commit.len(), 40 | 64)
            || !value.commit.bytes().all(|b| b.is_ascii_hexdigit())
            || value
                .deps
                .as_ref()
                .is_some_and(|deps| deps.len() > MAX_DEPS || deps.keys().any(|key| !name_ok(key)))
        {
            return Err(invalid());
        }
        Ok(value)
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        if !dir.symlink_metadata()?.is_dir() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        let record = serde_json::to_vec(self)?;
        if record.len() as u64 <= MAX_RECORD {
            tmp.write_all(&record)?;
            tmp.persist(path)?;
        }
        Ok(())
    }
}

#[derive(Default, Serialize)]
struct Changes {
    added: Vec<String>,
    removed: Vec<String>,
    modified: Vec<String>,
}

#[derive(Default, Serialize)]
pub(crate) struct Finding {
    reasons: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    changes: Option<Changes>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    upstream: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    details_limited: bool,
    #[serde(skip)]
    update: Option<Box<(PathBuf, Record)>>,
}

impl Finding {
    pub(crate) fn simple(reason: &'static str) -> Self {
        Self {
            reasons: vec![reason],
            ..Self::default()
        }
    }

    pub(crate) fn announce(&self, name: &str) {
        if self.reasons == ["disabled"] {
            eprintln!("{name}: cache disabled");
        } else {
            let reasons = self.reasons.join(", ").replace('_', " ");
            eprintln!("{name}: cache miss ({reasons})");
        }
    }

    pub(crate) fn save(&self) {
        if let Some(update) = &self.update {
            let _ = update.1.write(&update.0);
        }
    }
}

// One bounded Git query per prior commit, shared by every job that needs it.
// Git stores executable mode changes as modifications. Renames are a removal
// plus an addition, matching the paths visible inside a restored VM.
fn diff(repo: &Repository, base: &str) -> Option<Vec<(char, String)>> {
    let mut child = repo
        .git()
        .env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "diff-tree",
            "-r",
            "-z",
            "--no-commit-id",
            "--name-status",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-relative",
            base,
            &repo.commit,
            "--",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
        .ok()?;
    let mut bytes = vec![];
    let result = child
        .stdout
        .take()?
        .take(MAX_DIFF + 1)
        .read_to_end(&mut bytes);
    if result.is_err() || bytes.len() as u64 > MAX_DIFF {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    if !child.wait().ok()?.success() {
        return None;
    }
    let mut fields = std::str::from_utf8(&bytes).ok()?.split_terminator('\0');
    let mut rows = vec![];
    while let Some(status) = fields.next() {
        let name = fields.next()?;
        if path_ok(name) {
            rows.push((status.chars().next()?, name.to_owned()));
        }
    }
    Some(rows)
}

type ChangedFiles = Option<Vec<(char, String)>>;

pub(crate) struct History<'a> {
    repo: &'a Repository,
    state: &'a Path,
    observer: Option<&'a trace::Observer>,
    // Only the scheduling thread consults this map. A running job takes its
    // own immutable Finding and installs its record after successful execution.
    diffs: RefCell<BTreeMap<String, ChangedFiles>>,
}

impl<'a> History<'a> {
    pub(crate) fn new(
        repo: &'a Repository,
        state: &'a Path,
        observer: Option<&'a trace::Observer>,
    ) -> Self {
        Self {
            repo,
            state,
            observer,
            diffs: RefCell::default(),
        }
    }

    fn paths(&self, previous: &str, job: &Job, finding: &mut Finding) {
        let mut cache = self.diffs.borrow_mut();
        if !cache.contains_key(previous) && cache.len() < MAX_BASES {
            cache.insert(previous.to_owned(), diff(self.repo, previous));
        }
        let Some(Some(rows)) = cache.get(previous) else {
            finding.details_limited = true;
            return;
        };
        let selectors: BTreeSet<_> = job.inputs.iter().map(String::as_str).collect();
        let excluded: BTreeSet<_> = job.exclude_inputs.iter().collect();
        let mut changes = Changes::default();
        for (kind, path) in rows {
            if excluded.contains(path) {
                continue;
            }
            if !selectors.contains(".")
                && !selectors.contains(path.as_str())
                && !path
                    .match_indices('/')
                    .any(|(i, _)| selectors.contains(&path[..i]))
            {
                continue;
            }
            if changes.added.len() + changes.removed.len() + changes.modified.len() == MAX_PATHS {
                finding.details_limited = true;
                break;
            }
            match kind {
                'A' => changes.added.push(path.clone()),
                'D' => changes.removed.push(path.clone()),
                _ => changes.modified.push(path.clone()),
            }
        }
        finding.changes = Some(changes);
    }

    pub(crate) fn miss(
        &self,
        name: &str,
        job: &Job,
        vm: &dyn Executor,
        inputs: &Inputs<'_>,
        item: &Prepared,
    ) -> Finding {
        let mut id = Sha256::new();
        mix(&mut id, self.repo.path.as_os_str().as_bytes());
        mix(&mut id, name.as_bytes());
        let path = self
            .state
            .join("explain-v1")
            .join(format!("{:x}.json", id.finalize()));
        let mut selection = Sha256::new();
        for path in &job.inputs {
            mix(&mut selection, path.as_bytes());
        }
        if !job.exclude_inputs.is_empty() {
            mix(&mut selection, b"\0exclude_inputs");
            for path in &job.exclude_inputs {
                mix(&mut selection, path.as_bytes());
            }
        }
        let mut upstream = Sha256::new();
        for (key, product) in &item.deps {
            mix(&mut upstream, key.as_bytes());
            mix(&mut upstream, product.digest.as_bytes());
        }
        let current = Record {
            commit: self.repo.commit.clone(),
            key: item.key.clone(),
            tree: inputs.root().into(),
            selection: format!("{:x}", selection.finalize()),
            command: digest(&job.command),
            fixture: job
                .fixture
                .as_ref()
                .map(|contract| digest(serde_json::to_vec(contract).unwrap_or_default())),
            timeout_secs: job.timeout_secs,
            runtime: digest(vm.identity()),
            bundles: digest(serde_json::to_vec(&job.bundles).unwrap_or_default()),
            observer: self
                .observer
                .filter(|_| job.auto_inputs)
                .map(|o| o.id.clone()),
            upstream: format!("{:x}", upstream.finalize()),
            deps: (item.deps.len() <= MAX_DEPS).then(|| {
                item.deps
                    .iter()
                    .map(|(key, value)| (key.clone(), value.digest.clone()))
                    .collect()
            }),
        };
        let mut finding = match Record::read(&path) {
            Ok(old) => self.compare(job, &old, &current),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Finding::simple("first_run"),
            Err(_) => Finding::simple("history_unavailable"),
        };
        finding.update = Some(Box::new((path, current)));
        finding
    }

    fn compare(&self, job: &Job, old: &Record, new: &Record) -> Finding {
        let mut out = Finding {
            previous_commit: Some(old.commit.clone()),
            ..Finding::default()
        };
        if old.key == new.key {
            out.reasons.push("result_missing");
            return out;
        }
        for (changed, why) in [
            (old.runtime != new.runtime, "runtime_changed"),
            (old.command != new.command, "command_changed"),
            (old.timeout_secs != new.timeout_secs, "timeout_changed"),
            (old.bundles != new.bundles, "bundles_changed"),
            (old.fixture != new.fixture, "fixture_changed"),
            (old.observer != new.observer, "observer_changed"),
        ] {
            if changed {
                out.reasons.push(why);
            }
        }
        if old.tree != new.tree {
            out.reasons.push("inputs_changed");
            if old.selection != new.selection {
                out.reasons.push("selection_changed");
                out.details_limited = true;
            } else {
                self.paths(&old.commit, job, &mut out);
            }
        }
        if old.upstream != new.upstream {
            out.reasons.push("upstream_changed");
            if let (Some(a), Some(b)) = (&old.deps, &new.deps) {
                for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                    if a.get(key) != b.get(key) {
                        out.upstream.push(key.clone());
                    }
                }
            } else {
                out.details_limited = true;
            }
        }
        if out.reasons.is_empty() {
            out.reasons.push("key_changed");
        }
        out
    }
}
