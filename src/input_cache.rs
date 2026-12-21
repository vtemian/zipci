//! Optional content-addressed transfer between trusted peers. File names and
//! executable bits belong to this job's manifest, never to the shared blobs.
use crate::wire::{self, Entry};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use tempfile::{NamedTempFile, tempfile};

// Bound the callback's entire local spool, including wire's length-prefixed
// 8 MiB metadata frame. Check the exact payload length after decoding it.
struct Stage {
    file: File,
    remaining: u64,
}
impl Write for Stage {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.remaining {
            return Err(io::Error::other("input staging limit exceeded"));
        }
        let count = self.file.write(buf)?;
        self.remaining -= count as u64;
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn hash_copy(
    src: &mut impl Read,
    dst: &mut impl Write,
    mut len: u64,
    buf: &mut [u8],
) -> Result<String> {
    let mut sha = Sha256::new();
    while len > 0 {
        let n = len.min(buf.len() as u64) as usize;
        src.read_exact(&mut buf[..n]).context("short input blob")?;
        sha.update(&buf[..n]);
        dst.write_all(&buf[..n])?;
        len -= n as u64;
    }
    Ok(format!("{:x}", sha.finalize()))
}

pub fn send(
    input: &mut impl Read,
    output: &mut impl Write,
    send_inputs: &mut dyn FnMut(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let mut stage = Stage {
        file: tempfile()?,
        remaining: wire::MAX_BYTES + 8 * 1024 * 1024 + 4,
    };
    send_inputs(&mut stage)?;
    let mut file = stage.file;
    file.rewind()?;
    let entries: Vec<Entry> = wire::recv(&mut file)?;
    wire::validate_entries(&entries)?;
    let total: u64 = entries.iter().map(|e| e.size).sum();
    let mut pos = file.stream_position()?;
    ensure!(
        file.metadata()?.len() == pos + total,
        "input payload length mismatch"
    );
    let mut buf = vec![0; 64 * 1024];
    let mut offsets = Vec::with_capacity(entries.len());
    let mut digests = Vec::with_capacity(entries.len());
    for e in &entries {
        offsets.push(pos);
        pos += e.size;
        digests.push(hash_copy(&mut file, &mut io::sink(), e.size, &mut buf)?);
    }
    wire::send(output, &entries)?;
    wire::send(output, &digests)?;
    output.flush()?;

    #[derive(serde::Deserialize)]
    #[serde(untagged, deny_unknown_fields)]
    enum Request {
        Missing(Vec<usize>),
        Failed {
            #[serde(rename = "Error")]
            message: String,
        },
    }
    let missing = match wire::recv(input).context("invalid input cache response")? {
        Request::Missing(indices) => indices,
        Request::Failed { message } => anyhow::bail!("worker input cache: {message}"),
    };
    let mut seen = HashSet::new();
    for &i in &missing {
        ensure!(
            i < entries.len() && seen.insert(&digests[i]),
            "invalid or repeated input cache request"
        );
    }
    let mut sent = 0;
    for &i in &missing {
        let size = entries[i].size;
        file.seek(SeekFrom::Start(offsets[i]))?;
        ensure!(
            io::copy(&mut Read::by_ref(&mut file).take(size), output)? == size,
            "short staged input"
        );
        sent += size;
    }
    output.flush()?;
    // The local worker can report a startup failure on this same pipe.
    // Submit the complete line in one write, including its newline.
    let summary = format!(
        "input cache: {sent}/{total} bytes sent, {}/{} files reused\n",
        entries.len() - missing.len(),
        entries.len()
    );
    let _ = io::stderr().write_all(summary.as_bytes());
    Ok(())
}

// The private spool contains each verified byte sequence once. A replacement
// or eviction between negotiation and VM launch cannot change guest input.
// A single descriptor also works for jobs containing many thousands of files.
pub struct Batch {
    entries: Vec<Entry>,
    offsets: Vec<u64>,
    file: File,
}
impl Batch {
    pub fn relay(&self, guest: &mut impl Write) -> Result<()> {
        wire::send(guest, &self.entries)?;
        let mut buf = vec![0; 64 * 1024];
        for (entry, &offset) in self.entries.iter().zip(&self.offsets) {
            let mut pos = 0;
            while pos < entry.size {
                let n = (entry.size - pos).min(buf.len() as u64) as usize;
                self.file.read_exact_at(&mut buf[..n], offset + pos)?;
                guest.write_all(&buf[..n])?;
                pos += n as u64;
            }
        }
        guest.flush()?;
        Ok(())
    }
}

fn open_blob(path: &Path, uid: u32, len: u64) -> Result<Option<File>> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.uid() == uid && m.mode() & 0o7777 == 0o400 && m.len() == len,
        "invalid input cache blob"
    );
    Ok(Some(file))
}

pub fn receive(root: &Path, input: &mut impl Read, output: &mut impl Write) -> Result<Batch> {
    // Drain both manifest frames before replying, even on a bad cache root.
    // The coordinator may still be writing to a pipe with limited capacity.
    let entries: Vec<Entry> = wire::recv(input)?;
    let digests: Vec<String> = wire::recv(input)?;
    wire::validate_entries(&entries)?;
    // SAFETY: geteuid has no preconditions or pointer arguments.
    let uid = unsafe { libc::geteuid() };
    let meta = root
        .symlink_metadata()
        .context("missing input cache directory")?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o7777 == 0o700,
        "input cache must be an owned mode 0700 directory"
    );
    ensure!(
        digests.len() == entries.len()
            && digests.iter().all(|d| d.len() == 64
                && d.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
        "invalid input cache digests"
    );

    let mut file = tempfile()?;
    let mut offsets = Vec::with_capacity(entries.len());
    let mut unique = HashMap::new();
    let mut missing = vec![];
    let mut buf = vec![0; 64 * 1024];
    let mut pos = 0u64;
    for (i, (e, digest)) in entries.iter().zip(&digests).enumerate() {
        if let Some(&(offset, size)) = unique.get(digest) {
            ensure!(size == e.size, "conflicting input blob lengths");
            offsets.push(offset);
            continue;
        }
        unique.insert(digest, (pos, e.size));
        offsets.push(pos);
        pos += e.size;
        if let Some(mut blob) = open_blob(&root.join(digest), uid, e.size)? {
            ensure!(
                hash_copy(&mut blob, &mut file, e.size, &mut buf)? == *digest,
                "corrupt input cache blob"
            );
        } else {
            missing.push(i);
            file.seek(SeekFrom::Start(pos))?;
        }
    }
    wire::send(output, &missing)?;
    output.flush()?;

    for i in missing {
        let digest = &digests[i];
        let path = root.join(digest);
        let size = entries[i].size;
        let mut temp = NamedTempFile::new_in(root)?;
        ensure!(
            hash_copy(input, &mut temp, size, &mut buf)? == *digest,
            "received input digest mismatch"
        );
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o400))?;
        // Never overwrite an earlier publisher. Reopen and verify the winning
        // inode even if two workers computed the same miss concurrently.
        if let Err(e) = temp.persist_noclobber(&path) {
            if e.error.kind() != io::ErrorKind::AlreadyExists {
                return Err(e.into());
            }
        }
        let mut blob = open_blob(&path, uid, size)?.context("input blob disappeared")?;
        file.seek(SeekFrom::Start(offsets[i]))?;
        ensure!(
            hash_copy(&mut blob, &mut file, size, &mut buf)? == *digest,
            "corrupt input cache blob"
        );
    }
    Ok(Batch {
        entries,
        offsets,
        file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixStream, thread, time::Duration};

    fn root() -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    fn inputs(bytes: &[u8]) -> Result<Vec<u8>> {
        let entries = ["a", "b", "c"].map(|name| Entry {
            path: format!("src/{name}"),
            executable: name == "b",
            size: 3,
        });
        let mut frame = vec![];
        wire::send(&mut frame, &entries)?;
        frame.extend_from_slice(bytes);
        Ok(frame)
    }

    fn transmit(staged: &[u8], request: &[usize]) -> Result<Vec<u8>> {
        let mut response = vec![];
        wire::send(&mut response, &request)?;
        let mut sent = vec![];
        send(&mut &response[..], &mut sent, &mut |file| {
            Ok(file.write_all(staged)?)
        })?;
        Ok(sent)
    }

    #[test]
    fn cold_warm_and_partial_transfers_preserve_modes_and_duplicates() -> Result<()> {
        let dir = root()?;
        for (data, expected) in [
            (b"abcabcxyz", vec![0, 2]),
            (b"abcabcxyz", vec![]),
            (b"abcabcfoo", vec![2]),
        ] {
            let frame = inputs(data)?;
            let sent = transmit(&frame, &expected)?;
            let mut input = &sent[..];
            let mut response = vec![];
            let batch = receive(dir.path(), &mut input, &mut response)?;
            let missing: Vec<usize> = wire::recv(&mut &response[..])?;
            assert_eq!(missing, expected);
            assert!(input.is_empty());
            let mut guest = vec![];
            batch.relay(&mut guest)?;
            assert_eq!(guest, frame);
        }
        assert_eq!(fs::read_dir(dir.path())?.count(), 3);
        Ok(())
    }

    #[test]
    fn cached_content_is_verified_and_pinned_before_relay() -> Result<()> {
        let dir = root()?;
        let frame = inputs(b"abcabcabc")?;
        let cold = transmit(&frame, &[0])?;
        receive(dir.path(), &mut &cold[..], &mut vec![])?;
        let warm = transmit(&frame, &[])?;
        let batch = receive(dir.path(), &mut &warm[..], &mut vec![])?;
        let path = dir.path().join(format!("{:x}", Sha256::digest(b"abc")));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        fs::write(&path, b"bad")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400))?;
        let mut guest = vec![];
        batch.relay(&mut guest)?;
        assert_eq!(guest, frame);
        assert!(receive(dir.path(), &mut &warm[..], &mut vec![]).is_err());
        let target = dir.path().join("target");
        fs::write(&target, b"abc")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o400))?;
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink(target, path)?;
        assert!(receive(dir.path(), &mut &warm[..], &mut vec![]).is_err());
        Ok(())
    }

    #[test]
    fn malformed_payloads_and_requests_fail_closed() -> Result<()> {
        let dir = root()?;
        let frame = inputs(b"abcabcabc")?;
        for request in [vec![0, 0], vec![0, 1], vec![3]] {
            assert!(transmit(&frame, &request).is_err());
        }
        for data in [b"too short!".as_slice(), b"short"] {
            assert!(transmit(&inputs(data)?, &[0]).is_err());
        }
        let mut sent = transmit(&frame, &[0])?;
        *sent.last_mut().unwrap() ^= 1;
        assert!(receive(dir.path(), &mut &sent[..], &mut vec![]).is_err());
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        let mut response = vec![];
        wire::send(
            &mut response,
            &serde_json::json!({"Error": "cache unavailable"}),
        )?;
        let error = send(&mut &response[..], &mut vec![], &mut |file| {
            Ok(file.write_all(&frame)?)
        })
        .unwrap_err();
        assert!(error.to_string().contains("cache unavailable"));
        Ok(())
    }

    #[test]
    fn concurrent_misses_publish_one_verified_blob() -> Result<()> {
        let dir = root()?;
        let path = dir.path();
        let frame = inputs(b"abcabcabc")?;
        let manifest = transmit(&frame, &[])?;
        thread::scope(|scope| -> Result<()> {
            let mut peers = vec![];
            for _ in 0..2 {
                let (mut client, server) = UnixStream::pair()?;
                client.set_read_timeout(Some(Duration::from_secs(5)))?;
                let handle = scope.spawn(move || receive(path, &mut &server, &mut &server));
                client.write_all(&manifest)?;
                let missing: Vec<usize> = wire::recv(&mut client)?;
                assert_eq!(missing, [0]);
                peers.push((client, handle));
            }
            // Both workers have confirmed a miss before either gets the bytes.
            for (client, _) in &mut peers {
                client.write_all(b"abc")?;
            }
            for (_, handle) in peers {
                let mut guest = vec![];
                handle.join().unwrap()?.relay(&mut guest)?;
                assert_eq!(guest, frame);
            }
            Ok(())
        })?;
        assert_eq!(fs::read_dir(path)?.count(), 1);
        Ok(())
    }
}
