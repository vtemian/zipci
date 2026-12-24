//! Optional, local observation index. Exact keys remain authoritative.
//! A record is reusable only with identical input topology and unchanged
//! content for every file opened in the successful execution.
use crate::{Blob, mix, path_ok};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const MARKER: &str = ".zipci-reads-v1";

fn regular(path: &Path) -> Result<fs::File> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "expected a regular file: {}",
        path.display()
    );
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    Ok(file)
}

pub fn fingerprint(path: &Path) -> Result<String> {
    let mut sha = Sha256::new();
    io::copy(&mut regular(path)?, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()))
}

// Pin one observer per invocation. Send the exact bytes used for its digest
// even if the host file is replaced after the pre-launch verification.
pub struct Observer {
    path: PathBuf,
    pub id: String,
    bytes: Vec<u8>,
}
impl Observer {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let path = match path {
            Some(p) => p.to_owned(),
            None => env::current_exe()?,
        };
        let file = regular(&path)?;
        let size = file.metadata()?.len();
        ensure!(
            size <= crate::wire::MAX_BYTES,
            "observer exceeds transfer limit"
        );
        let mut bytes = Vec::new();
        file.take(size + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 == size, "observer binary changed");
        Ok(Self {
            path,
            id: format!("{:x}", Sha256::digest(&bytes)),
            bytes,
        })
    }

    pub fn verified_bytes(&self) -> Result<&[u8]> {
        ensure!(
            fingerprint(&self.path)? == self.id,
            "observer binary changed"
        );
        Ok(&self.bytes)
    }
}

pub fn command(raw: &str) -> String {
    format!(
        "exec \"$ZIPCI_DEPS/.zipci/observer\" observe '{}'",
        raw.replace('\'', "'\\''")
    )
}

#[derive(Serialize, Deserialize)]
struct Trace {
    key: String,
    reads: BTreeMap<String, String>,
    // The artifact this execution produced. A key can later resolve to a
    // result imported from another worker, which this trace never observed.
    // Records written before this field existed carry no digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    digest: Option<String>,
}
impl Trace {
    fn observed(&self, key: &str, digest: &str) -> bool {
        self.key == key && self.digest.as_deref().is_none_or(|d| d == digest)
    }
}

pub fn index(base: &str, inputs: &[&Blob]) -> String {
    let mut h = Sha256::new_with_prefix(b"zipci:observed:v1");
    mix(&mut h, base.as_bytes());
    for b in inputs {
        mix(&mut h, b.entry.path.as_bytes());
        h.update(b.entry.size.to_le_bytes());
        h.update([u8::from(b.entry.executable)]);
    }
    format!("{:x}", h.finalize())
}
/// A reviewed content-only input can vary in size when unopened. Hash the
/// effective per-file policy, so redundant selectors and order don't matter.
/// A job using this mode must not depend on stat sizes of those files.
pub fn content_index(base: &str, inputs: &[&Blob], paths: &[String]) -> String {
    if paths.is_empty() {
        return index(base, inputs);
    }
    let selectors: BTreeSet<_> = paths.iter().map(String::as_str).collect();
    let all = selectors.contains(".");
    let mut h = Sha256::new_with_prefix(b"zipci:observed:content-only:v1");
    mix(&mut h, base.as_bytes());
    for blob in inputs {
        let name = blob.entry.path.as_str();
        let matched = all
            || selectors.contains(name)
            || name
                .match_indices('/')
                .any(|(i, _)| selectors.contains(&name[..i]));
        mix(&mut h, name.as_bytes());
        h.update([u8::from(blob.entry.executable), u8::from(matched)]);
        if !matched {
            h.update(blob.entry.size.to_le_bytes());
        }
    }
    format!("{:x}", h.finalize())
}

fn path(state: &Path, index: &str) -> PathBuf {
    state.join("observed-v1").join(index)
}

fn matching_trace(state: &Path, index: &str, inputs: &[&Blob]) -> Option<Trace> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    let file = regular(&path(state, index)).ok()?;
    if file.metadata().ok()?.len() > LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    if file.take(LIMIT + 1).read_to_end(&mut bytes).ok()? as u64 > LIMIT {
        return None;
    }
    let record: Trace = serde_json::from_slice(&bytes).ok()?;
    if record.key.len() != 64 || !record.key.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    for (name, oid) in &record.reads {
        let i = inputs.binary_search_by(|b| b.entry.path.cmp(name)).ok()?;
        if inputs[i].oid != *oid {
            return None;
        }
    }
    Some(record)
}

/// The key, the number of observed reads and the recorded artifact digest.
/// The caller must compare that digest with the entry the key resolves to.
pub fn lookup(
    state: &Path,
    index: &str,
    inputs: &[&Blob],
) -> Option<(String, usize, Option<String>)> {
    let record = matching_trace(state, index, inputs)?;
    Some((record.key, record.reads.len(), record.digest))
}

/// Seed a newly enabled policy only from the trace for this verified exact
/// result. A strict topology alone can identify results for other revisions.
pub fn promote(
    state: &Path,
    strict: &str,
    relaxed: &str,
    verified_key: &str,
    verified_digest: &str,
    inputs: &[&Blob],
) -> Result<bool> {
    if strict == relaxed {
        return Ok(false);
    }
    let Some(mut record) = matching_trace(state, strict, inputs) else {
        return Ok(false);
    };
    if !record.observed(verified_key, verified_digest) {
        return Ok(false);
    }
    record.digest = Some(verified_digest.to_owned());
    if matching_trace(state, relaxed, inputs).is_some_and(|current| {
        current.key == record.key
            && current.reads == record.reads
            && current.digest == record.digest
    }) {
        return Ok(false);
    }
    write_trace(state, relaxed, &record)?;
    Ok(true)
}

/// Keep one small hint per recipe to avoid hashing the whole selection twice
/// on every verified exact hit. A hint can only skip a redundant promotion.
/// Cache lookups never consult it and always calculate their own indices.
pub fn seed_content(
    state: &Path,
    base: &str,
    selectors: &[String],
    key: &str,
    digest: &str,
    inputs: &[&Blob],
) -> Result<()> {
    let ready = |id: &str| {
        lookup(state, id, inputs)
            .is_some_and(|(k, _, d)| k == key && d.as_deref().is_some_and(|d| d == digest))
    };
    let dir = state.join("observed-ready-v1");
    let hint = dir.join(base);
    let mut sha = Sha256::new_with_prefix(b"zipci:content-ready:v1");
    mix(&mut sha, key.as_bytes());
    for selector in selectors {
        mix(&mut sha, selector.as_bytes());
    }
    let tag = sha.finalize();
    if let Ok(mut file) = regular(&hint) {
        let mut bytes = [0; 96];
        if file.read_exact(&mut bytes).is_ok()
            && bytes[..32] == tag[..]
            && bytes[32..].iter().all(u8::is_ascii_hexdigit)
        {
            let id = std::str::from_utf8(&bytes[32..])?;
            if ready(id) {
                return Ok(());
            }
        }
    }
    let reviewed = content_index(base, inputs, selectors);
    if ready(&reviewed) || promote(state, &index(base, inputs), &reviewed, key, digest, inputs)? {
        // Failure to store a hint only costs another scan on the next run.
        let _ = (|| -> Result<()> {
            use std::io::Write;
            fs::create_dir_all(&dir)?;
            let mut out = tempfile::NamedTempFile::new_in(&dir)?;
            out.write_all(&tag)?;
            out.write_all(reviewed.as_bytes())?;
            out.persist(&hint)?;
            Ok(())
        })();
    }
    Ok(())
}

pub fn take(output: &Path) -> Result<Option<Vec<String>>> {
    let p = output.join(MARKER);
    match p.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        m => {
            let m = m?;
            ensure!(
                m.is_file() && m.len() <= 8 * 1024 * 1024,
                "invalid observation response"
            );
            let data = fs::read(&p)?;
            fs::remove_file(p)?;
            Ok(Some(serde_json::from_slice(&data)?))
        }
    }
}

/// Reads the guest reported, bound to the Git IDs of this selection.
pub struct Reads(BTreeMap<String, String>);

impl Reads {
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

/// Reject a report that names anything outside the selection. Call this
/// before the result becomes visible in any cache.
pub fn reads(inputs: &[&Blob], paths: Vec<String>) -> Result<Reads> {
    let mut reads = BTreeMap::new();
    for name in paths {
        ensure!(path_ok(&name), "invalid observation path");
        let i = inputs
            .binary_search_by(|b| b.entry.path.cmp(&name))
            .ok()
            .context("unexpected observation path")?;
        reads.insert(name, inputs[i].oid.clone());
    }
    Ok(Reads(reads))
}

pub fn save(state: &Path, index: &str, key: &str, digest: &str, reads: Reads) -> Result<()> {
    write_trace(
        state,
        index,
        &Trace {
            key: key.to_owned(),
            reads: reads.0,
            digest: Some(digest.to_owned()),
        },
    )
}

fn write_trace(state: &Path, index: &str, record: &Trace) -> Result<()> {
    let file = path(state, index);
    let parent = file.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(&serde_json::to_vec(record)?)?;
    temp.persist(&file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const MADE: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    fn file(name: &str, oid: &str) -> Blob {
        Blob {
            entry: crate::wire::Entry {
                path: name.to_owned(),
                size: 3,
                executable: false,
            },
            oid: oid.to_owned(),
            kind: "file".to_owned(),
        }
    }
    #[test]
    fn read_changes_and_shape_fail_closed() -> Result<()> {
        let d = tempfile::tempdir()?;
        let a = file("a", "first");
        let mut b = file("b", "unused");
        let id = index("task", &[&a, &b]);
        let key = "f".repeat(64);
        save(
            d.path(),
            &id,
            &key,
            MADE,
            reads(&[&a, &b], vec!["a".into()])?,
        )?;
        b.oid = "changed".into();
        assert_eq!(
            lookup(d.path(), &id, &[&a, &b]),
            Some((key, 1, Some(MADE.into())))
        );
        assert!(lookup(d.path(), &id, &[&file("a", "new"), &b]).is_none());
        assert_ne!(id, index("task", &[&a]));
        b.entry.size += 1;
        assert_ne!(id, index("task", &[&a, &b]));
        assert_ne!(id, index("other", &[&a, &b]));
        // A record from before digests were stored still loads, without one.
        let legacy = serde_json::json!({"key": "f".repeat(64), "reads": {"a": "first"}});
        fs::write(path(d.path(), &id), legacy.to_string())?;
        assert_eq!(
            lookup(d.path(), &id, &[&a, &b]),
            Some(("f".repeat(64), 1, None))
        );
        fs::write(path(d.path(), &id), b"{")?;
        assert!(lookup(d.path(), &id, &[&a, &b]).is_none());
        Ok(())
    }

    #[test]
    fn content_only_matches_components_and_keeps_topology() {
        let mut a = file("data/a.json", "first");
        let mut b = file("database/b.json", "second");
        let id = |a: &Blob, b: &Blob| content_index("task", &[a, b], &["data".into()]);
        let strict = index("task", &[&a, &b]);
        let relaxed = id(&a, &b);
        let all = content_index("task", &[&a, &b], &[".".into()]);
        assert_eq!(
            strict,
            "e814a525bbd0223588281bfc5092aa5bda41ca19cb9fdfab6bcfc14352482244"
        );
        assert_eq!(strict, content_index("task", &[&a, &b], &[]));
        assert_ne!(strict, relaxed);
        assert_ne!(relaxed, all);
        assert_ne!(relaxed, content_index("other", &[&a, &b], &["data".into()]));
        assert_eq!(
            relaxed,
            content_index("task", &[&a, &b], &["data/a.json".into()])
        );
        assert_eq!(
            relaxed,
            content_index("task", &[&a, &b], &["data/a.json".into(), "data".into()])
        );
        a.entry.size += 50;
        assert_eq!(relaxed, id(&a, &b));
        assert_ne!(strict, index("task", &[&a, &b]));
        a.entry.executable = true;
        assert_ne!(relaxed, id(&a, &b));
        a.entry.executable = false;
        assert_ne!(relaxed, id(&file("data/b.json", "first"), &b));
        assert_ne!(relaxed, content_index("task", &[&a], &["data".into()]));
        b.entry.size += 1;
        assert_ne!(relaxed, id(&a, &b));
        assert_eq!(all, content_index("task", &[&a, &b], &[".".into()]));
    }

    #[test]
    fn promotion_requires_a_matching_verified_result_and_is_idempotent() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let a = file("data/a.json", "first");
        let inputs = [&a];
        let strict = index("task", &inputs);
        let relaxed = content_index("task", &inputs, &[".".into()]);
        let key = "a".repeat(64);
        let promote_once = || promote(root, &strict, &relaxed, &key, MADE, &inputs);
        assert!(!promote_once()?);
        assert!(!path(root, &relaxed).exists());
        save(
            root,
            &strict,
            &key,
            MADE,
            reads(&inputs, vec!["data/a.json".into()])?,
        )?;
        assert!(!promote(root, &strict, &strict, &key, MADE, &inputs)?);
        assert!(!promote(
            root,
            &strict,
            &relaxed,
            &"b".repeat(64),
            MADE,
            &inputs
        )?);
        // Another artifact under the same key is not the observed execution.
        assert!(!promote(
            root,
            &strict,
            &relaxed,
            &key,
            &"2".repeat(64),
            &inputs
        )?);
        assert!(!path(root, &relaxed).exists());
        assert!(promote_once()?);
        let dest = path(root, &relaxed);
        let inode = dest.metadata()?.ino();
        assert_eq!(fs::read(&dest)?, fs::read(path(root, &strict))?);
        assert!(!promote_once()?);
        fs::write(path(root, &strict), b"{")?;
        assert!(!promote_once()?);
        assert_eq!(inode, dest.metadata()?.ino());
        assert_eq!(
            lookup(root, &relaxed, &inputs),
            Some((key, 1, Some(MADE.into())))
        );
        Ok(())
    }

    #[test]
    fn exact_hint_never_replaces_validation_or_crosses_policies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let base = "d".repeat(64);
        let a = file("data/a.json", "first");
        let b = file("data/b.json", "second");
        let inputs = [&a, &b];
        let key = "a".repeat(64);
        let strict = index(&base, &inputs);
        let one = ["data/a.json".into()];
        let both = ["data".into()];
        let first = content_index(&base, &inputs, &one);
        let second = content_index(&base, &inputs, &both);
        let hint = root.join("observed-ready-v1").join(&base);
        let seed = |selectors: &[String]| seed_content(root, &base, selectors, &key, MADE, &inputs);
        seed(&one)?;
        assert!(!hint.exists());
        save(
            root,
            &strict,
            &key,
            MADE,
            reads(&inputs, vec!["data/a.json".into()])?,
        )?;
        seed(&one)?;
        assert!(hint.is_file());
        assert!(path(root, &first).is_file());
        assert!(!path(root, &second).exists());
        seed(&both)?;
        assert!(path(root, &second).is_file());
        fs::remove_file(path(root, &second))?;
        seed(&both)?;
        assert!(path(root, &second).is_file());
        fs::write(&hint, b"broken")?;
        seed(&both)?;
        assert_eq!(hint.metadata()?.len(), 96);
        fs::remove_file(path(root, &strict))?;
        fs::remove_file(path(root, &second))?;
        seed(&both)?;
        assert!(lookup(root, &second, &inputs).is_none());
        Ok(())
    }

    #[test]
    fn size_changes_only_reuse_unread_content() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut a = file("read", "opened");
        let mut b = file("unused", "before");
        let strict = index("task", &[&a, &b]);
        let paths = [".".into()];
        let relaxed = content_index("task", &[&a, &b], &paths);
        let key = "c".repeat(64);
        save(
            root,
            &strict,
            &key,
            MADE,
            reads(&[&a, &b], vec!["read".into()])?,
        )?;
        assert!(promote(root, &strict, &relaxed, &key, MADE, &[&a, &b])?);
        b.entry.size += 10;
        b.oid = "after".into();
        assert_eq!(relaxed, content_index("task", &[&a, &b], &paths));
        assert_eq!(
            lookup(root, &relaxed, &[&a, &b]),
            Some((key.clone(), 1, Some(MADE.into())))
        );
        b.entry.size -= 10;
        a.oid = "changed".into();
        assert_eq!(strict, index("task", &[&a, &b]));
        assert!(lookup(root, &relaxed, &[&a, &b]).is_none());
        assert!(!promote(root, &strict, &relaxed, &key, MADE, &[&a, &b])?);
        a.entry.size += 1;
        assert_eq!(relaxed, content_index("task", &[&a, &b], &paths));
        assert!(lookup(root, &relaxed, &[&a, &b]).is_none());
        Ok(())
    }
}
