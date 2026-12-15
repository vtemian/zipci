use crate::wire::{self, Reply, Request};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: String,
    pub firecracker: PathBuf,
    pub snapshot: PathBuf,
    pub memory: PathBuf,
    pub rootfs: PathBuf,
    #[serde(default)]
    pub writable_root: bool,
}
impl Profile {
    pub fn load(path: &Path) -> Result<Self> {
        let path = path.canonicalize()?;
        let mut p: Self = toml::from_str(&fs::read_to_string(&path)?)?;
        ensure!(
            p.id.len() == 64 && p.id.bytes().all(|b| b.is_ascii_hexdigit()),
            "profile id must be a SHA-256 fingerprint"
        );
        let parent = path.parent().context("missing profile directory")?;
        for f in [
            &mut p.firecracker,
            &mut p.snapshot,
            &mut p.memory,
            &mut p.rootfs,
        ] {
            *f = parent.join(&*f);
        }
        Ok(p)
    }
}
pub trait Executor: Sync {
    fn identity(&self) -> &str;
    fn execute(
        &self,
        command: &str,
        timeout: Duration,
        out: &Path,
        send_inputs: &mut dyn FnMut(&mut UnixStream) -> Result<()>,
    ) -> Result<Reply>;
}

fn api(socket: &Path, path: &str, value: &Value, deadline: Instant) -> Result<()> {
    let mut s = connect(socket, deadline)?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    let body = serde_json::to_vec(value)?;
    write!(
        s,
        "PUT {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    s.write_all(&body)?;
    let mut r = BufReader::new(s);
    let status = read_line_bounded(&mut r, 4096)?;
    let ok = status
        .split_whitespace()
        .nth(1)
        .is_some_and(|c| c == "204" || c == "200");
    if !ok {
        let mut rest = String::new();
        let _ = r.take(8192).read_to_string(&mut rest);
        bail!("Firecracker {path}: {} {}", status.trim(), rest.trim());
    }
    Ok(())
}
fn read_line_bounded(r: &mut impl BufRead, limit: u64) -> Result<String> {
    let mut result = String::new();
    r.take(limit).read_line(&mut result)?;
    ensure!(result.ends_with('\n'), "truncated VM response");
    Ok(result)
}
fn connect(path: &Path, deadline: Instant) -> Result<UnixStream> {
    loop {
        match UnixStream::connect(path) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= deadline => {
                return Err(e).with_context(|| format!("connect {path:?}"));
            }
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

struct Vm {
    child: Arc<Mutex<Child>>,
    cancel: mpsc::Sender<()>,
    watchdog: Option<thread::JoinHandle<()>>,
}
impl Vm {
    fn launch(binary: &Path, socket: &Path, timeout: Duration, log: File) -> Result<Self> {
        let child = Command::new(binary)
            .arg("--api-sock")
            .arg(socket)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        let child = Arc::new(Mutex::new(child));
        let copy = Arc::clone(&child);
        let (cancel, rx) = mpsc::channel();
        let watchdog = thread::spawn(move || {
            if rx.recv_timeout(timeout).is_err() {
                if let Ok(mut child) = copy.lock() {
                    let _ = child.kill();
                }
            }
        });
        Ok(Self {
            child,
            cancel,
            watchdog: Some(watchdog),
        })
    }
}
impl Drop for Vm {
    fn drop(&mut self) {
        let _ = self.cancel.send(());
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(t) = self.watchdog.take() {
            let _ = t.join();
        }
    }
}

#[cfg(target_os = "linux")]
fn reflink(src: &Path, dst: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;
    let src = File::open(src)?;
    let dst = File::options().create_new(true).write(true).open(dst)?;
    // Linux FICLONE: a copy-on-write clone, never silently a full disk copy.
    let rc = unsafe { libc::ioctl(dst.as_raw_fd(), 0x4004_9409, src.as_raw_fd()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error())
            .context("rootfs reflink failed; use a read-only snapshot root or a CoW filesystem");
    }
    Ok(())
}
#[cfg(not(target_os = "linux"))]
fn reflink(_: &Path, _: &Path) -> Result<()> {
    bail!("reflinks for writable VM disks require Linux")
}

impl Executor for Profile {
    fn identity(&self) -> &str {
        &self.id
    }

    fn execute(
        &self,
        command: &str,
        timeout: Duration,
        out: &Path,
        send_inputs: &mut dyn FnMut(&mut UnixStream) -> Result<()>,
    ) -> Result<Reply> {
        let socket_dir = tempfile::Builder::new()
            .prefix("zipci-")
            .tempdir_in("/tmp")?;
        let api_sock = socket_dir.path().join("api");
        let vsock = socket_dir.path().join("vsock");
        let log_path = socket_dir.path().join("firecracker.log");
        let disk = if self.writable_root {
            // State/output dir must share a reflink-capable filesystem with the image.
            let dst = out
                .parent()
                .context("output has no parent")?
                .join("job-rootfs");
            reflink(&self.rootfs, &dst)?;
            dst
        } else {
            self.rootfs.clone()
        };
        let start = Instant::now();
        let vm = Vm::launch(
            &self.firecracker,
            &api_sock,
            timeout,
            File::create(&log_path)?,
        )?;
        let result = (|| {
            api(
                &api_sock,
                "/snapshot/load",
                &json!({
                    "snapshot_path": self.snapshot,
                    "mem_backend": {"backend_type":"File","backend_path": self.memory},
                    "resume_vm": true,
                    "vsock_override":{"uds_path":vsock},
                    "drive_overrides":[{"drive_id":"rootfs","path_on_host":disk}],
                }),
                start + timeout.min(Duration::from_secs(10)),
            )?;
            let mut s = connect(&vsock, start + timeout.min(Duration::from_secs(10)))?;
            s.set_read_timeout(Some(timeout))?;
            s.set_write_timeout(Some(timeout))?;
            writeln!(s, "CONNECT {}", wire::PORT)?;
            let ack = {
                // Don't read past the mux acknowledgement; the stream is then binary.
                let mut line = Vec::new();
                for _ in 0..64 {
                    let mut b = [0];
                    s.read_exact(&mut b)?;
                    line.push(b[0]);
                    if b[0] == b'\n' {
                        break;
                    }
                }
                line
            };
            ensure!(
                ack.starts_with(b"OK ") && ack.ends_with(b"\n"),
                "Firecracker vsock handshake failed"
            );
            wire::send(
                &mut s,
                &Request {
                    version: wire::VERSION,
                    command: command.into(),
                },
            )?;
            send_inputs(&mut s)?;
            let reply: Reply = wire::recv(&mut s)?;
            if reply.code == 0 {
                wire::receive_files(&mut s, out)?;
            }
            Ok(reply)
        })();
        drop(vm);
        result.with_context(|| {
            let log = wire::limit_log(log_path).unwrap_or_default();
            format!(
                "microVM job failed (elapsed {:?}): {}",
                start.elapsed(),
                log.trim()
            )
        })
    }
}

#[cfg(target_os = "linux")]
pub fn guest() -> Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: Linux assigns AF_VSOCK descriptors, and each successful fd is owned exactly once.
    let raw = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut address: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    address.svm_family = libc::AF_VSOCK as _;
    address.svm_port = wire::PORT;
    address.svm_cid = libc::VMADDR_CID_ANY;
    let rc = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&raw const address).cast(),
            std::mem::size_of_val(&address) as _,
        )
    };
    if rc != 0 || unsafe { libc::listen(fd.as_raw_fd(), 8) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    eprintln!("ZIPCI_READY v{}", wire::VERSION);
    loop {
        let s = unsafe {
            libc::accept4(
                fd.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if s < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        let mut stream = unsafe { File::from_raw_fd(s) };
        if let Err(e) = guest_request(&mut stream) {
            eprintln!("guest request: {e:#}");
        }
    }
}
#[cfg(not(target_os = "linux"))]
pub fn guest() -> Result<()> {
    bail!("the guest agent requires Linux and AF_VSOCK")
}

#[cfg(any(target_os = "linux", test))]
fn guest_request(s: &mut (impl Read + Write)) -> Result<()> {
    let request: Request = wire::recv(s)?;
    ensure!(
        request.version == wire::VERSION,
        "guest protocol version mismatch"
    );
    let tmp = tempfile::Builder::new().prefix("zipci-job-").tempdir()?;
    let src = tmp.path().join("src");
    let deps = tmp.path().join("deps");
    let out = tmp.path().join("out");
    for d in [&src, &deps, &out] {
        fs::create_dir(d)?;
    }
    wire::receive_files(s, tmp.path())?;
    let log_path = tmp.path().join("job.log");
    let log = File::create(&log_path)?;
    let status = Command::new("/bin/sh")
        .arg("-ec")
        .arg(request.command)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("HOME", tmp.path())
        .env("ZIPCI_DEPS", deps)
        .env("ZIPCI_OUT", &out)
        .current_dir(src)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .status()?;
    let code = status.code().unwrap_or(1);
    wire::send(
        s,
        &Reply {
            code,
            log: wire::limit_log(log_path)?,
        },
    )?;
    if code == 0 {
        wire::send_files(s, &out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_runs_a_command_with_host_inputs_and_returns_output() -> Result<()> {
        let (mut host, mut guest) = UnixStream::pair()?;
        let worker = thread::spawn(move || guest_request(&mut guest));
        wire::send(
            &mut host,
            &Request {
                version: wire::VERSION,
                command: r#"cat message "$ZIPCI_DEPS/build/result" > "$ZIPCI_OUT/joined""#.into(),
            },
        )?;
        let inputs = tempfile::tempdir()?;
        fs::create_dir(inputs.path().join("src"))?;
        fs::create_dir_all(inputs.path().join("deps/build"))?;
        fs::write(inputs.path().join("src/message"), "source ")?;
        fs::write(inputs.path().join("deps/build/result"), "artifact")?;
        wire::send_files(&mut host, inputs.path())?;
        let reply: Reply = wire::recv(&mut host)?;
        ensure!(reply.code == 0, "{}", reply.log);
        let outputs = tempfile::tempdir()?;
        wire::receive_files(&mut host, outputs.path())?;
        worker.join().expect("guest thread")?;
        assert_eq!(fs::read(outputs.path().join("joined"))?, b"source artifact");
        Ok(())
    }
}
