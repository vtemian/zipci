//! Optional second drive shared by snapshots of a single trusted repository.
//! Use the normal checkout for every file absent from the pinned base.
use crate::{
    Source,
    wire::{self, Entry},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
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

fn read_index(file: &mut File) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(PREFIX))?;
    let mut size = [0; 4];
    file.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as u64;
    ensure!(len <= DATA - PREFIX - 4, "source index too large");
    let mut bytes = vec![0; len as usize];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn drive_pin(file: &mut File) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(read_index(file)?)))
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
        let bytes = read_index(&mut file)?;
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

/// Pack the intersection of expanded jobs, never the whole checkout by default.
pub(crate) fn build(mut args: impl Iterator<Item = String>) -> Result<()> {
    use crate::{Repository, cases};
    use anyhow::Context;
    use std::{
        collections::BTreeSet,
        path::Path,
        process::{Command, Stdio},
    };

    let mut options = BTreeMap::new();
    while let Some(k) = args.next() {
        if k == "--json" {
            continue;
        }
        ensure!(
            matches!(
                k.as_str(),
                "--repo" | "--rev" | "--pipeline" | "--group" | "--output"
            ),
            "unknown source-disk option {k}"
        );
        let v = args.next().with_context(|| format!("{k} needs a value"))?;
        ensure!(
            options.insert(k.clone(), v).is_none(),
            "duplicate option {k}"
        );
    }
    let output = options
        .get("--output")
        .context("source-disk requires --output")?;
    let repo = Repository::open(
        Path::new(options.get("--repo").map_or(".", String::as_str)),
        options.get("--rev").map_or("HEAD", String::as_str),
    )?;
    let mut pipeline = match options.get("--pipeline") {
        Some(file) => crate::optimize::read_pipeline(file)?,
        None => repo.config()?,
    };
    cases::expand(&mut pipeline, &repo)?;
    pipeline.validate()?;
    if let Some(group) = options.get("--group") {
        pipeline
            .jobs
            .retain(|_, j| j.batch_group.as_ref() == Some(group));
    }
    ensure!(pipeline.jobs.len() >= 2, "need at least two matching jobs");
    let selected = repo.selections(&pipeline)?;
    let mut sets = selected.values();
    let first = sets.next().context("missing input selection")?;
    let mut common: BTreeSet<_> = first.blobs.iter().map(|b| b.entry.path.as_str()).collect();
    for inputs in sets {
        common.retain(|p| {
            inputs
                .blobs
                .binary_search_by(|b| b.entry.path.as_str().cmp(p))
                .is_ok()
        });
    }
    ensure!(!common.is_empty(), "no common tracked files");
    let mut child = Command::new("python3")
        .args([
            "-I",
            "-c",
            include_str!("../scripts/source_disk.py"),
            "--repo",
        ])
        .arg(&repo.path)
        .args(["--rev", &repo.commit, "--files", "-", "--output", output])
        .stdin(Stdio::piped())
        .spawn()
        .context("run source packer with Python 3")?;
    let mut pipe = std::io::BufWriter::new(child.stdin.take().context("missing source pipe")?);
    let result = serde_json::to_writer(&mut pipe, &common)
        .map_err(std::io::Error::from)
        .and_then(|()| pipe.flush());
    drop(pipe);
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "source disk creation failed");
    Ok(())
}

// A different JSON shape makes legacy guests reject this frame before running
// a command. An inline-only transfer remains byte-for-byte compatible.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    entries: Vec<Entry>,
    disk: Vec<(usize, u64, String)>,
}

pub(crate) fn send(
    s: &mut dyn Write,
    files: &[(Entry, Source<'_>)],
    disk: Option<&Disk>,
) -> Result<Vec<bool>> {
    let entries: Vec<_> = files.iter().map(|(e, _)| e.clone()).collect();
    wire::validate_entries(&entries)?;
    let mut skip = vec![false; entries.len()];
    let mut refs = vec![];
    if let Some(disk) = disk {
        let index = disk.index()?;
        for (i, (e, source)) in files.iter().enumerate() {
            let Source::Git(b) = source else { continue };
            if let Some(Record(oid, size, mode, offset, digest)) = index.get(&b.entry.path) {
                if oid == &b.oid && *size == e.size && *mode == e.executable && *size > 0 {
                    refs.push((i, *offset, digest.clone()));
                }
            }
        }
    }
    let manifest = Manifest {
        entries,
        disk: refs,
    };
    if !manifest.disk.is_empty() && serde_json::to_vec(&manifest)?.len() <= wire::MAX_HEADER {
        wire::send(s, &manifest)?;
        for (i, _, _) in &manifest.disk {
            skip[*i] = true;
        }
    } else {
        wire::send(s, &manifest.entries)?;
    }
    crate::benchmark::sent_sources(&manifest.entries, &skip);
    Ok(skip)
}

#[cfg(any(target_os = "linux", test))]
mod guest {
    use super::*;
    use crate::benchmark::GuestTimings;
    use anyhow::Context;
    use std::{io, path::Path, time::Instant};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Frame {
        Inline(Vec<Entry>),
        Shared(Manifest),
    }

    // The guest already has a writable copy in tmpfs. Keeping the same
    // payload in the guest block cache can double the RAM touched per VM.
    // Retire completed windows as we stream, even within a single large file.
    // Leave the current partial window and read-ahead pages alone.
    const WINDOW: u64 = 4 * 1024 * 1024;
    struct Drive {
        file: File,
        position: u64,
    }

    impl Drive {
        fn at(&mut self, offset: u64) -> io::Result<&mut Self> {
            if self.position != offset {
                self.position = self.file.seek(SeekFrom::Start(offset))?;
            }
            Ok(self)
        }
    }

    fn completed_windows(start: u64, end: u64) -> Option<(u64, u64)> {
        let first = start / WINDOW * WINDOW;
        let last = end / WINDOW * WINDOW;
        (last > first).then(|| (first, last - first))
    }

    impl Read for Drive {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.file.read(buf)?;
            #[cfg(target_os = "linux")]
            let start = self.position;
            self.position += n as u64;
            #[cfg(target_os = "linux")]
            if let Some((offset, len)) = completed_windows(start, self.position) {
                use std::os::fd::AsRawFd;
                // SAFETY: the live descriptor is the guest's read-only drive.
                // Validated extents fit in off_t. Unsupported cache hints have
                // no bearing on the mandatory size and digest checks.
                unsafe {
                    libc::posix_fadvise(
                        self.file.as_raw_fd(),
                        offset as libc::off_t,
                        len as libc::off_t,
                        libc::POSIX_FADV_DONTNEED,
                    );
                }
            }
            Ok(n)
        }
    }

    #[test]
    fn discard_only_finished_source_windows() {
        assert_eq!(completed_windows(DATA, DATA + WINDOW - 1), None);
        assert_eq!(
            completed_windows(DATA + 1, DATA + WINDOW),
            Some((DATA, WINDOW))
        );
        assert_eq!(completed_windows(DATA + WINDOW, DATA + WINDOW), None);
        assert_eq!(
            completed_windows(DATA + WINDOW + 2, DATA + 3 * WINDOW + 1),
            Some((DATA + WINDOW, 2 * WINDOW))
        );
    }

    #[test]
    fn drive_handles_adjacent_skipped_and_revisited_extents() -> Result<()> {
        let mut file = tempfile::tempfile()?;
        let offset = DATA + WINDOW - 3;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(b"abcde--xyz")?;
        let mut drive = Drive { file, position: 0 };
        let mut bytes = [0; 3];
        for (start, expected) in [(offset, b"abc"), (offset + 7, b"xyz"), (offset, b"abc")] {
            drive.at(start)?.read_exact(&mut bytes)?;
            assert_eq!(&bytes, expected);
        }
        let mut next = [0; 2];
        drive.at(offset + 3)?.read_exact(&mut next)?;
        assert_eq!(&next, b"de");
        assert!(drive.at(offset + 9)?.read_exact(&mut next).is_err());
        Ok(())
    }

    struct Payload<'a, R> {
        input: &'a mut R,
        sha: Option<Sha256>,
        timings: Option<&'a mut GuestTimings>,
    }

    impl<R: Read> Read for Payload<'_, R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let start = self.timings.as_ref().map(|_| Instant::now());
            let n = self.input.read(buf)?;
            if let (Some(t), Some(start)) = (&mut self.timings, start) {
                t.read += start.elapsed();
            }
            if let Some(sha) = &mut self.sha {
                let start = self.timings.as_ref().map(|_| Instant::now());
                sha.update(&buf[..n]);
                if let (Some(t), Some(start)) = (&mut self.timings, start) {
                    t.verify += start.elapsed();
                }
            }
            Ok(n)
        }
    }

    fn materialize(
        input: &mut impl Read,
        path: &Path,
        e: &Entry,
        hash: Option<&str>,
        timings: Option<&mut GuestTimings>,
    ) -> Result<()> {
        let start = timings.as_ref().map(|t| (Instant::now(), t.read, t.verify));
        let mut reader = Payload {
            input,
            sha: hash.map(|_| Sha256::new()),
            timings,
        };
        wire::reader_to_file(&mut reader, path, e)?;
        if let (Some(hash), Some(sha)) = (hash, reader.sha) {
            let before = reader.timings.as_ref().map(|_| Instant::now());
            ensure!(
                format!("{:x}", sha.finalize()) == hash,
                "corrupt source disk payload"
            );
            if let (Some(t), Some(before)) = (&mut reader.timings, before) {
                t.verify += before.elapsed();
            }
        }
        if let (Some(t), Some((start, read, verify))) = (reader.timings, start) {
            t.materialize += start
                .elapsed()
                .saturating_sub((t.read - read) + (t.verify - verify));
        }
        Ok(())
    }

    pub(crate) fn receive(
        input: &mut impl Read,
        dest: &Path,
        open: impl FnOnce() -> Result<File>,
        mut timings: Option<&mut GuestTimings>,
    ) -> Result<()> {
        let frame: Frame = wire::recv(input)?;
        let Manifest { entries, disk } = match frame {
            Frame::Inline(entries) => Manifest {
                entries,
                disk: vec![],
            },
            Frame::Shared(m) => m,
        };
        wire::validate_entries(&entries)?;
        let mut previous = None;
        for (idx, offset, digest) in &disk {
            let e = entries.get(*idx).context("invalid source reference")?;
            ensure!(
                previous.is_none_or(|p| p < *idx)
                    && e.path.starts_with("src/")
                    && hex(digest)
                    && *offset >= DATA
                    && e.size > 0
                    && *offset <= DATA + wire::MAX_BYTES - e.size,
                "invalid source extent"
            );
            previous = Some(*idx);
        }
        let mut drive = (!disk.is_empty())
            .then(open)
            .transpose()?
            .map(|file| Drive { file, position: 0 });
        let mut refs = disk.iter().peekable();
        for (i, e) in entries.iter().enumerate() {
            let path = dest.join(&e.path);
            if let Some((_, offset, hash)) = refs.next_if(|(idx, _, _)| *idx == i) {
                let drive = drive.as_mut().context("missing source drive")?;
                materialize(
                    drive.at(*offset)?,
                    &path,
                    e,
                    Some(hash),
                    timings.as_deref_mut(),
                )?;
            } else {
                materialize(input, &path, e, None, timings.as_deref_mut())?;
            }
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) use guest::receive;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Blob;
    use std::{fs, os::unix::fs::PermissionsExt};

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
        assert_eq!(drive_pin(&mut File::open(&disk.path)?)?, disk.index_sha256);
        let (_temp, mut disk, _) = fixture()?;
        disk.index_sha256 = "b".repeat(64);
        assert!(disk.check().is_err());
        Ok(())
    }

    #[test]
    fn disk_and_stream_recreate_fresh_private_checkouts() -> Result<()> {
        let (_temp, disk, blob) = fixture()?;
        let files = vec![
            (
                Entry {
                    path: "deps/x/y".into(),
                    size: 1,
                    executable: false,
                },
                Source::Observer(b"x"),
            ),
            (
                Entry {
                    path: "src/tool".into(),
                    ..blob.entry.clone()
                },
                Source::Git(&blob),
            ),
        ];
        let mut frame = vec![];
        assert_eq!(send(&mut frame, &files, Some(&disk))?, [false, true]);
        frame.push(b'x');
        for _ in 0..2 {
            let tmp = tempfile::tempdir()?;
            let mut t = crate::benchmark::GuestTimings::default();
            receive(
                &mut &frame[..],
                tmp.path(),
                || Ok(File::open(&disk.path)?),
                Some(&mut t),
            )?;
            assert!(!t.verify.is_zero());
            let tool = tmp.path().join("src/tool");
            assert_eq!(fs::read(&tool)?, b"abc");
            assert_eq!(fs::metadata(&tool)?.permissions().mode() & 0o777, 0o755);
            assert_eq!(fs::read(tmp.path().join("deps/x/y"))?, b"x");
            fs::write(tool, "change")?;
        }
        let mut drive = File::options().write(true).open(&disk.path)?;
        drive.seek(SeekFrom::Start(DATA))?;
        drive.write_all(b"bad")?;
        let tmp = tempfile::tempdir()?;
        assert!(
            receive(
                &mut &frame[..],
                tmp.path(),
                || Ok(File::open(&disk.path)?),
                None
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn different_path_mode_or_object_uses_original_inline_protocol() -> Result<()> {
        let (_temp, disk, mut blob) = fixture()?;
        for (name, oid, mode) in [
            ("tool", 'b', true),
            ("tool", 'a', false),
            ("other", 'a', true),
        ] {
            blob.oid = oid.to_string().repeat(40);
            blob.entry.path = name.into();
            blob.entry.executable = mode;
            let file = (
                Entry {
                    path: format!("src/{name}"),
                    ..blob.entry.clone()
                },
                Source::Git(&blob),
            );
            let mut frame = vec![];
            assert_eq!(send(&mut frame, &[file], Some(&disk))?, [false]);
            let entries: Vec<Entry> = wire::recv(&mut &frame[..])?;
            assert_eq!(entries[0].path, format!("src/{name}"));
        }
        Ok(())
    }

    #[test]
    fn dependency_references_fail_closed() -> Result<()> {
        let mut frame = vec![];
        wire::send(
            &mut frame,
            &Manifest {
                entries: vec![Entry {
                    path: "deps/x/y".into(),
                    size: 3,
                    executable: false,
                }],
                disk: vec![(0, DATA, "a".repeat(64))],
            },
        )?;
        let tmp = tempfile::tempdir()?;
        assert!(
            receive(
                &mut &frame[..],
                tmp.path(),
                || panic!("must not open"),
                None
            )
            .is_err()
        );
        Ok(())
    }
}
