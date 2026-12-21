//! Only the coordinator resolves a job's declared keys. The directory
//! descriptor pins lookup across rotations and never enters a child.
use super::{MAX_VALUE, Values, validate};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::CString,
    fs::{File, Metadata},
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

fn private(m: &Metadata) -> bool {
    // SAFETY: geteuid has no arguments or preconditions.
    m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0
}

fn read(directory: &File, name: &str) -> Result<String> {
    let name = CString::new(name)?;
    // SAFETY: the directory and NUL-terminated validated name remain
    // live. The returned descriptor is adopted once on successful open.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    ensure!(fd >= 0, "missing or inaccessible job secret");
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    ensure!(
        private(&meta) && meta.is_file() && meta.nlink() == 1,
        "job secrets require private, owned regular files without links"
    );
    let mut value = String::new();
    file.take((MAX_VALUE + 3) as u64)
        .read_to_string(&mut value)?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    Ok(value)
}

fn from_dir(path: &Path, names: &[String], excluded: &[&Path]) -> Result<Values> {
    validate(names)?;
    ensure!(path.is_absolute(), "ZIPCI_SECRETS_DIR must be absolute");
    let directory = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("cannot open ZIPCI_SECRETS_DIR")?;
    ensure!(
        private(&directory.metadata()?),
        "ZIPCI_SECRETS_DIR must be private and owned by the coordinator"
    );
    let real = path.canonicalize()?;
    for root in excluded {
        ensure!(
            !real.starts_with(root.canonicalize()?),
            "keep secrets outside the repository and cache"
        );
    }
    let pairs = names
        .iter()
        .map(|name| Ok((name.clone(), read(&directory, name)?)))
        .collect::<Result<Vec<_>>>()?;
    Values::new(pairs)
}

pub fn load(
    names: &[String],
    repo: &Path,
    state: &Path,
    shared: Option<&Path>,
) -> Result<Option<Values>> {
    if names.is_empty() {
        return Ok(None);
    }
    let root = env::var_os("ZIPCI_SECRETS_DIR").context("job requires ZIPCI_SECRETS_DIR")?;
    let mut excluded = vec![repo, state];
    excluded.extend(shared);
    from_dir(&PathBuf::from(root), names, &excluded).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn load_only_declared_private_keys_and_trim_one_line_ending() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        let file = root.join("TOKEN");
        let load = || from_dir(root, &["TOKEN".into()], &[]);
        assert!(load().is_err());
        fs::write(&file, "fixture\r\n")?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        assert!(load().is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        fs::write(root.join("OTHER"), "unused")?;
        assert_eq!(load()?.pairs, [("TOKEN".to_owned(), "fixture".to_owned())]);
        assert!(from_dir(root, &["TOKEN".into()], &[root]).is_err());
        for v in [vec![], vec![0], vec![255], vec![b'x'; MAX_VALUE + 1]] {
            fs::write(&file, v)?;
            assert!(load().is_err());
        }
        fs::write(&file, "fixture")?;
        fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
        assert!(load().is_err());
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        let other = root.join("link");
        fs::hard_link(&file, &other)?;
        assert!(load().is_err());
        fs::remove_file(&file)?;
        symlink(other, file)?;
        assert!(load().is_err());
        Ok(())
    }
}
