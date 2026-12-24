//! Content-addressed artifact files and trusted, mounted worker caches.
//!
//! Each store owns its inodes. A transfer across stores first copies to a
//! private staging directory on the destination filesystem, so modification
//! or eviction on one worker cannot affect another worker's local results.

use crate::{Product, cache_read, wire};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

fn file_id(path: &Path, entry: &wire::Entry) -> Result<String> {
    let mut sha = Sha256::new();
    sha.update([u8::from(entry.executable)]);
    let mut file = File::open(path)?;
    ensure!(
        io::copy(&mut file, &mut sha)? == entry.size,
        "artifact changed during hashing: {}",
        path.display()
    );
    Ok(format!("{:x}", sha.finalize()))
}

fn directory(path: &Path) -> Result<()> {
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "expected cache directory: {}",
        path.display()
    );
    Ok(())
}

fn ensure_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    directory(path)
}

/// Intern files in a private, freshly received output tree before publishing.
/// Each new blob appears at its final name only after the data is complete
/// and the mode is read-only. A racing writer must verify the winning blob.
pub(crate) fn deduplicate(state: &Path, outputs: &Path) -> Result<()> {
    let entries = wire::scan(outputs)?;
    if entries.is_empty() {
        return Ok(());
    }
    let blobs = state.join("blobs");
    ensure_dir(&blobs)?;
    let staging = tempfile::Builder::new()
        .prefix(".link-")
        .tempdir_in(&blobs)?;
    let link = staging.path().join("file");
    for entry in entries {
        let file = outputs.join(&entry.path);
        let id = file_id(&file, &entry)?;
        let bucket = blobs.join(&id[..2]);
        ensure_dir(&bucket)?;
        let blob = bucket.join(&id[2..]);
        let mode = if entry.executable { 0o500 } else { 0o400 };
        fs::set_permissions(&file, fs::Permissions::from_mode(mode))?;
        match fs::hard_link(&file, &blob) {
            Ok(()) => continue,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).context("cache filesystem must support hard links"),
        }
        // Pin the winning inode before validating it, then replace the
        // staged duplicate in a single rename without modifying the winner.
        fs::hard_link(&blob, &link)?;
        let metadata = link.symlink_metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.permissions().mode() & 0o7777 == mode
                && metadata.len() == entry.size
                && file_id(&link, &entry)? == id,
            "corrupt cache blob: {}",
            blob.display()
        );
        fs::rename(&link, file)?;
    }
    Ok(())
}

fn object(root: &Path, key: &str) -> Result<PathBuf> {
    ensure!(
        key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid cache key"
    );
    directory(root)?;
    let objects = root.join("objects");
    match objects.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        metadata => ensure!(metadata?.is_dir(), "invalid cache objects directory"),
    }
    Ok(objects.join(key))
}

/// Probe an existing trusted mount without creating any files, even on a miss.
pub(crate) fn peek(shared: &Path, key: &str) -> Result<Option<Product>> {
    cache_read(&object(shared, key)?)
}

fn identical(product: Product, expected: &str) -> Result<Product> {
    ensure!(
        product.digest == expected,
        "workers produced different outputs for the same key; disable caching for this job"
    );
    Ok(product)
}

fn install(root: &Path, key: &str, source: Product) -> Result<Product> {
    let destination = object(root, key)?;
    if let Some(existing) = cache_read(&destination)? {
        return identical(existing, &source.digest);
    }
    let objects = root.join("objects");
    ensure_dir(&objects)?;
    let stage = tempfile::Builder::new()
        .prefix(".transfer-")
        .tempdir_in(&objects)?;
    let outputs = stage.path().join("outputs");
    wire::copy_tree_cache(&source.path, &outputs)?;
    ensure!(
        wire::tree_digest(&outputs)? == source.digest,
        "artifact changed in transit"
    );
    deduplicate(root, &outputs)?;
    fs::write(stage.path().join("digest"), &source.digest)?;
    match fs::rename(stage.path(), &destination) {
        Ok(()) => Ok(Product {
            path: destination.join("outputs"),
            digest: source.digest,
        }),
        Err(err) => {
            // Another worker may have won the atomic directory rename.
            let winner = cache_read(&destination)?.ok_or(err)?;
            identical(winner, &source.digest)
        }
    }
}

// The digest another worker recorded for a key, without reading its files.
fn recorded(root: &Path, key: &str) -> Result<Option<String>> {
    let entry = object(root, key)?;
    match entry.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        meta => ensure!(meta?.is_dir(), "invalid cache entry: {}", entry.display()),
    }
    let record = entry.join("digest");
    ensure!(record.symlink_metadata()?.is_file(), "invalid cache record");
    let digest = fs::read_to_string(&record)?.trim().to_owned();
    ensure!(
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "malformed cache record"
    );
    Ok(Some(digest))
}

/// Publish a verified result. If the key is already present, compare only
/// the recorded digests: a conflict is an error, and whoever later imports
/// the shared entry verifies every byte before using it. Rehashing it here
/// would cost each warm hit the whole artifact again.
pub(crate) fn offer(shared: &Path, key: &str, source: Product) -> Result<()> {
    if let Some(existing) = recorded(shared, key)? {
        ensure!(
            existing == source.digest,
            "workers produced different outputs for the same key; disable caching for this job"
        );
        // Names, sizes and modes cost one stat per file. A copy that lost
        // or truncated a file takes the verifying path below and stops
        // this run, not only the next worker that imports it.
        let there = object(shared, key)?.join("outputs");
        if let (Ok(theirs), Ok(ours)) = (wire::scan_cache(&there), wire::scan_cache(&source.path)) {
            if theirs == ours {
                return Ok(());
            }
        }
    }
    install(shared, key, source)?;
    Ok(())
}

pub(crate) fn fetch(local: &Path, shared: &Path, key: &str) -> Result<Option<Product>> {
    if let Some(hit) = peek(local, key)? {
        return Ok(Some(hit));
    }
    peek(shared, key)?
        .map(|src| install(local, key, src))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{MetadataExt, symlink},
        thread,
    };

    fn seed(root: &Path, key: &str, data: &[u8]) -> Result<PathBuf> {
        let path = root.join("objects").join(key);
        let outputs = path.join("outputs");
        fs::create_dir_all(&outputs)?;
        fs::write(outputs.join("data"), data)?;
        fs::write(outputs.join("tool"), data)?;
        fs::set_permissions(outputs.join("tool"), fs::Permissions::from_mode(0o755))?;
        let digest = wire::tree_digest(&outputs)?;
        deduplicate(root, &outputs)?;
        fs::write(path.join("digest"), &digest)?;
        assert_eq!(wire::tree_digest_cache(&outputs)?, digest);
        Ok(outputs)
    }

    fn publish(local: &Path, shared: &Path, key: &str) -> Result<()> {
        offer(
            shared,
            key,
            peek(local, key)?.context("missing local result")?,
        )
    }

    fn inode(path: &Path, name: &str) -> Result<u64> {
        Ok(path.join(name).metadata()?.ino())
    }

    #[test]
    fn only_equal_contents_and_modes_share_inodes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let a = seed(temp.path(), &"a".repeat(64), b"one")?;
        let b = seed(temp.path(), &"b".repeat(64), b"one")?;
        let c = seed(temp.path(), &"c".repeat(64), b"two")?;
        assert_eq!(inode(&a, "data")?, inode(&b, "data")?);
        assert_eq!(inode(&a, "tool")?, inode(&b, "tool")?);
        assert_ne!(inode(&a, "data")?, inode(&a, "tool")?);
        assert_ne!(inode(&a, "data")?, inode(&c, "data")?);
        assert!(a.join("data").metadata()?.permissions().readonly());
        assert!(wire::scan(&a).is_err());
        let exported = temp.path().join("exported");
        wire::copy_tree_cache(&a, &exported)?;
        assert_ne!(inode(&a, "data")?, inode(&exported, "data")?);
        assert_eq!(wire::tree_digest(&exported)?, wire::tree_digest_cache(&a)?);
        Ok(())
    }

    #[test]
    fn republishing_skips_an_intact_copy_and_reports_a_damaged_one() -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let key = "a".repeat(64);
        seed(local.path(), &key, b"one")?;
        publish(local.path(), remote.path(), &key)?;
        let copy = remote.path().join("objects").join(&key).join("outputs");
        let before = inode(&copy, "data")?;
        publish(local.path(), remote.path(), &key)?;
        assert_eq!(inode(&copy, "data")?, before);

        // A lost file, a truncated file and a changed mode are all visible
        // without reading a byte.
        let writable = |path: &Path| fs::set_permissions(path, fs::Permissions::from_mode(0o755));
        writable(&copy)?;
        fs::remove_file(copy.join("tool"))?;
        assert!(publish(local.path(), remote.path(), &key).is_err());
        fs::write(copy.join("tool"), b"on")?;
        assert!(publish(local.path(), remote.path(), &key).is_err());

        // Another worker's different result for the key is a conflict.
        let other = tempfile::tempdir()?;
        seed(other.path(), &key, b"two")?;
        let error = publish(other.path(), remote.path(), &key).unwrap_err();
        assert!(error.to_string().contains("different outputs"), "{error:#}");
        Ok(())
    }

    #[test]
    fn racing_workers_publish_one_verified_result_and_fetch_independent_files() -> Result<()> {
        let publisher = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let reader = tempfile::tempdir()?;
        let key = "a".repeat(64);
        let origin = seed(publisher.path(), &key, b"one")?;
        assert!(peek(remote.path(), &key)?.is_none());
        assert!(fetch(reader.path(), remote.path(), &key)?.is_none());
        assert!(!remote.path().join("objects").exists());
        assert!(!reader.path().join("objects").exists());
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| publish(publisher.path(), remote.path(), &key).unwrap());
            }
        });
        let shared = peek(remote.path(), &key)?.unwrap();
        let local = fetch(reader.path(), remote.path(), &key)?.unwrap();
        assert_eq!(local.digest, shared.digest);
        assert_eq!(
            local.path,
            reader.path().join("objects").join(&key).join("outputs")
        );
        assert_ne!(inode(&origin, "data")?, inode(&shared.path, "data")?);
        assert_ne!(inode(&local.path, "data")?, inode(&shared.path, "data")?);
        assert_eq!(fs::read_dir(remote.path().join("objects"))?.count(), 1);
        Ok(())
    }

    #[test]
    fn conflicting_or_corrupt_shared_results_cannot_replace_valid_results() -> Result<()> {
        let publisher = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let reader = tempfile::tempdir()?;
        let key = "a".repeat(64);
        seed(publisher.path(), &key, b"one")?;
        let other = seed(remote.path(), &key, b"two")?;
        assert!(publish(publisher.path(), remote.path(), &key).is_err());
        let file = other.join("data");
        assert_eq!(fs::read(&file)?, b"two");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        fs::write(&file, b"bad")?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o400))?;
        assert!(fetch(reader.path(), remote.path(), &key).is_err());
        assert!(seed(remote.path(), &"b".repeat(64), b"two").is_err());
        assert!(peek(reader.path(), &key)?.is_none());
        assert!(peek(remote.path(), "../escape").is_err());
        symlink(remote.path().join("objects"), reader.path().join("objects"))?;
        assert!(peek(reader.path(), &key).is_err());
        Ok(())
    }
}
