//! One job per trusted worker process. The operator supplies the executable
//! and profile paths. Only a profile name crosses the wire before verification.
use crate::{
    live, name_ok,
    vm::{Executor, Profile},
    wire::{self, Entry, Reply},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, BufWriter, Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const PROTOCOL: u32 = 1;
const CACHED_PROTOCOL: u32 = 2;
const LIVE: u32 = 4;
const FAILED_OUTPUTS: u32 = 8;
const PROTECTED: u32 = 16;
const EXTENDED: u32 = 32;
const MISMATCH: &str = "worker protocol mismatch";

fn protocol(cache: Option<&str>) -> u32 {
    if cache.is_some() {
        CACHED_PROTOCOL
    } else {
        PROTOCOL
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    version: u32,
    named: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Response {
    Ready { version: u32, identity: String },
    Reply(Reply),
    Error(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    command: String,
    timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live: Option<usize>,
}

pub(crate) fn path_ok(s: &str) -> bool {
    s.starts_with('/')
        && s.len() <= 4096
        && s[1..].split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        })
}

// OpenSSH joins command arguments for the remote shell. Restrict its entire
// command line to fixed flags and simple absolute paths, including in tests.
pub fn validate(host: &str, program: &str, profile: &str, profiles: Option<&str>) -> Result<()> {
    ensure!(
        host.len() <= 253
            && host
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
        "invalid worker host alias"
    );
    ensure!(
        path_ok(program) && path_ok(profile) && profiles.is_none_or(path_ok),
        "worker paths must be simple absolute paths"
    );
    Ok(())
}

fn select(profile: &str, profiles: Option<&str>, named: Option<&str>) -> Result<Profile> {
    let Some(name) = named else {
        return Profile::load(Path::new(profile));
    };
    ensure!(name_ok(name), "invalid worker profile name");
    let root =
        Path::new(profiles.context("named worker profile requires --profiles")?).canonicalize()?;
    let path = root.join(name).join("profile.toml").canonicalize()?;
    ensure!(path.starts_with(&root), "worker profile outside --profiles");
    Profile::load(&path)
}

// Validate the frame before forwarding it. No worker-side source checkout or
// input staging is needed. The guest still validates its own input stream.
fn relay(input: &mut impl Read, guest: &mut impl Write) -> Result<()> {
    let entries: Vec<Entry> = wire::recv(input)?;
    wire::validate_entries(&entries)?;
    let len = entries.iter().map(|e| e.size).sum();
    wire::send(guest, &entries)?;
    ensure!(
        io::copy(&mut input.take(len), guest)? == len,
        "truncated worker input"
    );
    Ok(())
}

fn serve(
    profile: &str,
    profiles: Option<&str>,
    cache: Option<&str>,
    input: &mut impl Read,
    output: &mut impl Write,
) -> Result<()> {
    let hello: Hello = wire::recv(input)?;
    let version = hello.version;
    let failed_outputs = version & FAILED_OUTPUTS != 0;
    let protected = version & PROTECTED != 0;
    let extended = version & EXTENDED != 0;
    ensure!(
        version & !(LIVE | FAILED_OUTPUTS | PROTECTED | EXTENDED) == protocol(cache)
            && (!(failed_outputs || protected || extended) || version & LIVE != 0),
        MISMATCH
    );
    let vm = select(profile, profiles, hello.named.as_deref())?;
    wire::send(
        output,
        &Response::Ready {
            version,
            identity: vm.identity().to_owned(),
        },
    )?;
    output.flush()?;

    let job: Job = wire::recv(input)?;
    ensure!(
        (1..=128 * 1024).contains(&job.command.len()),
        "invalid worker command"
    );
    ensure!(
        (1..=86_400_000).contains(&job.timeout_ms),
        "invalid worker timeout"
    );
    let members = match (version & LIVE != 0, job.live) {
        (false, None) => 0,
        (true, Some(n @ 1..=8)) => n,
        _ => bail!("invalid worker log negotiation"),
    };
    let deadline = Instant::now() + Duration::from_millis(job.timeout_ms);
    let keys = if protected {
        ensure!(members == 1, "protected jobs cannot share a guest");
        Some(crate::secrets::Values::receive(input)?)
    } else {
        None
    };
    let batch = cache
        .map(|root| crate::input_cache::receive(Path::new(root), input, output))
        .transpose()?;
    let stage = tempfile::Builder::new().prefix("zipci-worker-").tempdir()?;
    let out = stage.path().join("outputs");
    fs::create_dir(&out)?;
    let reply = vm.execute(
        &job.command,
        deadline.saturating_duration_since(Instant::now()),
        &out,
        &mut |guest| match &batch {
            Some(batch) => batch.relay(guest),
            None => relay(input, guest),
        },
        &mut live::Output::relay(members, failed_outputs, output, keys.as_ref(), extended),
    )?;
    let has_files = reply.code == 0 || reply.failed_outputs;
    wire::send(output, &Response::Reply(reply))?;
    if has_files {
        wire::send_files(output, &out)?;
    }
    output.flush()?;
    Ok(())
}

pub fn worker(mut args: impl Iterator<Item = String>) -> Result<()> {
    let (mut profile, mut profiles, mut cache) = (None, None, None);
    while let Some(flag) = args.next() {
        let slot = match flag.as_str() {
            "--profile" => &mut profile,
            "--profiles" => &mut profiles,
            "--input-cache" => &mut cache,
            _ => bail!("unknown worker option {flag}"),
        };
        let value = args.next().context("missing worker path")?;
        ensure!(
            path_ok(&value),
            "worker paths must be simple absolute paths"
        );
        ensure!(
            slot.replace(value).is_none(),
            "duplicate worker option {flag}"
        );
    }
    let profile = profile.context("worker requires --profile FILE")?;
    let mut output = BufWriter::new(io::stdout().lock());
    let result = serve(
        &profile,
        profiles.as_deref(),
        cache.as_deref(),
        &mut io::stdin().lock(),
        &mut output,
    );
    if let Err(e) = &result {
        let _ = wire::send(
            &mut output,
            &Response::Error(e.to_string().chars().take(1024).collect()),
        );
        let _ = output.flush();
    }
    result
}

pub struct Remote<'a> {
    pub host: &'a str,
    pub program: &'a str,
    pub profile: &'a str,
    pub profiles: Option<&'a str>,
    pub input_cache: Option<&'a str>,
    pub named: Option<&'a str>,
    pub identity: &'a str,
}

// Call only after validating the SSH alias and program path with validate().
pub(crate) fn ssh_command(host: &str, program: &str) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.args([
        "-T",
        "-a",
        "-x",
        "-e",
        "none",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oUpdateHostKeys=no",
        "-oClearAllForwardings=yes",
        "-oTunnel=no",
        "-oControlMaster=no",
        "-oControlPath=none",
        "-oPermitLocalCommand=no",
        "-oConnectionAttempts=1",
        "-oConnectTimeout=10",
        "--",
        host,
        program,
    ]);
    ssh
}

impl Remote<'_> {
    fn process(&self) -> Result<Command> {
        validate(self.host, self.program, self.profile, self.profiles)?;
        if let Some(name) = self.named {
            ensure!(
                name_ok(name) && self.profiles.is_some(),
                "invalid or unavailable named worker profile"
            );
        }
        let mut cmd = if self.host == "local" {
            Command::new(self.program)
        } else {
            ssh_command(self.host, self.program)
        };
        cmd.args(["worker", "--profile", self.profile]);
        if let Some(root) = self.profiles {
            cmd.args(["--profiles", root]);
        }
        if let Some(path) = self.input_cache {
            ensure!(path_ok(path), "invalid worker input cache path");
            cmd.args(["--input-cache", path]);
        }
        cmd.env_remove("ZIPCI_SECRETS_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0);
        Ok(cmd)
    }

    fn exchange(
        &self,
        (input, mut output): (&mut impl Read, impl Write),
        command: &str,
        deadline: Instant,
        out: &Path,
        send_inputs: &mut dyn FnMut(&mut dyn Write) -> Result<()>,
        logs: &mut live::Output,
    ) -> Result<Option<Reply>> {
        let members = logs.count();
        let keys = logs.keys();
        ensure!(
            keys.is_none() || members == 1,
            "protected jobs cannot share a guest"
        );
        let requested = protocol(self.input_cache)
            | if members > 0 { LIVE } else { 0 }
            | if keys.is_some() { PROTECTED } else { 0 }
            | if logs.extended() { EXTENDED } else { 0 }
            | if logs.failed_outputs() {
                FAILED_OUTPUTS
            } else {
                0
            };
        wire::send(
            &mut output,
            &Hello {
                version: requested,
                named: self.named.map(str::to_owned),
            },
        )?;
        output.flush()?;
        match wire::recv(input).context("worker handshake failed")? {
            Response::Ready { version, identity } => {
                ensure!(version == requested, MISMATCH);
                ensure!(
                    identity == self.identity,
                    "worker profile identity mismatch"
                );
            }
            // Legacy workers reject the new hello before reading any job.
            // Only this explicit refusal permits a second connection.
            Response::Error(e) if members > 0 && keys.is_none() && e == MISMATCH => {
                return Ok(None);
            }
            Response::Error(e) => bail!("worker handshake: {e}"),
            _ => bail!("expected worker handshake"),
        }
        let timeout_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        ensure!(timeout_ms > 0, "worker handshake timed out");
        wire::send(
            &mut output,
            &Job {
                command: command.to_owned(),
                timeout_ms,
                live: (members > 0).then_some(members),
            },
        )?;
        // This frame never goes through the staged file manifest, input
        // cache, command line or the SSH process environment.
        if let Some(keys) = keys {
            keys.send(&mut output)?;
        }
        if self.input_cache.is_some() {
            crate::input_cache::send(input, &mut output, send_inputs)
                .context("negotiating worker input cache")?;
        } else {
            send_inputs(&mut output)?;
        }
        output.flush()?;
        drop(output);
        let mut reply = match logs.receive(input).context("missing worker reply")? {
            Response::Reply(reply) => reply,
            Response::Error(e) => bail!("worker execution failed: {e}"),
            _ => bail!("expected worker reply"),
        };
        logs.mask_reply(&mut reply);
        reply.receive_outputs(
            input,
            out,
            logs.failed_outputs() && members == 1,
            logs.keys(),
        )?;
        ensure!(
            input.read(&mut [0])? == 0,
            "unexpected trailing worker data"
        );
        Ok(Some(reply))
    }

    pub fn execute(
        &self,
        command: &str,
        timeout: Duration,
        out: &Path,
        send_inputs: &mut dyn FnMut(&mut dyn Write) -> Result<()>,
        logs: &mut live::Output,
    ) -> Result<Reply> {
        ensure!(
            (1..=86_400_000).contains(&timeout.as_millis()),
            "invalid worker timeout"
        );
        let deadline = Instant::now() + timeout;
        let mut connect = |logs: &mut live::Output| -> Result<Option<Reply>> {
            let mut transport = self.process()?;
            if logs.keys().is_some() {
                transport.stderr(Stdio::null());
            }
            let mut child = transport.spawn().context("start worker transport")?;
            let stdin = child.stdin.take().unwrap();
            let mut stdout = child.stdout.take().unwrap();
            thread::scope(|scope| {
                let (done, rx) = mpsc::channel();
                let guard = scope.spawn(move || supervise(child, deadline, rx));
                let result = self.exchange(
                    (&mut stdout, BufWriter::new(stdin)),
                    command,
                    deadline,
                    out,
                    send_inputs,
                    logs,
                );
                let _ = done.send(result.is_ok());
                let status = guard
                    .join()
                    .map_err(|_| anyhow::anyhow!("worker watchdog panicked"))??;
                let reply = result?;
                ensure!(
                    reply.is_none() || status.success(),
                    "worker transport exited with {status}"
                );
                Ok(reply)
            })
        };
        if logs.keys().is_some() {
            // SSH diagnostics and peer errors can contain arbitrary text.
            // Never replay or expose a peer-provided error for a protected job.
            return connect(logs).ok().flatten().context(
                "protected worker execution failed, check worker and guest support and artifact policy"
            );
        }
        if let Some(reply) = connect(logs)? {
            return Ok(reply);
        }
        eprintln!("Worker does not support live output. Using completion logs.");
        connect(&mut live::Output::Off)?.context(MISMATCH)
    }
}

// Own the child independently of blocking input or output. Never wait with
// a mutex held. Poll only after stdout has closed, in case the worker stalls
// between its final write and exit. On failure there is no automatic replay.
fn supervise(mut child: Child, deadline: Instant, rx: mpsc::Receiver<bool>) -> Result<ExitStatus> {
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let timeout = match rx.recv_timeout(remaining()) {
        Ok(true) => loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if remaining().is_zero() {
                break true;
            }
            thread::sleep(remaining().min(Duration::from_millis(1)));
        },
        Err(mpsc::RecvTimeoutError::Timeout) => true,
        Ok(false) | Err(mpsc::RecvTimeoutError::Disconnected) => false,
    };
    // SAFETY: this unreaped child leads a private process group created by
    // process_group(0). Also stop a local worker's VMM on cancellation.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let status = child.wait()?;
    ensure!(!timeout, "worker transport timed out");
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote() -> Remote<'static> {
        Remote {
            host: "builder-1",
            program: "/opt/zipci/bin/zipci",
            profile: "/images/default/profile.toml",
            profiles: Some("/images"),
            input_cache: None,
            named: Some("test"),
            identity: "expected",
        }
    }

    #[test]
    fn only_fixed_flags_and_operator_paths_reach_ssh() -> Result<()> {
        let config = remote();
        for host in ["", "-option", "name@host", "host/other", "host\n"] {
            assert!(validate(host, config.program, config.profile, None).is_err());
        }
        for path in [
            "zipci",
            "/bin/../zipci",
            "/bad path",
            "/a;cmd",
            "/$(cmd)",
            "/a'/b",
        ] {
            assert!(validate("local", path, config.profile, None).is_err());
            assert!(validate("worker", config.program, config.profile, Some(path)).is_err());
        }
        let cmd = config.process()?;
        assert_eq!(cmd.get_program(), "ssh");
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        for required in [
            "-T",
            "-a",
            "-x",
            "-oStrictHostKeyChecking=yes",
            "-oBatchMode=yes",
            "-oClearAllForwardings=yes",
        ] {
            assert!(args.contains(&required));
        }
        assert!(!args.contains(&"test"));
        let local = Remote {
            host: "local",
            ..config
        }
        .process()?;
        assert_eq!(local.get_program(), config.program);
        Ok(())
    }

    #[test]
    fn mismatched_profile_stops_before_command_or_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut reply = vec![];
        wire::send(
            &mut reply,
            &Response::Ready {
                version: PROTOCOL,
                identity: "wrong".into(),
            },
        )?;
        let mut sent = vec![];
        let error = remote()
            .exchange(
                (&mut &reply[..], &mut sent),
                "must stay local",
                Instant::now() + Duration::from_secs(5),
                dir.path(),
                &mut |_| panic!("sent inputs"),
                &mut live::Output::Off,
            )
            .unwrap_err();
        assert!(error.to_string().contains("profile identity mismatch"));
        let mut bytes = &sent[..];
        let hello: Hello = wire::recv(&mut bytes)?;
        assert_eq!(hello.named.as_deref(), Some("test"));
        assert!(bytes.is_empty());
        Ok(())
    }

    #[test]
    fn legacy_workers_retry_only_an_explicit_pre_submission_refusal() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("peer");
        fs::write(
            &path,
            r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
root = Path(__file__).parent
mode = (root / "mode").read_text()
reader, writer = sys.stdin.buffer, sys.stdout.buffer
def recv():
    return json.loads(reader.read(int.from_bytes(reader.read(4), "big")))
def send(obj):
    body = json.dumps(obj).encode()
    writer.write(len(body).to_bytes(4, "big") + body)
    writer.flush()

version = recv()["version"]
with (root / "versions").open("a") as calls:
    calls.write(str(version))
refuse = {"Error": "worker protocol mismatch"}
if mode == "legacy" and version == 5:
    send(refuse)
    assert not reader.read()
    sys.exit(1)
send({"Ready": {"version": version, "identity": "expected"}})
job = recv()
assert job.get("live") == (1 if version & 4 else None)
assert recv() == []
if mode == "late":
    send(refuse)
elif mode in ("diagnostics", "unsolicited"):
    send({"Reply": {"code": 7, "log": "", "failed_outputs": True}})
    send([{"path": "report", "size": 4, "executable": False}])
    writer.write(b"file")
else:
    if mode == "live":
        writer.write(b"\x80\x00\x00\x03now")
    send({"Reply": {"code": 7, "log": "later" if mode == "legacy" else ""}})
"#,
        )?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        let worker = Remote {
            host: "local",
            program: path.to_str().unwrap(),
            ..remote()
        };
        for (mode, versions) in [
            ("legacy", "51"),
            ("live", "5"),
            ("late", "5"),
            ("unsolicited", "5"),
            ("diagnostics", "13"),
        ] {
            fs::write(dir.path().join("mode"), mode)?;
            fs::write(dir.path().join("versions"), "")?;
            let mut chunks = vec![];
            let mut submissions = 0;
            let result = worker.execute(
                "true",
                Duration::from_secs(10),
                dir.path(),
                &mut |out| {
                    submissions += 1;
                    wire::send(out, &Vec::<Entry>::new())
                },
                &mut live::Output::relay(1, mode == "diagnostics", &mut chunks, None, false),
            );
            assert_eq!(submissions, 1);
            assert_eq!(fs::read_to_string(dir.path().join("versions"))?, versions);
            if mode == "unsolicited" {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("unexpected failed outputs")
                );
                assert!(!dir.path().join("report").exists());
            } else if mode == "diagnostics" {
                assert_eq!(result?.code, 7);
                assert_eq!(fs::read(dir.path().join("report"))?, b"file");
            } else if mode == "late" {
                assert!(result.unwrap_err().to_string().contains("execution failed"));
            } else {
                let reply = result?;
                assert_eq!(reply.code, 7);
                if mode == "live" {
                    assert!(reply.log.is_empty());
                    assert_eq!(chunks, b"\x80\0\0\x03now");
                } else {
                    assert_eq!(reply.log, "later");
                    assert!(chunks.is_empty());
                }
            }
        }
        Ok(())
    }

    #[test]
    fn protected_handshake_never_downgrades_or_discloses_before_identity() -> Result<()> {
        let keys = crate::secrets::Values::new(vec![("TOKEN".into(), "fixture".into())])?;
        let root = tempfile::tempdir()?;
        let version = PROTOCOL | LIVE | PROTECTED | EXTENDED;
        for response in [
            Response::Error(MISMATCH.into()),
            Response::Ready {
                version,
                identity: "other".into(),
            },
            Response::Ready {
                version: PROTOCOL | LIVE,
                identity: "expected".into(),
            },
        ] {
            let mut received = vec![];
            wire::send(&mut received, &response)?;
            let mut sent = vec![];
            assert!(
                remote()
                    .exchange(
                        (&mut &received[..], &mut sent),
                        "true",
                        Instant::now() + Duration::from_secs(5),
                        root.path(),
                        &mut |_| panic!("sent inputs"),
                        &mut live::Output::Local(&["one"], Some(&keys))
                    )
                    .is_err()
            );
            let mut bytes = &sent[..];
            let hello: Hello = wire::recv(&mut bytes)?;
            assert_eq!(hello.version, version);
            assert!(bytes.is_empty());
        }
        Ok(())
    }

    #[test]
    fn protected_job_uses_a_separate_frame_before_cached_inputs() -> Result<()> {
        let root = tempfile::tempdir()?;
        let keys = crate::secrets::Values::new(vec![("TOKEN".into(), "fixture".into())])?;
        let worker = Remote {
            input_cache: Some("/cache"),
            ..remote()
        };
        let mut received = vec![];
        wire::send(
            &mut received,
            &Response::Ready {
                version: CACHED_PROTOCOL | LIVE | PROTECTED | EXTENDED,
                identity: "expected".into(),
            },
        )?;
        wire::send(&mut received, &Vec::<usize>::new())?;
        wire::send(
            &mut received,
            &Response::Reply(Reply {
                code: 7,
                log: "failure: fixture".into(),
                failed_outputs: false,
            }),
        )?;
        let mut sent = vec![];
        let reply = worker
            .exchange(
                (&mut &received[..], &mut sent),
                "test -n \"$TOKEN\"",
                Instant::now() + Duration::from_secs(5),
                root.path(),
                &mut |out| wire::send(out, &Vec::<Entry>::new()),
                &mut live::Output::Local(&["one"], Some(&keys)),
            )?
            .unwrap();
        assert_eq!(reply.log, "failure: ***");
        let mut bytes = &sent[..];
        let _: Hello = wire::recv(&mut bytes)?;
        let job: Job = wire::recv(&mut bytes)?;
        assert_eq!(job.command, "test -n \"$TOKEN\"");
        let credentials = crate::secrets::Values::receive(&mut bytes)?;
        assert!(!credentials.allows("fixture"));
        assert!(wire::recv::<_, Vec<Entry>>(&mut bytes)?.is_empty());
        assert!(wire::recv::<_, Vec<String>>(&mut bytes)?.is_empty());
        assert!(bytes.is_empty());
        Ok(())
    }

    #[test]
    fn malformed_input_is_rejected_before_forwarding() -> Result<()> {
        for (path, size) in [("../escape", 1), ("src/a", wire::MAX_BYTES + 1)] {
            let mut input = vec![];
            wire::send(
                &mut input,
                &[Entry {
                    path: path.into(),
                    size,
                    executable: false,
                }],
            )?;
            let mut guest = vec![];
            assert!(relay(&mut &input[..], &mut guest).is_err());
            assert!(guest.is_empty());
        }
        Ok(())
    }

    #[test]
    fn worker_profile_name_cannot_escape_operator_directory() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("profiles");
        fs::create_dir_all(dir.join("valid"))?;
        let body = format!(
            "id='{}'\nfirecracker='fc'\nsnapshot='s'\nmemory='m'\nrootfs='r'",
            "b".repeat(64)
        );
        fs::write(dir.join("valid/profile.toml"), &body)?;
        fs::write(root.path().join("profile.toml"), body)?;
        std::os::unix::fs::symlink(root.path(), dir.join("escape"))?;
        let profiles = dir.to_str();
        assert!(select("unused", profiles, Some("valid")).is_ok());
        assert!(select("unused", profiles, Some("..")).is_err());
        assert!(select("unused", profiles, Some("escape")).is_err());
        assert!(select("unused", None, Some("valid")).is_err());
        Ok(())
    }

    #[test]
    fn deadline_cancels_stalled_process() -> Result<()> {
        let child = Command::new("sleep").arg("10").process_group(0).spawn()?;
        let (_tx, rx) = mpsc::channel();
        let error = supervise(child, Instant::now(), rx).unwrap_err();
        assert!(error.to_string().contains("timed out"));
        Ok(())
    }
}
