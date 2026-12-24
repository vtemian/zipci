use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

pub const VERSION: u32 = 1;
pub const PORT: u32 = 5252;
pub(crate) const MAX_HEADER: usize = 8 * 1024 * 1024;
const MAX_FILES: usize = 100_000;
pub(crate) const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const LOG_LIMIT: u64 = 256 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub executable: bool,
}
#[derive(Debug, Deserialize, Serialize)]
pub struct Request {
    pub version: u32,
    pub command: String,
}
#[derive(Debug, Deserialize, Serialize)]
pub struct Reply {
    pub code: i32,
    pub log: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed_outputs: bool,
}

impl Reply {
    pub fn receive_outputs(
        &self,
        input: &mut impl Read,
        out: &Path,
        requested: bool,
        keys: Option<&crate::secrets::Values>,
    ) -> Result<()> {
        ensure!(
            !self.failed_outputs || (requested && self.code != 0),
            "unexpected failed outputs"
        );
        if self.code == 0 || self.failed_outputs {
            receive_checked(input, out, keys)?;
        }
        Ok(())
    }
}

// Diagnostics are best effort. Unsafe or oversized files must not replace
// the command's original failure with a transfer error.
pub fn diagnostic_files(out: &Path) -> bool {
    scan(out).is_ok_and(|entries| !entries.is_empty() && send(&mut io::sink(), &entries).is_ok())
}

pub fn send<W: Write + ?Sized, T: Serialize>(out: &mut W, value: &T) -> Result<()> {
    let v = serde_json::to_vec(value)?;
    ensure!(v.len() <= MAX_HEADER, "frame exceeds protocol limit");
    out.write_all(&(v.len() as u32).to_be_bytes())?;
    out.write_all(&v)?;
    Ok(())
}
pub fn recv<R: Read, T: DeserializeOwned>(input: &mut R) -> Result<T> {
    let mut n = [0; 4];
    input.read_exact(&mut n)?;
    let len = u32::from_be_bytes(n) as usize;
    ensure!(len <= MAX_HEADER, "frame exceeds protocol limit");
    let mut buf = vec![0; len];
    input.read_exact(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}
pub fn path_ok(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && path.split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && !c.eq_ignore_ascii_case(".git")
                && !c.contains('\\')
                && !c.chars().any(char::is_control)
        })
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}
pub fn validate_entries(entries: &[Entry]) -> Result<()> {
    ensure!(entries.len() <= MAX_FILES, "too many files");
    let mut total = 0u64;
    let mut last = "";
    for e in entries {
        ensure!(
            path_ok(&e.path) && last < e.path.as_str(),
            "unsafe, duplicate or unsorted path: {:?}",
            e.path
        );
        total = total.checked_add(e.size).context("size overflow")?;
        ensure!(total <= MAX_BYTES, "file transfer exceeds 2 GiB");
        last = &e.path;
    }
    Ok(())
}
pub fn reader_to_file<R: Read>(input: &mut R, path: &Path, e: &Entry) -> Result<()> {
    fs::create_dir_all(path.parent().context("missing parent")?)?;
    let mut f = File::options().create_new(true).write(true).open(path)?;
    ensure!(
        io::copy(&mut input.take(e.size), &mut f)? == e.size,
        "short file: {:?}",
        e.path
    );
    f.set_permissions(fs::Permissions::from_mode(if e.executable {
        0o755
    } else {
        0o644
    }))?;
    Ok(())
}
#[cfg(test)]
pub fn receive_files<R: Read>(input: &mut R, root: &Path) -> Result<()> {
    receive_checked(input, root, None)
}

fn receive_checked(
    input: &mut impl Read,
    root: &Path,
    keys: Option<&crate::secrets::Values>,
) -> Result<()> {
    let entries: Vec<Entry> = recv(input)?;
    if let Some(keys) = keys {
        ensure!(
            entries.iter().all(|e| keys.allows(&e.path)),
            "protected artifact path rejected"
        );
    }
    validate_entries(&entries)?;
    crate::benchmark::received(&entries);
    for e in entries {
        let path = root.join(&e.path);
        if let Some(keys) = keys {
            reader_to_file(&mut keys.checked(input), &path, &e)?;
        } else {
            reader_to_file(input, &path, &e)?;
        }
    }
    Ok(())
}
pub fn send_files<W: Write>(out: &mut W, root: &Path) -> Result<()> {
    let entries = scan(root)?;
    send(out, &entries)?;
    for e in &entries {
        let mut f = File::open(root.join(&e.path))?;
        ensure!(
            io::copy(&mut Read::by_ref(&mut f).take(e.size), out)? == e.size,
            "short file: {:?}",
            e.path
        );
    }
    Ok(())
}
pub fn scan(root: &Path) -> Result<Vec<Entry>> {
    scan_files(root, false)
}

// Only the host's immutable content store creates these links. Never
// accept linked files on the guest side of the transfer boundary.
pub fn scan_cache(root: &Path) -> Result<Vec<Entry>> {
    scan_files(root, true)
}

fn scan_files(root: &Path, cached: bool) -> Result<Vec<Entry>> {
    fn walk(
        root: &Path,
        folder: &Path,
        out: &mut Vec<Entry>,
        depth: usize,
        cached: bool,
    ) -> Result<()> {
        ensure!(depth <= 128, "directory nesting exceeds limit");
        for item in fs::read_dir(folder)? {
            let item = item?;
            let path = item.path();
            let m = item.path().symlink_metadata()?;
            if m.is_dir() {
                walk(root, &path, out, depth + 1, cached)?;
            } else if m.is_file()
                && (m.nlink() == 1 || (cached && matches!(m.mode() & 0o7777, 0o400 | 0o500)))
            {
                ensure!(out.len() < MAX_FILES, "too many files");
                let p = path
                    .strip_prefix(root)?
                    .to_str()
                    .context("non-UTF-8 path")?;
                out.push(Entry {
                    path: p.into(),
                    size: m.len(),
                    executable: m.mode() & 0o111 != 0,
                });
            } else {
                bail!("unsupported artifact type: {:?}", path.strip_prefix(root)?);
            }
        }
        Ok(())
    }
    ensure!(
        root.symlink_metadata()?.is_dir(),
        "artifact root is not a directory"
    );
    let mut entries = vec![];
    walk(root, root, &mut entries, 0, cached)?;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    validate_entries(&entries)?;
    Ok(entries)
}
pub fn mix(h: &mut Sha256, data: &[u8]) {
    h.update((data.len() as u64).to_le_bytes());
    h.update(data);
}
pub fn tree_digest(root: &Path) -> Result<String> {
    digest_entries(root, scan(root)?)
}
pub fn tree_digest_cache(root: &Path) -> Result<String> {
    digest_entries(root, scan_cache(root)?)
}
fn digest_entries(root: &Path, entries: Vec<Entry>) -> Result<String> {
    let mut h = Sha256::new();
    for e in entries {
        mix(&mut h, e.path.as_bytes());
        h.update(e.size.to_le_bytes());
        h.update([u8::from(e.executable)]);
        ensure!(
            io::copy(&mut File::open(root.join(e.path))?, &mut h)? == e.size,
            "artifact changed during digest"
        );
    }
    Ok(format!("{:x}", h.finalize()))
}

pub fn copy_tree_cache(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir(dst)?;
    for e in scan_cache(src)? {
        reader_to_file(&mut File::open(src.join(&e.path))?, &dst.join(&e.path), &e)?;
    }
    Ok(())
}
pub fn limit_log(path: PathBuf) -> Result<String> {
    read_log(File::open(path)?)
}
pub fn read_log(file: File) -> Result<String> {
    let mut buf = vec![];
    file.take(LOG_LIMIT).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn traversal_and_duplicate_rejected() -> Result<()> {
        let target = tempfile::tempdir()?;
        for bad in ["../escape", "/abs", "a//b", "a/../b", ".git/config", "a\\b"] {
            let mut buf = vec![];
            send(
                &mut buf,
                &vec![Entry {
                    path: bad.into(),
                    size: 0,
                    executable: false,
                }],
            )?;
            assert!(receive_files(&mut &buf[..], target.path()).is_err());
        }
        Ok(())
    }
    #[test]
    fn file_roundtrip() -> Result<()> {
        let src = tempfile::tempdir()?;
        let dst = tempfile::tempdir()?;
        fs::write(src.path().join("some"), b"file data")?;
        let mut buf = vec![];
        send_files(&mut buf, src.path())?;
        receive_files(&mut &buf[..], dst.path())?;
        assert_eq!(tree_digest(src.path())?, tree_digest(dst.path())?);
        Ok(())
    }
}
