//! Sequential tasks in one trusted guest. Each gets the same file projection
//! as a standalone launch. The VM's services and absolute paths remain shared.
use crate::wire;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    env, fs,
    fs::File,
    io::{self, Read, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const MANIFEST: &str = ".zipci/batch.json";
const RUNNER: &str = ".zipci/batch-runner";
const MAX_MANIFEST: u64 = 8 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Member {
    pub command: String,
    pub omit: Vec<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Outcome {
    pub code: i32,
    pub elapsed_ms: u64,
    pub log: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings_us: Option<MemberTimings>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemberTimings {
    project: u64,
    command: u64,
    cleanup: u64,
}

struct Inputs {
    root: PathBuf,
    files: Vec<wire::Entry>,
}

impl Inputs {
    fn scan(root: &Path) -> Result<Self> {
        Ok(Self {
            root: root.into(),
            files: wire::scan(root)?,
        })
    }

    fn project(&self, dest: &Path, omit: &BTreeSet<&str>) -> Result<()> {
        fs::create_dir(dest)?;
        for entry in &self.files {
            if omit.contains(entry.path.as_str()) {
                continue;
            }
            let mut input = File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(self.root.join(&entry.path))?;
            let meta = input.metadata()?;
            ensure!(
                meta.is_file() && meta.nlink() == 1 && meta.len() == entry.size,
                "batch input changed"
            );
            wire::reader_to_file(&mut input, &dest.join(&entry.path), entry)?;
        }
        Ok(())
    }
}

fn members(deps: &Inputs, src: &Inputs) -> Result<Vec<Member>> {
    ensure!(
        deps.files
            .iter()
            .any(|e| e.path == MANIFEST && e.size <= MAX_MANIFEST),
        "missing or oversized batch manifest"
    );
    let mut bytes = vec![];
    File::open(deps.root.join(MANIFEST))?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST,
        "oversized batch manifest"
    );
    let jobs: Vec<Member> = serde_json::from_slice(&bytes)?;
    ensure!((2..=8).contains(&jobs.len()), "invalid batch size");
    // Reject malformed projections before executing even the first command.
    for job in &jobs {
        ensure!(
            (1..=86400).contains(&job.timeout_secs)
                && !job.command.is_empty()
                && job.command.len() < 128 * 1024
                && !job.command.contains('\0'),
            "invalid batch command or timeout"
        );
        let mut seen = BTreeSet::new();
        for path in &job.omit {
            ensure!(
                seen.insert(path) && src.files.binary_search_by(|e| e.path.cmp(path)).is_ok(),
                "invalid or repeated omitted path"
            );
        }
    }
    Ok(jobs)
}

// An observer or a test runner can create its own process group. Adopt any
// orphaned grandchildren in the dedicated helper so they cannot affect later
// tasks. Never turn the host scheduler or a parallel test harness into a reaper.
#[cfg(target_os = "linux")]
fn drain_descendants() -> Result<()> {
    let start = Instant::now();
    loop {
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "batch cleanup timed out"
        );
        // SAFETY: null discards status. Only children of this process are reaped.
        match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
            -1 => {
                let err = io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::ECHILD) => return Ok(()),
                    Some(libc::EINTR) => continue,
                    _ => return Err(err.into()),
                }
            }
            0 => {
                // No other thread waits here. A child remains ours, even if it
                // exits, until the next waitpid, preventing PID reuse.
                for part in fs::read_to_string("/proc/thread-self/children")?.split_whitespace() {
                    let pid: libc::pid_t = part.parse()?;
                    ensure!(pid > 1, "invalid descendant PID");
                    kill(pid)?;
                }
                thread::sleep(Duration::from_millis(5));
            }
            _ => (),
        }
    }
}

fn kill(pid: libc::pid_t) -> Result<()> {
    // SAFETY: the target is either our child's process group or an adopted child.
    if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(err.into());
        }
    }
    Ok(())
}

fn wait(child: &mut Child, timeout: Duration) -> Result<i32> {
    let start = Instant::now();
    let group = -(child.id() as libc::pid_t);
    loop {
        if let Some(status) = child.try_wait()? {
            kill(group)?;
            return Ok(status.code().unwrap_or(1));
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            kill(group)?;
            child.wait()?;
            return Ok(124);
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

fn execute(
    job: &Member,
    src: &Inputs,
    deps: &Inputs,
    destination: &Path,
    stream: Option<&File>,
    capture: bool,
    cleanup: fn() -> Result<()>,
) -> Result<Outcome> {
    let started = Instant::now();
    let workspace = tempfile::Builder::new().prefix("zipci-job-").tempdir_in(
        destination
            .parent()
            .context("missing batch output parent")?,
    )?;
    let home = workspace.path();
    let cwd = home.join("src");
    let local_deps = home.join("deps");
    let out = home.join("out");
    let tmp = home.join("tmp");
    src.project(&cwd, &job.omit.iter().map(String::as_str).collect())?;
    deps.project(&local_deps, &BTreeSet::from([MANIFEST, RUNNER]))?;
    fs::create_dir(&out)?;
    fs::create_dir(&tmp)?;
    let mut log = match stream {
        Some(file) => file.try_clone()?,
        None => tempfile::tempfile_in(destination)?,
    };
    let command = Instant::now();
    let mut child = Command::new("/bin/sh")
        .arg("-ec")
        .arg(&job.command)
        .current_dir(&cwd)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("HOME", home)
        .env("ZIPCI_DEPS", local_deps)
        .env("ZIPCI_OUT", &out)
        .env("TMPDIR", tmp)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .process_group(0)
        .spawn()?;
    let code = wait(&mut child, Duration::from_secs(job.timeout_secs))?;
    let finished = Instant::now();
    cleanup()?;
    if code == 0 {
        wire::scan(&out)?;
    }
    if code == 0 || (capture && wire::diagnostic_files(&out)) {
        fs::rename(&out, destination.join("outputs"))?;
    }
    let text = if stream.is_none() {
        use io::Seek;
        log.rewind()?;
        wire::read_log(log)?
    } else {
        // Release excess space now, even while the guest drains the prefix.
        let budget =
            crate::live::limit(env::var(crate::live::BATCH_EXTENDED).as_deref() == Ok("1"));
        if log.metadata()?.len() > budget {
            log.set_len(budget)?;
        }
        String::new()
    };
    // Only one private copy of the input union needs to fit alongside the
    // original. A failed cleanup must stop the batch before allocating more.
    workspace.close()?;
    let end = Instant::now();
    Ok(Outcome {
        timings_us: crate::benchmark::enabled().then(|| MemberTimings {
            project: (command - started).as_micros() as u64,
            command: (finished - command).as_micros() as u64,
            cleanup: (end - finished).as_micros() as u64,
        }),
        code,
        elapsed_ms: (end - started).as_millis() as u64,
        log: text,
    })
}

fn run(
    src: &Path,
    deps: &Path,
    out: &Path,
    log_dir: Option<&Path>,
    capture: bool,
    cleanup: fn() -> Result<()>,
) -> Result<()> {
    ensure!(
        out.symlink_metadata()?.is_dir() && fs::read_dir(out)?.next().is_none(),
        "expected empty batch output directory"
    );
    let sources = Inputs::scan(src)?;
    let dependencies = Inputs::scan(deps)?;
    let jobs = members(&dependencies, &sources)?;
    // Open every descriptor before any member runs, outside the projection
    // and output trees. Commands inherit only their own stdout and stderr.
    let mut logs = vec![];
    if let Some(dir) = log_dir {
        ensure!(
            dir.symlink_metadata()?.is_dir() && fs::read_dir(dir)?.count() == jobs.len(),
            "wrong batch log count"
        );
        for i in 0..jobs.len() {
            let file = File::options()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(dir.join(i.to_string()))?;
            let meta = file.metadata()?;
            ensure!(
                meta.is_file() && meta.nlink() == 1 && meta.len() == 0,
                "invalid batch log"
            );
            logs.push(file);
        }
    }
    let mut diagnostics = vec![];
    for (i, job) in jobs.iter().enumerate() {
        let destination = out.join(i.to_string());
        fs::create_dir(&destination)?;
        let result = execute(
            job,
            &sources,
            &dependencies,
            &destination,
            logs.get(i),
            capture,
            cleanup,
        )
        .with_context(|| format!("batch member {i}"))?;
        File::create_new(destination.join("result.json"))?
            .write_all(&serde_json::to_vec(&result)?)?;
        let files = destination.join("outputs");
        if capture && result.code != 0 && files.try_exists()? {
            diagnostics.push(files);
        }
    }
    // Preserve successful peers if adding diagnostic files would exceed
    // the shared transfer budget (including metadata and result files).
    if !diagnostics.is_empty() && !wire::diagnostic_files(out) {
        for files in diagnostics {
            fs::remove_dir_all(files)?;
        }
    }
    Ok(())
}

pub(crate) fn guest() -> Result<()> {
    let src = env::current_dir()?;
    let deps = PathBuf::from(env::var_os("ZIPCI_DEPS").context("ZIPCI_DEPS is unset")?);
    let out = PathBuf::from(env::var_os("ZIPCI_OUT").context("ZIPCI_OUT is unset")?);
    ensure!(
        deps.is_absolute() && out.is_absolute(),
        "expected absolute batch paths"
    );
    #[cfg(target_os = "linux")]
    let cleanup = {
        // SAFETY: only changes the dedicated batch helper, no pointers involved.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        drain_descendants
    };
    #[cfg(not(target_os = "linux"))]
    let cleanup = || Ok(());
    let logs = env::var_os(crate::live::BATCH_LOGS).map(PathBuf::from);
    let capture = logs.is_some() && env::var(crate::live::FAILED_OUTPUTS).as_deref() == Ok("1");
    run(&src, &deps, &out, logs.as_deref(), capture, cleanup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Fixture {
        _scratch: tempfile::TempDir,
        src: PathBuf,
        deps: PathBuf,
        out: PathBuf,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let scratch = tempfile::tempdir()?;
            let src = scratch.path().join("src");
            let deps = scratch.path().join("deps");
            let out = scratch.path().join("out");
            fs::create_dir_all(src.join("only"))?;
            fs::create_dir_all(deps.join(".zipci"))?;
            fs::create_dir(&out)?;
            fs::write(src.join("common"), "shared")?;
            fs::write(src.join("only/first"), "A")?;
            fs::write(src.join("second"), "B")?;
            fs::write(deps.join("input"), "original")?;
            fs::write(deps.join(RUNNER), "internal")?;
            let observer = deps.join(".zipci/observer");
            fs::write(&observer, "tool")?;
            fs::set_permissions(observer, fs::Permissions::from_mode(0o755))?;
            Ok(Self {
                _scratch: scratch,
                src,
                deps,
                out,
            })
        }

        fn run(&self, jobs: &[Member]) -> Result<()> {
            fs::write(self.deps.join(MANIFEST), serde_json::to_vec(jobs)?)?;
            run(&self.src, &self.deps, &self.out, None, false, || Ok(()))
        }

        fn outcome(&self, i: usize) -> Result<Outcome> {
            Ok(serde_json::from_slice(&fs::read(
                self.out.join(format!("{i}/result.json")),
            )?)?)
        }
    }

    fn task(command: &str, omit: &[&str]) -> Member {
        Member {
            command: command.to_owned(),
            omit: omit.iter().map(|p| p.to_string()).collect(),
            timeout_secs: 5,
        }
    }

    #[test]
    fn projections_and_writes_are_private() -> Result<()> {
        let f = Fixture::new()?;
        f.run(&[
            task(
                r#"test ! -e second
                   test ! -e "$ZIPCI_DEPS/.zipci/batch-runner"
                   test ! -e "$ZIPCI_DEPS/.zipci/batch.json"
                   test -x "$ZIPCI_DEPS/.zipci/observer"
                   cat only/first > "$ZIPCI_OUT/value"
                   echo mutated > common
                   echo mutated > "$ZIPCI_DEPS/input"
                   touch "$HOME/extra" "$TMPDIR/extra"
                   echo first"#,
                &["second"],
            ),
            task(
                r#"test ! -d only
                   test ! -e "$HOME/extra"
                   test ! -e "$TMPDIR/extra"
                   test ! -e "$ZIPCI_OUT/value"
                   cat second common "$ZIPCI_DEPS/input" > "$ZIPCI_OUT/value"
                   echo second >&2"#,
                &["only/first"],
            ),
        ])?;
        for (i, label, value) in [(0, "first", "A"), (1, "second", "Bsharedoriginal")] {
            let result = f.outcome(i)?;
            assert_eq!(result.code, 0, "{}", result.log);
            assert_eq!(result.log.trim(), label);
            assert_eq!(
                fs::read_to_string(f.out.join(format!("{i}/outputs/value")))?,
                value
            );
        }
        assert_eq!(wire::scan(&f.out)?.len(), 4);
        Ok(())
    }

    #[test]
    fn failed_or_expired_members_keep_only_their_own_log() -> Result<()> {
        let f = Fixture::new()?;
        f.run(&[
            task(r#"touch "$ZIPCI_OUT/partial"; echo failed; exit 7"#, &[]),
            Member {
                timeout_secs: 1,
                ..task("echo slow; sleep 20", &[])
            },
            task("echo next", &[]),
        ])?;
        for (i, code, label) in [(0, 7, "failed"), (1, 124, "slow"), (2, 0, "next")] {
            let result = f.outcome(i)?;
            assert_eq!(result.code, code);
            assert_eq!(result.log.trim(), label);
        }
        assert!(!f.out.join("0/outputs").exists());
        assert!(!f.out.join("1/outputs").exists());
        Ok(())
    }

    #[test]
    fn verify_all_log_handles_before_running_any_member() -> Result<()> {
        let f = Fixture::new()?;
        let logs = tempfile::tempdir()?;
        let run_live = || run(&f.src, &f.deps, &f.out, Some(logs.path()), false, || Ok(()));
        let jobs = [
            task("head -c 300000 /dev/zero", &[]),
            task("printf error >&2; exit 7", &[]),
        ];
        fs::write(f.deps.join(MANIFEST), serde_json::to_vec(&jobs)?)?;
        let first = logs.path().join("0");
        let second = logs.path().join("1");
        File::create_new(&first)?;
        assert!(run_live().is_err());
        symlink(&first, &second)?;
        assert!(run_live().is_err());
        assert_eq!(fs::read_dir(&f.out)?.count(), 0);
        fs::remove_file(&second)?;
        File::create_new(&second)?;
        run_live()?;
        assert_eq!(first.metadata()?.len(), wire::LOG_LIMIT);
        assert_eq!(fs::read(second)?, b"error");
        assert_eq!(f.outcome(1)?.code, 7);
        assert!(f.outcome(0)?.log.is_empty() && f.outcome(1)?.log.is_empty());
        Ok(())
    }

    #[test]
    fn failed_member_diagnostics_are_optional_and_unsafe_files_do_not_break_peers() -> Result<()> {
        for capture in [false, true] {
            let f = Fixture::new()?;
            let logs = tempfile::tempdir()?;
            let jobs = [
                task(r#"printf good > "$ZIPCI_OUT/success""#, &[]),
                task(r#"printf bad > "$ZIPCI_OUT/report"; exit 7"#, &[]),
                task(r#"ln -s / "$ZIPCI_OUT/link"; exit 8"#, &[]),
            ];
            for i in 0..jobs.len() {
                File::create_new(logs.path().join(i.to_string()))?;
            }
            fs::write(f.deps.join(MANIFEST), serde_json::to_vec(&jobs)?)?;
            run(&f.src, &f.deps, &f.out, Some(logs.path()), capture, || {
                Ok(())
            })?;
            assert_eq!(fs::read(f.out.join("0/outputs/success"))?, b"good");
            assert_eq!(f.outcome(1)?.code, 7);
            assert_eq!(f.out.join("1/outputs/report").exists(), capture);
            assert_eq!(f.outcome(2)?.code, 8);
            assert!(!f.out.join("2/outputs").exists());
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_batches_before_any_command() -> Result<()> {
        let f = Fixture::new()?;
        for bad in [vec!["missing"], vec!["../common"], vec!["common", "common"]] {
            assert!(f.run(&[task("true", &[]), task("true", &bad)]).is_err());
            assert!(fs::read_dir(&f.out)?.next().is_none());
        }
        assert!(f.run(&[task("true", &[])]).is_err());
        assert!(f.run(&[task("true", &[]), task("", &[])]).is_err());
        fs::hard_link(f.src.join("common"), f.src.join("alias"))?;
        let jobs = [task("true", &[]), task("true", &[])];
        assert!(f.run(&jobs).is_err());
        fs::remove_file(f.src.join("alias"))?;
        symlink("common", f.src.join("alias"))?;
        assert!(f.run(&jobs).is_err());
        assert!(fs::read_dir(&f.out)?.next().is_none());
        Ok(())
    }

    #[test]
    fn refuses_unsafe_outputs_and_bounds_each_log() -> Result<()> {
        let f = Fixture::new()?;
        assert!(
            f.run(&[
                task("head -c 300000 /dev/zero", &[]),
                task(r#"ln -s / "$ZIPCI_OUT/link""#, &[]),
            ])
            .is_err()
        );
        assert_eq!(f.outcome(0)?.log.len() as u64, wire::LOG_LIMIT);
        assert!(!f.out.join("1/result.json").exists());
        Ok(())
    }
}
