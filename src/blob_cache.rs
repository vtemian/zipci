//! Share successful Git reads within one run. Each VM still gets a private
//! copy of its selected files and the normal, fully validated wire manifest.
use crate::Blob;
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    env,
    io::Write,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

const MIN_BYTES: u64 = 64 * 1024;
const MIB: u64 = 1024 * 1024;

#[derive(Default)]
struct Slot {
    size: u64,
    bytes: Mutex<Option<Arc<Vec<u8>>>>,
    hits: AtomicU64,
}

#[derive(Default)]
pub(crate) struct Cache<'a> {
    jobs: Vec<&'a [&'a Blob]>,
    limit: u64,
    slots: OnceLock<HashMap<&'a str, Slot>>,
}

#[derive(Clone, Copy)]
pub(crate) struct Selection<'s, 'a> {
    pub blobs: &'s [&'s Blob],
    pub cache: &'s Cache<'a>,
}

impl<'a> Cache<'a> {
    pub fn new(jobs: Vec<&'a [&'a Blob]>) -> Result<Self> {
        let limit = match env::var("ZIPCI_BLOB_CACHE_MIB") {
            Err(env::VarError::NotPresent) => 640,
            value => value?
                .parse::<u64>()
                .context("invalid ZIPCI_BLOB_CACHE_MIB")?,
        };
        ensure!(limit <= 1024, "ZIPCI_BLOB_CACHE_MIB exceeds 1024");
        Ok(Self {
            jobs,
            limit: limit * MIB,
            ..Self::default()
        })
    }

    pub fn select<'s>(&'s self, blobs: &'s [&'s Blob]) -> Selection<'s, 'a> {
        Selection { blobs, cache: self }
    }

    // Only inspect selectors if a job actually requests a large Git blob.
    // Reserve room once per repeated OID, preferring the most frequent.
    fn index(&self) -> HashMap<&'a str, Slot> {
        let mut counts = HashMap::new();
        for job in &self.jobs {
            for b in *job {
                if (MIN_BYTES..=self.limit).contains(&b.entry.size) {
                    *counts
                        .entry((b.oid.as_str(), b.entry.size))
                        .or_insert(0usize) += 1;
                }
            }
        }
        let mut repeated: Vec<_> = counts.into_iter().filter(|(_, n)| *n > 1).collect();
        repeated.sort_unstable_by_key(|&((oid, size), n)| (std::cmp::Reverse((n, size)), oid));
        let mut remaining = self.limit;
        let mut slots = HashMap::new();
        for ((oid, size), _) in repeated {
            if size <= remaining {
                remaining -= size;
                slots.insert(
                    oid,
                    Slot {
                        size,
                        ..Slot::default()
                    },
                );
            }
        }
        slots
    }

    /// Whether a later job in this run may reuse the bytes of this blob.
    pub fn shares(&self, blob: &Blob) -> bool {
        (MIN_BYTES..=self.limit).contains(&blob.entry.size)
            && self
                .slots
                .get_or_init(|| self.index())
                .contains_key(blob.oid.as_str())
    }

    pub fn copy(
        &self,
        blob: &Blob,
        out: &mut dyn Write,
        read: impl FnOnce(&mut dyn Write) -> Result<()>,
    ) -> Result<()> {
        let size = blob.entry.size;
        if !(MIN_BYTES..=self.limit).contains(&size) {
            return read(out);
        }
        let slots = self.slots.get_or_init(|| self.index());
        let Some(slot) = slots.get(blob.oid.as_str()) else {
            return read(out);
        };
        ensure!(slot.size == size, "cached Git blob size mismatch");
        // One reader per OID. Do not hold this lock during guest I/O.
        let bytes = {
            let mut cell = slot
                .bytes
                .lock()
                .map_err(|_| anyhow::anyhow!("Git blob lock poisoned"))?;
            if let Some(bytes) = cell.as_ref() {
                slot.hits.fetch_add(1, Relaxed);
                Arc::clone(bytes)
            } else {
                let mut data = Vec::new();
                if data.try_reserve_exact(size as usize).is_err() {
                    drop(cell);
                    return read(out);
                }
                read(&mut data)?;
                ensure!(data.len() as u64 == size, "short Git blob");
                Arc::clone(cell.insert(Arc::new(data)))
            }
        };
        out.write_all(&bytes)?;
        Ok(())
    }

    pub fn report(&self) {
        if env::var("ZIPCI_BLOB_CACHE_STATS").as_deref() != Ok("1") {
            return;
        }
        let (mut retained, mut hits, mut avoided) = (0u64, 0u64, 0u64);
        for slot in self.slots.get().into_iter().flat_map(|map| map.values()) {
            if let Ok(cell) = slot.bytes.lock() {
                if let Some(data) = cell.as_ref() {
                    let count = slot.hits.load(Relaxed);
                    retained += data.len() as u64;
                    hits += count;
                    avoided += data.len() as u64 * count;
                }
            }
        }
        eprintln!(
            "Git blob cache: retained_bytes={retained} avoided_reads={hits} avoided_bytes={avoided}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Entry;
    use std::{io, sync::Barrier, thread};

    fn blob(oid: &str, size: u64) -> Blob {
        Blob {
            oid: oid.to_owned(),
            kind: "file".to_owned(),
            entry: Entry {
                path: "asset".into(),
                executable: false,
                size,
            },
        }
    }

    #[test]
    fn concurrent_consumers_share_one_read_per_run() -> Result<()> {
        let data = vec![42; MIN_BYTES as usize];
        let first = blob("abc", MIN_BYTES);
        let mut alias = blob("abc", MIN_BYTES);
        alias.entry.path = "other".into();
        alias.entry.executable = true;
        let inputs = [&first, &alias];
        let calls = AtomicU64::new(0);
        let gate = Barrier::new(8);
        for run in 1..=2 {
            let cache = Cache {
                jobs: vec![&inputs],
                limit: MIN_BYTES,
                ..Cache::default()
            };
            // Planning alone, including a run of exact hits, reads no data.
            assert!(cache.slots.get().is_none());
            thread::scope(|scope| {
                for i in 0..8 {
                    let (b, gate, cache, calls, data) =
                        (inputs[i % 2], &gate, &cache, &calls, &data);
                    scope.spawn(move || {
                        let mut out = Vec::new();
                        gate.wait();
                        cache
                            .copy(b, &mut out, |dst| {
                                calls.fetch_add(1, Relaxed);
                                dst.write_all(data)?;
                                Ok(())
                            })
                            .unwrap();
                        assert_eq!(&out, data);
                    });
                }
            });
            assert_eq!(calls.load(Relaxed), run);
            assert_eq!(cache.slots.get().unwrap()["abc"].hits.load(Relaxed), 7);
        }
        Ok(())
    }

    #[test]
    fn skip_small_unique_oversized_and_over_budget_blobs() -> Result<()> {
        let blobs = [
            blob("tiny", MIN_BYTES - 1),
            blob("huge", MIN_BYTES + 1),
            blob("popular", MIN_BYTES),
            blob("other", MIN_BYTES),
            blob("unique", MIN_BYTES),
        ];
        let a = blobs.each_ref();
        let cache = Cache {
            jobs: vec![&a, &a[..4], &a[2..3]],
            limit: MIN_BYTES,
            ..Cache::default()
        };
        let calls = AtomicU64::new(0);
        for b in a {
            for _ in 0..2 {
                cache.copy(b, &mut io::sink(), |dst| {
                    calls.fetch_add(1, Relaxed);
                    dst.write_all(&vec![1; b.entry.size as usize])?;
                    Ok(())
                })?;
            }
        }
        assert_eq!(calls.load(Relaxed), 9);
        let slots = cache.slots.get().unwrap();
        assert_eq!(slots.len(), 1);
        assert!(slots.contains_key("popular"));
        Ok(())
    }

    #[test]
    fn git_transfer_reuses_bytes_but_preserves_each_manifest() -> Result<()> {
        use crate::{Repository, transfer, wire};
        use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir()?;
        let repo = Repository {
            path: dir.path().join("repo"),
            commit: String::new(),
            tree: vec![],
            readers: Default::default(),
        };
        fs::create_dir(&repo.path)?;
        ensure!(
            repo.git()
                .args(["init", "--bare", "--quiet", "--template="])
                .status()?
                .success()
        );
        let file = dir.path().join("data");
        let data = vec![0x6a; MIN_BYTES as usize];
        fs::write(&file, &data)?;
        let hash = repo
            .git()
            .args(["hash-object", "-w", "--no-filters"])
            .arg(file)
            .output()?;
        ensure!(hash.status.success());
        let oid = String::from_utf8(hash.stdout)?;
        let first = blob(oid.trim(), MIN_BYTES);
        let mut second = blob(oid.trim(), MIN_BYTES);
        second.entry.path = "tool".into();
        second.entry.executable = true;
        let (a, b) = ([&first], [&second]);
        let cache = Cache {
            jobs: vec![&a, &b],
            limit: MIN_BYTES,
            ..Cache::default()
        };
        for job in [&a, &b] {
            let mut frame = Vec::new();
            transfer(
                &repo,
                cache.select(job),
                &BTreeMap::new(),
                &[],
                None,
                &mut frame,
            )?;
            let dst = tempfile::tempdir()?;
            wire::receive_files(&mut frame.as_slice(), dst.path())?;
            let path = dst.path().join("src").join(&job[0].entry.path);
            assert_eq!(fs::read(&path)?, data);
            assert_eq!(
                fs::metadata(path)?.permissions().mode() & 0o111 != 0,
                job[0].entry.executable
            );
            if !job[0].entry.executable {
                // A second cat-file spawn or read would now fail.
                fs::rename(&repo.path, dir.path().join("offline"))?;
            }
        }
        Ok(())
    }

    #[test]
    fn a_git_reader_serves_the_next_job_only_after_complete_answers() -> Result<()> {
        use crate::{Repository, transfer, wire};
        use std::{collections::BTreeMap, fs};

        let dir = tempfile::tempdir()?;
        let repo = Repository {
            path: dir.path().join("repo"),
            commit: String::new(),
            tree: vec![],
            readers: Default::default(),
        };
        fs::create_dir(&repo.path)?;
        let init = ["init", "--bare", "--quiet", "--template="];
        ensure!(repo.git().args(init).status()?.success());
        let store = |name: &str, data: &[u8]| -> Result<Blob> {
            let file = dir.path().join(name);
            fs::write(&file, data)?;
            let hash = repo
                .git()
                .args(["hash-object", "-w", "--no-filters"])
                .arg(file)
                .output()?;
            ensure!(hash.status.success());
            let mut made = blob(String::from_utf8(hash.stdout)?.trim(), data.len() as u64);
            made.entry.path = name.into();
            Ok(made)
        };
        let (one, two) = (store("one", b"first")?, store("two", &[7; 70_000])?);
        let send = |blobs: &[&Blob]| -> Result<Vec<Vec<u8>>> {
            let cache = Cache::default();
            let mut frame = Vec::new();
            let none = BTreeMap::new();
            transfer(&repo, cache.select(blobs), &none, &[], None, &mut frame)?;
            let dst = tempfile::tempdir()?;
            wire::receive_files(&mut frame.as_slice(), dst.path())?;
            let read = |b: &&Blob| fs::read(dst.path().join("src").join(&b.entry.path));
            Ok(blobs.iter().map(read).collect::<std::io::Result<_>>()?)
        };
        let idle = || -> Vec<u32> {
            let readers = repo.readers.lock().unwrap();
            readers.iter().map(|git| git.child.id()).collect()
        };
        assert_eq!(send(&[&one, &two])?, [b"first".to_vec(), vec![7; 70_000]]);
        let first = idle();
        assert_eq!(first.len(), 1);
        // The same process answers a different request list correctly.
        assert_eq!(send(&[&two, &one])?, [vec![7; 70_000], b"first".to_vec()]);
        assert_eq!(idle(), first);

        // A reply that disagrees with the tree fails the transfer, and the
        // process that gave it is never handed to another job.
        let mut wrong = blob(&two.oid, 5);
        wrong.entry.path = "two".into();
        let error = send(&[&wrong, &one]).unwrap_err();
        assert!(error.to_string().contains("header mismatch"), "{error:#}");
        assert!(idle().is_empty());
        assert_eq!(send(&[&one])?, [b"first".to_vec()]);
        assert_ne!(idle(), first);
        Ok(())
    }

    #[test]
    fn failed_or_incomplete_reads_are_never_published() -> Result<()> {
        let b = blob("opaque", MIN_BYTES);
        let job = [&b];
        let cache = Cache {
            jobs: vec![&job; 2],
            limit: MIN_BYTES,
            ..Cache::default()
        };
        let data = vec![9; MIN_BYTES as usize];
        let mut out = Vec::new();
        assert!(
            cache
                .copy(&b, &mut out, |dst| {
                    dst.write_all(&data[..42])?;
                    Ok(())
                })
                .is_err()
        );
        assert!(
            cache
                .copy(&b, &mut out, |dst| {
                    dst.write_all(&data)?;
                    anyhow::bail!("missing Git blob delimiter")
                })
                .is_err()
        );
        assert!(out.is_empty());
        cache.copy(&b, &mut out, |dst| {
            dst.write_all(&data)?;
            Ok(())
        })?;
        assert_eq!(out, data);
        Ok(())
    }
}
