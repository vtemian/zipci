//! Optional, local observation index. Exact keys remain authoritative.
//! A record is reusable only with identical input topology and unchanged
//! content for every file opened in the successful execution.
use crate::{Blob, mix, path_ok};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read},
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
fn path(state: &Path, index: &str) -> PathBuf {
    state.join("observed-v1").join(index)
}

pub fn lookup(state: &Path, index: &str, inputs: &[&Blob]) -> Option<(String, usize)> {
    let path = path(state, index);
    if path.symlink_metadata().ok()?.len() > 16 * 1024 * 1024 {
        return None;
    }
    let record: Trace = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if record.key.len() != 64 || !record.key.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    for (name, oid) in &record.reads {
        let i = inputs.binary_search_by(|b| b.entry.path.cmp(name)).ok()?;
        if inputs[i].oid != *oid {
            return None;
        }
    }
    Some((record.key, record.reads.len()))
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

pub fn save(
    state: &Path,
    index: &str,
    key: &str,
    inputs: &[&Blob],
    paths: Vec<String>,
) -> Result<()> {
    let mut reads = BTreeMap::new();
    for name in paths {
        ensure!(path_ok(&name), "invalid observation path");
        let i = inputs
            .binary_search_by(|b| b.entry.path.cmp(&name))
            .ok()
            .context("unexpected observation path")?;
        reads.insert(name, inputs[i].oid.clone());
    }
    let file = path(state, index);
    let parent = file.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(
        &mut temp,
        &Trace {
            key: key.to_owned(),
            reads,
        },
    )?;
    temp.persist(&file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
        save(d.path(), &id, &key, &[&a, &b], vec!["a".into()])?;
        b.oid = "changed".into();
        assert_eq!(lookup(d.path(), &id, &[&a, &b]), Some((key, 1)));
        assert!(lookup(d.path(), &id, &[&file("a", "new"), &b]).is_none());
        assert_ne!(id, index("task", &[&a]));
        b.entry.size += 1;
        assert_ne!(id, index("task", &[&a, &b]));
        assert_ne!(id, index("other", &[&a, &b]));
        fs::write(path(d.path(), &id), b"{")?;
        assert!(lookup(d.path(), &id, &[&a, &b]).is_none());
        Ok(())
    }
}
