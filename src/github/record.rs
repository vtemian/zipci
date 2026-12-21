//! A trusted local poller owns the source, command and retry policy.
use super::{Config, HELP, Phase, Target, archive, lock, logs, retention};
use anyhow::{Context, Result, bail, ensure};
use std::{
    os::{
        fd::AsRawFd,
        unix::process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::Command,
};

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let (mut file, mut sha, mut recover) = (None, None, false);
    let mut command = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--config" if file.is_none() => file = Some(args.next().context(HELP)?),
            "--sha" if sha.is_none() => sha = Some(args.next().context(HELP)?),
            "--recover" if !recover => recover = true,
            "--" => {
                let mut cmd = Command::new(args.next().filter(|s| !s.is_empty()).context(HELP)?);
                cmd.args(args);
                command = Some(cmd);
                break;
            }
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            _ => bail!("{HELP}"),
        }
    }
    let work = match (recover, sha, command) {
        (true, None, None) => None,
        (false, Some(sha), Some(cmd)) => {
            ensure!(
                sha.len() == 40
                    && sha
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    && sha.bytes().any(|b| b != b'0'),
                "invalid commit"
            );
            Some((sha, cmd))
        }
        _ => bail!("{HELP}"),
    };
    let cfg = Config::load(Path::new(&file.context(HELP)?))?;
    ensure!(cfg.record_only, "record requires record_only=true");
    let owner = lock(&cfg.state.join("serve.lock"), true).context("recording already active")?;
    cfg.update(|q| {
        for r in &mut q.runs {
            if r.phase.active() {
                r.phase = Phase::Error;
            }
        }
        Ok(())
    })?;
    retention::tick(&cfg);
    let Some((sha, mut cmd)) = work else {
        return Ok(());
    };
    let id = cfg.update(|q| {
        let id = q.add(Target { sha, review: None }, None, None, None)?;
        let run = q.get(id)?;
        run.phase = Phase::Running;
        run.started = Some(archive::now()?);
        Ok(id)
    })?;
    eprintln!("ZipCI run #{id}");
    // If the recorder dies, a surviving foreground child must still exclude
    // recovery and other launchers. Leave the caller's poll lock intact too.
    let fd = owner.as_raw_fd();
    // SAFETY: owner stays alive through exec. fcntl is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let result = cfg.capture(id, cmd, |cmd| Ok(cmd.status()?));
    let phase = match &result {
        Ok(status) if status.success() => Phase::Success,
        Ok(_) => Phase::Failure,
        Err(err) => {
            let _ = logs::append(
                &cfg.state,
                id,
                "@runner",
                &format!("Recording error: {err}\n"),
            );
            Phase::Error
        }
    };
    cfg.update(|q| {
        q.get(id)?.phase = phase;
        Ok(())
    })?;
    retention::tick(&cfg);
    let status = result?;
    if !status.success() {
        std::process::exit(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
        );
    }
    Ok(())
}
