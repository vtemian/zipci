//! Optional second drive shared by snapshots of a single trusted repository.
//! Use the normal checkout for every file absent from the pinned base.
use crate::wire;
use anyhow::{Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    sync::OnceLock,
};

const PREFIX: u64 = 4096;
const DATA: u64 = 8 * 1024 * 1024;

// Git object ID, size, executable bit, payload offset, SHA-256 of raw bytes.
#[derive(Deserialize)]
struct Record(String, u64, bool, u64, String);
type Index = BTreeMap<String, Record>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Disk {
    pub path: PathBuf,
    pub index_sha256: String,
    #[serde(skip)]
    index: OnceLock<Result<Index, String>>,
}

impl std::fmt::Debug for Disk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Disk")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

fn hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Disk {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.path.is_absolute() && hex(&self.index_sha256),
            "invalid source disk pin"
        );
        Ok(())
    }

    fn read(&self) -> Result<Index> {
        use std::os::unix::fs::OpenOptionsExt;
        self.validate()?;
        let mut file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&self.path)?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.len() % 512 == 0
                && (DATA..=DATA + wire::MAX_BYTES).contains(&meta.len()),
            "invalid source drive"
        );
        file.seek(SeekFrom::Start(PREFIX))?;
        let mut size = [0; 4];
        file.read_exact(&mut size)?;
        let len = u32::from_be_bytes(size) as u64;
        ensure!(len <= DATA - PREFIX - 4, "source index too large");
        let mut bytes = vec![0; len as usize];
        file.read_exact(&mut bytes)?;
        ensure!(
            format!("{:x}", Sha256::digest(&bytes)) == self.index_sha256,
            "source index digest mismatch"
        );
        let index: Index = serde_json::from_slice(&bytes)?;
        ensure!(
            !index.is_empty() && index.len() <= 100_000,
            "invalid source count"
        );
        let mut pos = DATA;
        for (path, Record(oid, size, _, offset, digest)) in &index {
            ensure!(
                wire::path_ok(path)
                    && matches!(oid.len(), 40 | 64)
                    && oid.bytes().all(|c| c.is_ascii_hexdigit())
                    && hex(digest)
                    && *offset == pos
                    && *size <= meta.len() - pos,
                "invalid source record"
            );
            pos += size;
        }
        Ok(index)
    }

    fn index(&self) -> Result<&Index> {
        self.index
            .get_or_init(|| self.read().map_err(|e| format!("{e:#}")))
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    pub fn check(&self) -> Result<()> {
        self.index().map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Blob;
    use crate::wire::Entry;
    use std::io::Write;

    fn fixture() -> Result<(tempfile::TempDir, Disk, Blob)> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("base");
        let mut drive = File::create(&path)?;
        let oid = "a".repeat(40);
        let digest = format!("{:x}", Sha256::digest(b"abc"));
        let bytes = serde_json::to_vec(&serde_json::json!({"tool":[oid,3,true,DATA,digest]}))?;
        drive.seek(SeekFrom::Start(PREFIX))?;
        drive.write_all(&(bytes.len() as u32).to_be_bytes())?;
        drive.write_all(&bytes)?;
        drive.seek(SeekFrom::Start(DATA))?;
        drive.write_all(b"abc")?;
        drive.set_len(DATA + 512)?;
        let disk = Disk {
            path,
            index_sha256: format!("{:x}", Sha256::digest(&bytes)),
            index: OnceLock::new(),
        };
        let blob = Blob {
            oid,
            kind: "file".into(),
            entry: Entry {
                path: "tool".into(),
                size: 3,
                executable: true,
            },
        };
        Ok((temp, disk, blob))
    }

    #[test]
    fn verify_index_before_using_disk_ranges() -> Result<()> {
        let (_temp, disk, _) = fixture()?;
        disk.check()?;
        let (_temp, mut disk, _) = fixture()?;
        disk.index_sha256 = "b".repeat(64);
        assert!(disk.check().is_err());
        Ok(())
    }
}
