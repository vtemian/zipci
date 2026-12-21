//! Optional log frames precede the usual JSON reply. Its length is at most
//! 8 MiB, so the high bit unambiguously distinguishes a binary log frame.
use crate::{
    secrets::{Redactor, Values},
    wire,
};
use anyhow::{Result, ensure};
use serde::de::DeserializeOwned;
use std::{
    io::{self, IsTerminal, Read, Write},
    str,
};

const LOG: u32 = 1 << 31;
const CHUNK: usize = 8192;
// A reserved frame outside every valid member/length combination. Require
// the guest to acknowledge the larger budget before accepting more bytes.
const EXTENDED: u32 = u32::MAX;
const LEGACY_NOTICE: &str = "\n[Legacy log reached 256 KiB and may be truncated]\n";
pub const BATCH_EXTENDED: &str = "ZIPCI_BATCH_EXTENDED_LOGS";

pub fn limit(extended: bool) -> u64 {
    if extended {
        16 * 1024 * 1024
    } else {
        wire::LOG_LIMIT
    }
}

pub fn announce(output: &mut impl Write) -> Result<()> {
    output.write_all(&EXTENDED.to_be_bytes())?;
    output.flush()?;
    Ok(())
}

fn enabled() -> bool {
    std::env::var_os("ZIPCI_LIVE").map_or_else(|| io::stderr().is_terminal(), |s| s == "1")
}

pub const BATCH_LOGS: &str = "ZIPCI_BATCH_LOGS";
pub const FAILED_OUTPUTS: &str = "ZIPCI_FAILED_OUTPUTS";

pub(crate) fn emit(job: &str, chunk: &[u8]) -> Result<()> {
    let text = String::from_utf8_lossy(chunk);
    crate::github::logs::emit(job, &text)?;
    let _ = writeln!(
        io::stderr().lock(),
        "[{job}]\n{}",
        text.strip_suffix('\n').unwrap_or(&text)
    );
    Ok(())
}

// Commands can split a UTF-8 scalar anywhere, including at the size cap.
// Hold at most three incomplete bytes. Invalid sequences become U+FFFD.
fn clean(tail: &mut Vec<u8>, bytes: &[u8], end: bool) -> String {
    tail.extend_from_slice(bytes);
    let mut text = String::new();
    let mut rest = tail.as_slice();
    while let Err(e) = str::from_utf8(rest) {
        let (valid, invalid) = rest.split_at(e.valid_up_to());
        text.push_str(str::from_utf8(valid).unwrap());
        rest = invalid;
        let Some(n) = e.error_len() else { break };
        text.push('\u{fffd}');
        rest = &invalid[n..];
    }
    let keep = if end || str::from_utf8(rest).is_ok() {
        text.push_str(&String::from_utf8_lossy(rest));
        0
    } else {
        rest.len()
    };
    tail.drain(..tail.len() - keep);
    text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    text
}

pub fn fallback(job: &str, log: &str) -> Result<()> {
    let mut text = clean(&mut Vec::new(), log.as_bytes(), true);
    if enabled() && log.len() >= wire::LOG_LIMIT as usize {
        text.push_str(LEGACY_NOTICE);
    }
    if !text.is_empty() {
        emit(job, text.as_bytes())?;
    }
    Ok(())
}

pub enum Output<'a> {
    Off,
    Local(&'a [&'a str], Option<&'a Values>),
    Relay {
        members: usize,
        failed_outputs: bool,
        output: &'a mut dyn Write,
        keys: Option<&'a Values>,
        extended: bool,
    },
}

impl<'a> Output<'a> {
    pub fn local(jobs: &'a [&'a str]) -> Self {
        if enabled() {
            Self::Local(jobs, None)
        } else {
            Self::Off
        }
    }

    pub fn relay(
        members: usize,
        failed_outputs: bool,
        output: &'a mut dyn Write,
        keys: Option<&'a Values>,
        extended: bool,
    ) -> Self {
        Self::Relay {
            members,
            failed_outputs,
            output,
            keys,
            extended,
        }
    }

    pub fn extended(&self) -> bool {
        match self {
            Self::Off => false,
            Self::Local(..) => true,
            Self::Relay { extended, .. } => *extended,
        }
    }

    pub fn keys(&self) -> Option<&'a Values> {
        match self {
            Self::Local(_, keys) | Self::Relay { keys, .. } => *keys,
            Self::Off => None,
        }
    }

    pub fn mask_reply(&self, reply: &mut wire::Reply) {
        if let Some(keys) = self.keys() {
            let text = clean(&mut Vec::new(), reply.log.as_bytes(), true);
            let safe = Redactor::new(keys).push(text.as_bytes(), true);
            reply.log = String::from_utf8_lossy(&safe).into_owned();
        }
    }

    pub fn failed_outputs(&self) -> bool {
        match self {
            Self::Off => false,
            Self::Local(..) => {
                std::env::var("ZIPCI_LIVE").as_deref() == Ok("1")
                    && std::env::var(FAILED_OUTPUTS).as_deref() == Ok("1")
            }
            Self::Relay { failed_outputs, .. } => *failed_outputs,
        }
    }

    pub fn count(&self) -> usize {
        match self {
            Self::Off => 0,
            Self::Local(jobs, _) => jobs.len(),
            Self::Relay { members, .. } => *members,
        }
    }

    pub fn receive<T: DeserializeOwned>(&mut self, input: &mut impl Read) -> Result<T> {
        // Filter after UTF-8/control cleanup as well. Removing a control
        // character can join two printable fragments into a sensitive value.
        let mut mask = self.keys().map(Redactor::new);
        ensure!(
            mask.is_none() || self.count() == 1,
            "protected jobs cannot share a guest"
        );
        let mut extended = false;
        let mut safe_tail = vec![];
        let mut used = vec![0; self.count()];
        let mut tails = vec![Vec::new(); self.count()];
        let mut buf = [0; CHUNK];
        loop {
            let mut prefix = [0; 4];
            input.read_exact(&mut prefix)?;
            let header = u32::from_be_bytes(prefix);
            if header == EXTENDED {
                ensure!(
                    self.extended()
                        && !extended
                        && !used.is_empty()
                        && used.iter().all(|n| *n == 0),
                    "unexpected log capability"
                );
                extended = true;
                if let Self::Relay { output, .. } = self {
                    announce(output)?;
                }
                continue;
            }
            if header & LOG == 0 {
                if let Self::Local(jobs, _) = self {
                    for ((job, mut tail), bytes) in jobs.iter().zip(tails).zip(used) {
                        let mut text = clean(&mut tail, &[], true);
                        if let Some(filter) = &mut mask {
                            text = clean(&mut safe_tail, &filter.push(text.as_bytes(), true), true);
                        }
                        if !extended && bytes == wire::LOG_LIMIT as usize {
                            text.push_str(LEGACY_NOTICE);
                        }
                        if !text.is_empty() {
                            emit(job, text.as_bytes())?;
                        }
                    }
                }
                return wire::recv(&mut prefix.as_slice().chain(input));
            }
            let member = ((header & !LOG) >> 24) as usize;
            let len = (header & 0x00ff_ffff) as usize;
            ensure!(
                member < self.count() && (1..=CHUNK).contains(&len),
                "invalid log frame"
            );
            used[member] += len;
            ensure!(
                used[member] <= limit(extended) as usize,
                "log exceeds limit"
            );
            let chunk = &mut buf[..len];
            input.read_exact(chunk)?;
            match self {
                Self::Relay { output, .. } => send(output, member, chunk)?,
                Self::Local(jobs, _) => {
                    let mut text = clean(&mut tails[member], chunk, false);
                    if let Some(filter) = &mut mask {
                        text = clean(&mut safe_tail, &filter.push(text.as_bytes(), false), false);
                    }
                    if !text.is_empty() {
                        emit(jobs[member], text.as_bytes())?;
                    }
                }
                Self::Off => unreachable!("member check excludes disabled logs"),
            }
        }
    }
}

fn send(out: &mut impl Write, member: usize, chunk: &[u8]) -> Result<()> {
    out.write_all(&(LOG | (member as u32) << 24 | chunk.len() as u32).to_be_bytes())?;
    out.write_all(chunk)?;
    out.flush()?;
    Ok(())
}

// Reserve part of the live budget for the last lines. Once the job exits
// we can distinguish an exact fit from an overflow without dropping data.
const TAIL: usize = 64 * 1024;
const NOTICE: &[u8] = b"\n[ZipCI truncated this job log. The final output follows.]\n";

fn reserve(budget: u64) -> usize {
    if budget > wire::LOG_LIMIT { TAIL } else { 0 }
}

// Only the unstreamed suffix is rewritten. Batch helpers can consequently
// release excess space between members without racing the guest reader.
pub fn compact(file: &std::fs::File, budget: u64) -> Result<()> {
    use std::os::unix::fs::FileExt;
    let size = file.metadata()?.len();
    if size > budget {
        let n = reserve(budget);
        if n > 0 {
            let mut end = vec![0; n];
            end[..NOTICE.len()].copy_from_slice(NOTICE);
            let tail = &mut end[NOTICE.len()..];
            file.read_exact_at(tail, size - tail.len() as u64)?;
            file.write_all_at(&end, budget - n as u64)?;
        }
        file.set_len(budget)?;
    }
    Ok(())
}

// Secret jobs never write command output to a guest log file. Continue
// draining after the cap so a noisy child cannot deadlock on a full pipe.
#[cfg(any(target_os = "linux", test))]
pub fn protected(
    mut command: std::process::Command,
    keys: &crate::secrets::Values,
    stream: &mut impl Write,
    budget_bytes: u64,
) -> Result<std::process::ExitStatus> {
    use std::{
        os::{fd::OwnedFd, unix::net::UnixStream},
        process::Stdio,
    };
    let (mut input, output) = UnixStream::pair()?;
    input.set_read_timeout(Some(std::time::Duration::from_millis(20)))?;
    let fd = OwnedFd::from(output);
    keys.inject(&mut command);
    let mut child = command
        .stdout(Stdio::from(fd.try_clone()?))
        .stderr(Stdio::from(fd))
        .spawn()?;
    drop(command);
    let mut filter = crate::secrets::Redactor::new(keys);
    let reserved = reserve(budget_bytes);
    let mut head = budget_bytes as usize - reserved;
    let mut tail = std::collections::VecDeque::new();
    let mut truncated = false;
    let mut emit = |bytes: Vec<u8>| -> Result<()> {
        let n = head.min(bytes.len());
        for chunk in bytes[..n].chunks(CHUNK) {
            send(stream, 0, chunk)?;
        }
        head -= n;
        tail.extend(&bytes[n..]);
        if tail.len() > reserved {
            truncated = true;
            tail.drain(..tail.len() - reserved);
        }
        Ok(())
    };
    let mut after_exit = 0;
    let mut buf = [0; CHUNK];
    loop {
        let exited = child.try_wait()?.is_some();
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if exited {
                    break;
                }
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        emit(filter.push(&buf[..n], false))?;
        if exited {
            // A detached descendant may keep writing after the shell dies.
            after_exit += n;
            if after_exit > 1024 * 1024 {
                break;
            }
        }
    }
    emit(filter.push(&[], true))?;
    if truncated && reserved > 0 {
        tail.drain(..NOTICE.len());
        send(stream, 0, NOTICE)?;
    }
    for chunk in tail.make_contiguous().chunks(CHUNK) {
        send(stream, 0, chunk)?;
    }
    Ok(child.wait()?)
}

// Keep the command's ordinary file descriptors and read at independent
// offsets. A detached descendant holding stdout cannot keep the job open.
#[cfg(any(target_os = "linux", test))]
pub fn follow(
    child: &mut std::process::Child,
    files: &[std::fs::File],
    stream: &mut impl Write,
    budget_bytes: u64,
) -> Result<std::process::ExitStatus> {
    use std::os::unix::fs::FileExt;
    let mut buf = [0; CHUNK];
    let mut offsets = vec![0; files.len()];
    let head = budget_bytes - reserve(budget_bytes) as u64;
    loop {
        let status = if offsets.iter().all(|n| *n == head) {
            Some(child.wait()?)
        } else {
            child.try_wait()?
        };
        let end = if status.is_some() { budget_bytes } else { head };
        for (i, (file, offset)) in files.iter().zip(&mut offsets).enumerate() {
            if status.is_some() && end > head {
                compact(file, budget_bytes)?;
            }
            while *offset < end {
                let len = CHUNK.min((end - *offset) as usize);
                let n = file.read_at(&mut buf[..len], *offset)?;
                if n == 0 {
                    break;
                }
                send(stream, i, &buf[..n])?;
                *offset += n as u64;
            }
        }
        if let Some(status) = status {
            return Ok(status);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundaries_and_invalid_input() {
        let mut tail = vec![];
        assert_eq!(clean(&mut tail, b"\x1bX\x00\xe2", false), "X");
        assert_eq!(clean(&mut tail, b"\x82", false), "");
        assert_eq!(clean(&mut tail, b"\xac\xffok\r\n\xe2", false), "€�ok\n");
        assert_eq!(clean(&mut tail, b"", true), "�");
        assert!(tail.is_empty());
    }

    #[test]
    fn relay_preserves_raw_chunks_and_stops_before_output_files() -> Result<()> {
        let mut frames = vec![];
        send(&mut frames, 0, b"\xe2")?;
        send(&mut frames, 1, b"hello")?;
        send(&mut frames, 0, b"\x82\xac")?;
        let mut bytes = frames.clone();
        wire::send(&mut bytes, &42)?;
        bytes.extend_from_slice(b"files");
        let mut reader = &bytes[..];
        let mut forwarded = vec![];
        let result: i32 =
            Output::relay(2, false, &mut forwarded, None, false).receive(&mut reader)?;
        assert_eq!(result, 42);
        assert_eq!(forwarded, frames);
        assert_eq!(reader, b"files");
        Ok(())
    }

    #[test]
    fn mask_before_transmission_and_drain_beyond_limit() -> Result<()> {
        let values = crate::secrets::Values::new(vec![("TOKEN".into(), "fixture".into())])?;
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg("-ec")
            .arg(r#"printf start; printf %s "$TOKEN" >&2; head -c 500000 /dev/zero"#);
        let mut raw = vec![];
        assert!(protected(command, &values, &mut raw, wire::LOG_LIMIT)?.success());
        let text = unframe(&raw)?;
        assert!(!text.windows(7).any(|s| s == b"fixture"));
        assert!(text.starts_with(b"start***"));
        assert_eq!(text.len(), wire::LOG_LIMIT as usize);
        Ok(())
    }

    fn unframe(raw: &[u8]) -> Result<Vec<u8>> {
        let mut reader = raw;
        let mut text = vec![];
        while !reader.is_empty() {
            let mut prefix = [0; 4];
            reader.read_exact(&mut prefix)?;
            let n = (u32::from_be_bytes(prefix) ^ LOG) as usize;
            assert!((1..=CHUNK).contains(&n));
            text.extend_from_slice(&reader[..n]);
            reader = &reader[n..];
        }
        Ok(text)
    }

    #[test]
    fn protected_and_ordinary_failures_keep_a_bounded_tail() -> Result<()> {
        use std::process::Command;
        let values = Values::new(vec![("TOKEN".into(), "fixture".into())])?;
        let budget = wire::LOG_LIMIT + TAIL as u64;
        for secret in [true, false] {
            let mut command = Command::new("/bin/sh");
            command.arg("-ec").arg(
                r#"printf start; head -c 500000 /dev/zero; printf 'failed %s' "$TOKEN" >&2; exit 9"#,
            );
            let mut raw = vec![];
            let status = if secret {
                protected(command, &values, &mut raw, budget)?
            } else {
                let file = tempfile::tempfile()?;
                let mut child = command
                    .env_remove("TOKEN")
                    .stdout(file.try_clone()?)
                    .stderr(file.try_clone()?)
                    .spawn()?;
                follow(&mut child, &[file], &mut raw, budget)?
            };
            assert_eq!(status.code(), Some(9));
            let text = unframe(&raw)?;
            assert_eq!(text.len(), budget as usize);
            assert!(text.starts_with(b"start"));
            assert!(text[text.len() - TAIL..].starts_with(NOTICE));
            assert!(text.ends_with(if secret { b"failed ***" } else { b"failed " }));
        }
        Ok(())
    }

    #[test]
    fn keep_exactly_sized_logs_and_use_the_tail_when_one_byte_over() -> Result<()> {
        use std::os::unix::fs::FileExt;
        let budget = limit(true);
        assert_eq!(budget, 16 * 1024 * 1024);
        let file = tempfile::tempfile()?;
        file.write_all_at(b"last", budget - 4)?;
        compact(&file, budget)?;
        let mut byte = [0];
        file.read_exact_at(&mut byte, budget - TAIL as u64)?;
        assert_eq!(byte, [0]);
        file.write_all_at(b"!", budget)?;
        compact(&file, budget)?;
        let mut end = vec![0; TAIL];
        file.read_exact_at(&mut end, budget - TAIL as u64)?;
        assert!(end.starts_with(NOTICE));
        assert!(end.ends_with(b"last!"));
        assert_eq!(file.metadata()?.len(), budget);
        Ok(())
    }

    #[test]
    fn fallback_mask_runs_after_terminal_sanitization() -> Result<()> {
        let keys = Values::new(vec![("TOKEN".into(), "fixture".into())])?;
        let out = Output::Local(&["one"], Some(&keys));
        let mut reply = wire::Reply {
            code: 1,
            log: "failed fix\u{1b}ture".into(),
            failed_outputs: false,
        };
        out.mask_reply(&mut reply);
        assert_eq!(reply.log, "failed ***");
        Ok(())
    }

    #[test]
    fn extended_budget_requires_both_peers_and_exactly_one_initial_marker() -> Result<()> {
        let mut raw = vec![];
        announce(&mut raw)?;
        for _ in 0..=wire::LOG_LIMIT as usize / CHUNK {
            send(&mut raw, 0, &[b'x'; CHUNK])?;
        }
        let mut forwarded = vec![];
        let mut old = Output::relay(1, false, &mut forwarded, None, false);
        assert!(old.receive::<u32>(&mut &raw[..]).is_err());
        assert!(forwarded.is_empty());
        let mut bytes = raw.clone();
        wire::send(&mut bytes, &17u32)?;
        let mut peer = Output::relay(1, false, &mut forwarded, None, true);
        assert_eq!(peer.receive::<u32>(&mut &bytes[..])?, 17);
        assert_eq!(forwarded, raw);
        let mut invalid = vec![];
        announce(&mut invalid)?;
        announce(&mut invalid)?;
        let mut peer = Output::relay(1, false, &mut forwarded, None, true);
        assert!(peer.receive::<u32>(&mut &invalid[..]).is_err());
        Ok(())
    }

    #[test]
    fn reject_unsolicited_oversized_and_truncated_frames() -> Result<()> {
        let mut bytes = vec![];
        send(&mut bytes, 0, b"foo")?;
        assert!(Output::Off.receive::<wire::Reply>(&mut &bytes[..]).is_err());
        let mut out = Output::Local(&["one"], None);
        for header in [LOG, LOG | 1 << 24 | 1, LOG | (CHUNK as u32 + 1)] {
            let error = out
                .receive::<wire::Reply>(&mut &header.to_be_bytes()[..])
                .unwrap_err();
            assert!(error.to_string().contains("invalid log frame"));
        }
        assert!(out.receive::<wire::Reply>(&mut &bytes[..5]).is_err());
        let mut bytes = vec![];
        for _ in 0..=wire::LOG_LIMIT as usize / CHUNK {
            send(&mut bytes, 0, &[0; CHUNK])?;
        }
        assert!(
            out.receive::<wire::Reply>(&mut &bytes[..])
                .unwrap_err()
                .to_string()
                .contains("exceeds limit")
        );
        Ok(())
    }
}
