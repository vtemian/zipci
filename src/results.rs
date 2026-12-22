//! Read an attempt's exported artifacts without following links.
mod junit;

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const MAX_PREVIOUS: usize = 10;
pub(crate) const MAX_DOWNLOAD: u64 = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_PATH: usize = 1024;
const MAX_DEPTH: usize = 32;
const FLAGS: i32 = libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY;

#[derive(Serialize)]
struct Artifact {
    job: String,
    path: String,
    bytes: u64,
    downloadable: bool,
}

fn root(dir: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(FLAGS | libc::O_DIRECTORY)
        .open(dir)
}

// Each step is relative to an open directory, even if a component is replaced
// between listing and opening the file. The caller validates every component.
fn child(parent: &File, name: &CStr, directory: bool) -> io::Result<File> {
    let flags = FLAGS | if directory { libc::O_DIRECTORY } else { 0 };
    // SAFETY: parent and the NUL-terminated name are live, and O_CREAT is unset.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor with no other owner.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn read_file(dir: &File, path: &str, limit: u64) -> Result<Vec<u8>> {
    ensure!(
        path.len() <= MAX_PATH
            && path.split('/').count() <= MAX_DEPTH
            && crate::wire::path_ok(path)
            && path
                .split_once('/')
                .is_some_and(|(job, _)| crate::name_ok(job)),
        "invalid artifact path"
    );
    let mut file = dir.try_clone()?;
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        file = child(&file, &CString::new(part)?, parts.peek().is_some())?;
    }
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.nlink() == 1, "invalid artifact");
    ensure!(meta.len() <= limit, "artifact exceeds size limit");
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 == meta.len(),
        "artifact changed during read"
    );
    Ok(data)
}

pub(crate) fn download(dir: &Path, relative: &str) -> Result<Vec<u8>> {
    read_file(&root(dir)?, relative, MAX_DOWNLOAD)
}

struct Directory(*mut libc::DIR);
impl Drop for Directory {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the open directory stream.
        unsafe { libc::closedir(self.0) };
    }
}

#[derive(Default)]
struct Listing {
    files: Vec<Artifact>,
    visited: usize,
    skipped: bool,
}

impl Listing {
    fn walk(&mut self, dir: File, prefix: &str, depth: usize) -> Result<()> {
        let reader = dir.try_clone()?;
        // SAFETY: reader is open and remains owned here if fdopendir fails.
        let ptr = unsafe { libc::fdopendir(reader.as_raw_fd()) };
        if ptr.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let _ = reader.into_raw_fd(); // Closed by closedir after ownership transfer.
        let stream = Directory(ptr);
        loop {
            // SAFETY: stream stays open and nobody else reads this directory stream.
            let entry = unsafe { libc::readdir(stream.0) };
            if entry.is_null() {
                break;
            }
            // SAFETY: d_name is NUL terminated and used only before the next readdir.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            if self.visited == MAX_ENTRIES {
                self.skipped = true;
                break;
            }
            self.visited += 1;
            let Ok(part) = name.to_str() else {
                self.skipped = true;
                continue;
            };
            let path = format!("{prefix}{part}");
            if path.len() > MAX_PATH
                || !crate::wire::path_ok(&path)
                || (depth == 1 && !crate::name_ok(part))
            {
                self.skipped = true;
                continue;
            }
            let Ok(file) = child(&dir, name, depth == 1) else {
                self.skipped = true;
                continue;
            };
            let meta = file.metadata()?;
            if meta.is_dir() && depth < MAX_DEPTH {
                self.walk(file, &format!("{path}/"), depth + 1)?;
            } else if meta.is_file() && meta.nlink() == 1 {
                self.files.push(Artifact {
                    job: path.split_once('/').context("missing job")?.0.to_owned(),
                    path,
                    bytes: meta.len(),
                    downloadable: meta.len() <= MAX_DOWNLOAD,
                });
            } else {
                self.skipped = true;
            }
        }
        Ok(())
    }
}

fn scan(dir: &Path) -> Result<(Listing, Vec<junit::Case>, Vec<String>)> {
    let mut listing = Listing::default();
    let folder = match root(dir) {
        Ok(folder) => folder,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((listing, vec![], vec![])),
        Err(e) => return Err(e.into()),
    };
    listing.walk(folder.try_clone()?, "", 1)?;
    listing.files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut warnings = Vec::new();
    if listing.skipped {
        warnings.push(
            "Some artifact entries were unsafe, unreadable or over the listing limit.".into(),
        );
    }
    let cases = junit::collect(&folder, &listing.files, &mut warnings);
    Ok((listing, cases, warnings))
}

/// Callers select attempts from the same project and visibility scope, newest first.
pub(crate) fn report(dir: &Path, previous: &[PathBuf]) -> Result<Value> {
    let (listing, mut cases, mut warnings) = scan(dir)?;
    if !cases.is_empty() {
        junit::history(&mut cases, previous, &mut warnings);
    }
    Ok(json!({"artifacts":listing.files, "tests":junit::summary(cases), "warnings":warnings}))
}

pub(crate) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let (mut dir, mut file, mut json) = (None, None, false);
    let mut previous = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--artifacts" if dir.is_none() => {
                dir = Some(PathBuf::from(
                    args.next().context("missing artifacts directory")?,
                ))
            }
            "--previous" if file.is_none() => {
                let prior = args
                    .next()
                    .filter(|s| !s.starts_with("--"))
                    .context("missing previous artifacts directory")?;
                previous.push(PathBuf::from(prior));
            }
            "--download" if file.is_none() && !json && previous.is_empty() => {
                file = Some(args.next().context("missing artifact path")?)
            }
            "--json" if !json && file.is_none() => json = true,
            _ => {
                bail!(
                    "usage: zipci server results --artifacts DIR [[--previous DIR ...] --json | --download JOB/FILE]"
                )
            }
        }
    }
    let dir = dir.context("missing --artifacts DIR")?;
    if let Some(path) = file {
        io::stdout().lock().write_all(&download(&dir, &path)?)?;
    } else {
        println!("{}", report(&dir, &previous)?);
    }
    Ok(())
}
