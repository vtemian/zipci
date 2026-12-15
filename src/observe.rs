//! Optional Linux guest tracing for deterministic jobs with a private checkout.
//! This is an optimization hint. The host must still key the entire tree shape,
//! and modes. Preserve sizes unless the job explicitly excludes metadata
//! dependencies on selected files. An absent manifest requires the exact key.
use anyhow::Result;

#[cfg(not(target_os = "linux"))]
pub(crate) fn guest(_command: &str) -> Result<()> {
    anyhow::bail!("file observation requires a Linux guest")
}

#[cfg(target_os = "linux")]
pub(crate) fn guest(command: &str) -> Result<()> {
    use anyhow::Context;
    let out = std::env::var_os("ZIPCI_OUT").context("ZIPCI_OUT is unset")?;
    linux::run(
        command,
        &std::env::current_dir()?,
        std::path::Path::new(&out),
    )
}

#[cfg(target_os = "linux")]
mod linux {
    use crate::wire;
    use anyhow::{Result, ensure};
    use std::{
        collections::{BTreeMap, BTreeSet},
        ffi::CString,
        fs::{self, File},
        io::{self, Read, Write},
        mem::size_of,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::{ffi::OsStrExt, process::CommandExt},
        },
        path::Path,
        process::Command,
        sync::mpsc,
        thread,
        time::Duration,
    };

    const MANIFEST: &str = ".zipci-reads-v1";
    const READ: u32 = libc::IN_OPEN | libc::IN_ACCESS;
    const CHANGE: u32 = libc::IN_MODIFY
        | libc::IN_ATTRIB
        | libc::IN_CLOSE_WRITE
        | libc::IN_MOVE_SELF
        | libc::IN_DELETE_SELF;
    const CREATION: u32 = libc::IN_CREATE | libc::IN_MOVED_TO;

    struct Watch {
        queue: File,
        sources: BTreeMap<i32, String>,
        output: i32,
        trace: Trace,
    }

    #[derive(Default)]
    struct Trace {
        reads: BTreeSet<String>,
        incomplete: bool,
        collision: bool,
    }

    fn add(queue: &File, path: &Path, mask: u32) -> Result<i32> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: queue owns a live inotify descriptor, path is NUL terminated.
        let wd = unsafe {
            libc::inotify_add_watch(
                queue.as_raw_fd(),
                path.as_ptr(),
                mask | libc::IN_DONT_FOLLOW,
            )
        };
        if wd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(wd)
    }

    impl Watch {
        fn install(src: &Path, out: &Path) -> Result<Self> {
            // SAFETY: inotify_init1 takes only flags and returns a new descriptor.
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error().into());
            }
            // SAFETY: the successful call above transfers ownership to this File.
            let queue = unsafe { File::from_raw_fd(fd) };
            let output = add(
                &queue,
                out,
                CREATION | libc::IN_ONLYDIR | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF,
            )?;
            let mut sources = BTreeMap::new();
            // The input transport guarantees regular files with unique inodes.
            // Recheck here and abandon observation if even one watch fails.
            for entry in wire::scan(src)? {
                let wd = add(&queue, &src.join(&entry.path), READ | CHANGE)?;
                ensure!(
                    wd != output && sources.insert(wd, entry.path).is_none(),
                    "ambiguous watch"
                );
            }
            Ok(Self {
                queue,
                sources,
                output,
                trace: Trace::default(),
            })
        }

        fn events(&mut self, mut bytes: &[u8]) -> Result<()> {
            while !bytes.is_empty() {
                let len = size_of::<libc::inotify_event>();
                ensure!(bytes.len() >= len, "truncated inotify header");
                // SAFETY: the complete fixed-size C header is in bounds. Its
                // fields are integers and the byte slice need not be aligned.
                let event = unsafe {
                    bytes
                        .as_ptr()
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                bytes = &bytes[len..];
                ensure!(bytes.len() >= event.len as usize, "truncated inotify name");
                let (name, rest) = bytes.split_at(event.len as usize);
                bytes = rest;

                if event.wd == self.output
                    && event.mask & CREATION != 0
                    && event.mask & !(CREATION | libc::IN_ISDIR) == 0
                    && name.last() == Some(&0)
                {
                    self.trace.collision |=
                        name.split(|&b| b == 0).next() == Some(MANIFEST.as_bytes());
                } else if event.mask & READ != 0
                    && event.mask & !READ == 0
                    && name.is_empty()
                    && self.sources.contains_key(&event.wd)
                {
                    self.trace.reads.insert(self.sources[&event.wd].clone());
                } else {
                    // Includes queue overflow, unexpected descriptors, watch
                    // removal, unmounts and any write or move of an input.
                    self.trace.incomplete = true;
                }
            }
            Ok(())
        }

        fn drain(&mut self) -> Result<()> {
            let mut buf = [0u8; 65536];
            // A runaway writer must not keep the collector alive forever.
            for _ in 0..64 {
                match self.queue.read(&mut buf) {
                    Ok(0) => anyhow::bail!("inotify queue closed"),
                    Ok(n) => self.events(&buf[..n])?,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            anyhow::bail!("inotify queue saturated")
        }

        fn start(mut self) -> io::Result<(mpsc::Sender<()>, thread::JoinHandle<Trace>)> {
            let (stop, rx) = mpsc::channel();
            let join = thread::Builder::new().spawn(move || {
                // Drain during long jobs and once more after shell exit.
                loop {
                    let done = !matches!(
                        rx.recv_timeout(Duration::from_millis(10)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    );
                    if self.drain().is_err() {
                        self.trace.incomplete = true;
                        break;
                    }
                    if done {
                        break;
                    }
                }
                self.trace
            })?;
            Ok((stop, join))
        }
    }

    fn check_reserved(path: &Path) -> Result<()> {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
            Ok(_) => anyhow::bail!("{MANIFEST} is reserved for ZipCI"),
        }
    }

    pub(super) fn run(command: &str, src: &Path, out: &Path) -> Result<()> {
        let manifest = out.join(MANIFEST);
        check_reserved(&manifest)?;
        let watcher = Watch::install(src, out).ok().and_then(|w| w.start().ok());
        let mut child = Command::new("/bin/sh")
            .arg("-ec")
            .arg(command)
            .current_dir(src)
            .env("ZIPCI_OUT", out)
            .process_group(0)
            .spawn()?;
        let pgid = child.id() as libc::pid_t;
        let status = child.wait()?;
        // Check before the final queue drain: a worker finishing between a
        // drain and this check could otherwise read files without detection.
        // SAFETY: signal 0 checks group existence without sending a signal.
        // Detached processes and inherited input fds are outside the contract.
        let group_finished = unsafe { libc::kill(-pgid, 0) } < 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        let trace = watcher.and_then(|(stop, join)| {
            drop(stop);
            join.join().ok()
        });
        ensure!(status.success(), "observed command failed: {status}");
        check_reserved(&manifest)?;
        let Some(trace) = trace else { return Ok(()) };
        ensure!(!trace.collision, "{MANIFEST} is reserved for ZipCI");
        if trace.incomplete || !group_finished {
            return Ok(());
        }
        let data = serde_json::to_vec(&trace.reads)?;
        if data.len() <= 8 * 1024 * 1024 {
            File::options()
                .write(true)
                .create_new(true)
                .open(manifest)?
                .write_all(&data)?;
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::{os::unix::fs::symlink, path::PathBuf};

        // Open writable fixture files only in a dedicated child. A parallel
        // test can fork while fs::write holds a descriptor in this process.
        // Its inherited copy may delay IN_CLOSE_WRITE until after watches
        // are active, or make a freshly written script fail with ETXTBSY.
        fn write_source(path: &Path, contents: &str) -> Result<()> {
            let status = Command::new("/bin/sh")
                .args(["-ec", r#"printf '%s' "$1" > "$2""#, "fixture", contents])
                .arg(path)
                .status()?;
            ensure!(status.success(), "writing fixture: {status}");
            Ok(())
        }

        fn fixture() -> Result<(tempfile::TempDir, PathBuf, PathBuf)> {
            let dir = tempfile::tempdir()?;
            let src = dir.path().join("src");
            let out = dir.path().join("out");
            fs::create_dir_all(src.join("nested"))?;
            fs::create_dir(&out)?;
            for name in ["nested/input", "unused", "a file"] {
                write_source(&src.join(name), name)?;
            }
            Ok((dir, src, out))
        }

        #[test]
        fn records_sorted_unique_reads_from_children() -> Result<()> {
            let (_dir, src, out) = fixture()?;
            run(
                r#"cat nested/input 'a file' nested/input > "$ZIPCI_OUT/result""#,
                &src,
                &out,
            )?;
            let paths: Vec<String> = serde_json::from_slice(&fs::read(out.join(MANIFEST))?)?;
            assert_eq!(paths, ["a file", "nested/input"]);
            assert_eq!(
                fs::read_to_string(out.join("result"))?,
                "nested/inputa filenested/input"
            );
            Ok(())
        }

        #[test]
        fn tracks_executable_and_input_redirect_without_data_reads() -> Result<()> {
            let (_dir, src, out) = fixture()?;
            write_source(&src.join("script"), "#!/bin/sh\n: < nested/input\n")?;
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(src.join("script"), fs::Permissions::from_mode(0o755))?;
            run("./script", &src, &out)?;
            let paths: Vec<String> = serde_json::from_slice(&fs::read(out.join(MANIFEST))?)?;
            assert_eq!(paths, ["nested/input", "script"]);
            Ok(())
        }

        #[test]
        fn unsupported_source_or_mutation_executes_once_without_a_manifest() -> Result<()> {
            for mode in ["unsupported", "write", "move", "chmod", "delete"] {
                let (_dir, src, out) = fixture()?;
                let cmd = match mode {
                    "unsupported" => {
                        symlink("unused", src.join("link"))?;
                        "cat unused"
                    }
                    "write" => "echo rewrite > unused",
                    "move" => "mv unused moved",
                    "chmod" => "chmod +x unused",
                    _ => "rm unused",
                };
                run(
                    &format!(r#"{cmd}; echo once >> "$ZIPCI_OUT/result""#),
                    &src,
                    &out,
                )?;
                assert_eq!(fs::read_to_string(out.join("result"))?, "once\n");
                assert!(!out.join(MANIFEST).exists());
            }
            Ok(())
        }

        #[test]
        fn failure_is_never_replayed_and_reserved_names_are_rejected() -> Result<()> {
            let (_dir, src, out) = fixture()?;
            assert!(run(r#"echo once >> "$ZIPCI_OUT/result"; exit 7"#, &src, &out).is_err());
            assert_eq!(fs::read_to_string(out.join("result"))?, "once\n");
            assert!(!out.join(MANIFEST).exists());
            assert!(
                run(
                    r#"touch "$ZIPCI_OUT/.zipci-reads-v1"; rm "$ZIPCI_OUT/.zipci-reads-v1""#,
                    &src,
                    &out
                )
                .is_err()
            );
            assert!(run(r#"echo '[]' > "$ZIPCI_OUT/.zipci-reads-v1""#, &src, &out).is_err());
            Ok(())
        }

        #[test]
        fn overflow_and_unrecognized_events_force_full_key() -> Result<()> {
            let (_dir, src, out) = fixture()?;
            for mask in [libc::IN_Q_OVERFLOW, libc::IN_IGNORED, libc::IN_OPEN] {
                let mut watch = Watch::install(&src, &out)?;
                let mut event = [0u8; 16];
                event[..4].copy_from_slice(&(-1i32).to_ne_bytes());
                event[4..8].copy_from_slice(&mask.to_ne_bytes());
                watch.events(&event)?;
                assert!(watch.trace.incomplete);
                assert!(watch.events(&event[..15]).is_err());
            }
            Ok(())
        }
    }
}
