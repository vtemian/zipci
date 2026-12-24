use crate::{
    live,
    wire::{self, Reply, Request},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

// These optional fields are local to the VM protocol. Older snapshots
// ignore the request flag and return a plain reply without measurements.
#[derive(Serialize, Deserialize)]
struct VmRequest {
    #[serde(flatten)]
    request: Request,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    benchmark: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    failed_outputs: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    extended_logs: bool,
}

#[derive(Serialize, Deserialize)]
struct VmReply {
    #[serde(flatten)]
    reply: Reply,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timings: Option<crate::benchmark::GuestTimings>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: String,
    #[serde(skip)]
    cache_identity: String,
    pub firecracker: PathBuf,
    pub snapshot: PathBuf,
    pub memory: PathBuf,
    pub rootfs: PathBuf,
    #[serde(default)]
    pub writable_root: bool,
    #[serde(default)]
    pub fixed_root: bool,
    #[serde(default)]
    pub https_host: Option<String>,
    pub source_disk: Option<crate::source_disk::Disk>,
}
impl Profile {
    pub fn load(path: &Path) -> Result<Self> {
        let path = path.canonicalize()?;
        let mut p: Self = toml::from_str(&fs::read_to_string(&path)?)?;
        ensure!(
            p.id.len() == 64 && p.id.bytes().all(|b| b.is_ascii_hexdigit()),
            "profile id must be a SHA-256 fingerprint"
        );
        ensure!(
            !(p.fixed_root && p.writable_root),
            "fixed disk must be read-only"
        );
        if let Some(disk) = &p.source_disk {
            ensure!(
                p.fixed_root,
                "source disk requires a fixed read-only snapshot"
            );
            disk.validate()?;
        }
        let parent = path.parent().context("missing profile directory")?;
        for f in [
            &mut p.firecracker,
            &mut p.snapshot,
            &mut p.memory,
            &mut p.rootfs,
        ] {
            *f = parent.join(&*f);
        }
        // A snapshot can be served with different disk and tunnel policies.
        // Keep those executions out of each other's result caches.
        p.cache_identity = serde_json::to_string(&(
            wire::VERSION,
            &p.id,
            p.writable_root,
            p.fixed_root,
            &p.https_host,
        ))?;
        // The snapshot fingerprint already includes the whole drive. An SSH
        // client has only that fingerprint and the transport policy.
        Ok(p)
    }
}
pub trait Executor: Sync {
    fn source_disk(&self) -> Option<&crate::source_disk::Disk> {
        None
    }
    fn identity(&self) -> &str;
    fn execute(
        &self,
        command: &str,
        timeout: Duration,
        out: &Path,
        send_inputs: &mut dyn FnMut(&mut UnixStream) -> Result<()>,
        logs: &mut live::Output,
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
    // Firecracker binds its API socket a few milliseconds after exec. Poll
    // briskly at first so each restore does not sleep past that moment.
    let mut pause = Duration::from_micros(200);
    loop {
        match UnixStream::connect(path) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= deadline => {
                return Err(e).with_context(|| format!("connect {path:?}"));
            }
            Err(_) => {
                thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(5));
            }
        }
    }
}

// An optional single-destination TLS tunnel. The guest has no network interface.
struct Tunnel {
    stop: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Tunnel {
    fn open(socket: &Path, host: String) -> Result<Self> {
        use std::net::{Shutdown, TcpStream};
        use std::os::unix::net::UnixListener;
        let listener = UnixListener::bind(socket)?;
        listener.set_nonblocking(true)?;
        let (stop, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            while rx.recv_timeout(Duration::from_millis(20)).is_err() {
                let Ok((mut guest, _)) = listener.accept() else {
                    continue;
                };
                let Ok(mut server) = TcpStream::connect((host.as_str(), 443)) else {
                    continue;
                };
                let timeout = Some(Duration::from_secs(20));
                let _ = server.set_read_timeout(timeout);
                let _ = server.set_write_timeout(timeout);
                let _ = guest.set_read_timeout(timeout);
                let _ = guest.set_write_timeout(timeout);
                let (Ok(mut upstream), Ok(mut client)) = (server.try_clone(), guest.try_clone())
                else {
                    continue;
                };
                thread::spawn(move || {
                    let _ = std::io::copy(&mut client, &mut upstream);
                    let _ = upstream.shutdown(Shutdown::Write);
                });
                thread::spawn(move || {
                    let _ = std::io::copy(&mut server, &mut guest);
                    let _ = guest.shutdown(Shutdown::Write);
                });
            }
        });
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}
impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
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
            .env_remove("ZIPCI_SECRETS_DIR")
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
// The kernel needs tens of milliseconds to release a killed guest's memory
// and KVM state. Every byte of the reply is already on the host, so collect
// the exit status off the job's slot. A bounded backlog keeps a burst of
// finished guests from overlapping an unbounded number of new restores.
static REAPING: AtomicUsize = AtomicUsize::new(0);
const MAX_REAPING: usize = 16;

struct Reap {
    child: Arc<Mutex<Child>>,
    watchdog: Option<thread::JoinHandle<()>>,
}
impl Reap {
    fn run(self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.wait();
        }
        if let Some(t) = self.watchdog {
            let _ = t.join();
        }
    }
}

impl Vm {
    // A killed process can still be inside a write to its log. Callers that
    // read the log next wait for it to be gone.
    fn exited(&self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        let _ = self.cancel.send(());
        // SIGKILL is synchronous and cannot be ignored. Only the wait is deferred.
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
        }
        let pending = Arc::new(Mutex::new(Some(Reap {
            child: Arc::clone(&self.child),
            watchdog: self.watchdog.take(),
        })));
        if REAPING.fetch_add(1, Relaxed) < MAX_REAPING {
            let handoff = Arc::clone(&pending);
            let spawned = thread::Builder::new()
                .name("zipci-reap".into())
                .spawn(move || {
                    let reap = handoff.lock().ok().and_then(|mut slot| slot.take());
                    if let Some(reap) = reap {
                        reap.run();
                    }
                    REAPING.fetch_sub(1, Relaxed);
                });
            if spawned.is_ok() {
                return;
            }
        }
        REAPING.fetch_sub(1, Relaxed);
        let reap = pending.lock().ok().and_then(|mut slot| slot.take());
        if let Some(reap) = reap {
            reap.run();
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
    fn source_disk(&self) -> Option<&crate::source_disk::Disk> {
        self.source_disk
            .as_ref()
            .filter(|_| !crate::benchmark::force_inline())
    }
    fn identity(&self) -> &str {
        &self.cache_identity
    }

    fn execute(
        &self,
        command: &str,
        timeout: Duration,
        out: &Path,
        send_inputs: &mut dyn FnMut(&mut UnixStream) -> Result<()>,
        logs: &mut live::Output,
    ) -> Result<Reply> {
        let start = Instant::now();
        let setup_started = start;
        let credentials = logs.keys();
        ensure!(
            credentials.is_none() || logs.count() == 1,
            "protected jobs cannot share a guest"
        );
        // KVM allocation and vsock setup can fail before the handshake.
        // Never retry after beginning to send a request.
        let mut delays = [0, 250, 1000, 3000].into_iter().peekable();
        let mut attempt = 0;
        while let Some(delay) = delays.next() {
            attempt += 1;
            let pause = Duration::from_millis(delay);
            if start.elapsed() + pause >= timeout {
                bail!("timeout while restoring snapshot");
            }
            if delay != 0 {
                eprintln!(
                    "Transient VM startup failure before job submission, retrying in {delay} ms"
                );
                thread::sleep(pause);
            }
            // A failed attempt may have dirtied a writable disk during resume.
            let disk = if self.writable_root {
                // State/output dir must share a reflink-capable filesystem with the image.
                let dst = out
                    .parent()
                    .context("output has no parent")?
                    .join(format!("job-rootfs-{attempt}"));
                reflink(&self.rootfs, &dst)?;
                dst
            } else {
                self.rootfs.clone()
            };
            let remaining = timeout
                .checked_sub(start.elapsed())
                .context("VM deadline expired")?;
            let socket_dir = tempfile::Builder::new()
                .prefix("zipci-")
                .tempdir_in("/tmp")?;
            let api_sock = socket_dir.path().join("api");
            let vsock = socket_dir.path().join("vsock");
            let _tunnel = self
                .https_host
                .as_ref()
                .map(|host| Tunnel::open(&socket_dir.path().join("vsock_8443"), host.clone()))
                .transpose()?;
            let log_path = socket_dir.path().join("firecracker.log");
            let start = Instant::now();
            let timer = crate::benchmark::span("vm_spawn");
            let vm = Vm::launch(
                &self.firecracker,
                &api_sock,
                remaining,
                if credentials.is_some() {
                    File::options().write(true).open("/dev/null")?
                } else {
                    File::create(&log_path)?
                },
            )?;
            drop(timer);
            crate::benchmark::vm_launched();
            let mut phase = RestorePhase::Startup;
            let result: Result<Reply> = (|| {
                let mut load = json!({
                    "snapshot_path": self.snapshot,
                    "mem_backend": {"backend_type":"File","backend_path": self.memory},
                    "resume_vm": true,
                    "vsock_override":{"uds_path":vsock},
                });
                if !self.fixed_root {
                    load["drive_overrides"] = json!([{"drive_id":"rootfs","path_on_host":disk}]);
                }
                let timer = crate::benchmark::span("vm_snapshot_load");
                api(
                    &api_sock,
                    "/snapshot/load",
                    &load,
                    start + remaining.min(Duration::from_secs(10)),
                )?;
                drop(timer);
                let timer = crate::benchmark::span("vm_handshake");
                // Firecracker reads CONNECT immediately after accept. Preformat
                // the entire line and write it before any further syscalls.
                let hello = format!("CONNECT {}\n", wire::PORT);
                let mut s = connect(&vsock, start + remaining.min(Duration::from_secs(10)))?;
                phase = RestorePhase::Handshake;
                s.write_all(hello.as_bytes())?;
                s.set_read_timeout(Some(remaining))?;
                s.set_write_timeout(Some(remaining))?;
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
                drop(timer);
                crate::benchmark::vm_ready(setup_started.elapsed());
                phase = RestorePhase::Submitted;
                let timer = crate::benchmark::span("vm_send");
                wire::send(
                    &mut s,
                    &VmRequest {
                        request: Request {
                            version: if credentials.is_some() {
                                crate::secrets::VERSION
                            } else {
                                wire::VERSION
                            },
                            command: command.into(),
                        },
                        benchmark: crate::benchmark::enabled(),
                        live: (logs.count() > 0).then_some(logs.count()),
                        failed_outputs: logs.failed_outputs(),
                        extended_logs: logs.extended(),
                    },
                )?;
                if let Some(keys) = credentials {
                    keys.handshake(&mut s)?;
                }
                send_inputs(&mut s)?;
                drop(timer);
                let timer = crate::benchmark::span("vm_wait");
                let VmReply { mut reply, timings } = logs.receive(&mut s)?;
                drop(timer);
                let _timer = crate::benchmark::span("vm_receive");
                logs.mask_reply(&mut reply);
                if let Some(t) = timings {
                    crate::benchmark::record_guest(t);
                }
                reply.receive_outputs(
                    &mut s,
                    out,
                    logs.failed_outputs() && logs.count() == 1,
                    credentials,
                )?;
                Ok(reply)
            })();
            let timer = crate::benchmark::span("vm_teardown");
            if result.is_err() {
                // The log decides whether this start is retried.
                vm.exited();
            }
            drop(vm);
            drop(timer);
            if result.is_ok() {
                return result;
            }
            if credentials.is_some() && phase == RestorePhase::Submitted {
                bail!("protected VM execution failed, check guest support and artifact policy");
            }
            let log = wire::limit_log(log_path).unwrap_or_default();
            let kind = result
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<std::io::Error>())
                .map(std::io::Error::kind);
            if delays.peek().is_none() || !retry_restore(phase, kind, &log) {
                return result.with_context(|| {
                    format!(
                        "microVM job failed (elapsed {:?}): {}",
                        start.elapsed(),
                        log.trim()
                    )
                });
            }
            if crate::benchmark::enabled() {
                let stage = match phase {
                    RestorePhase::Startup => "startup",
                    RestorePhase::Handshake => "handshake",
                    RestorePhase::Submitted => "submitted",
                };
                eprintln!(
                    "VM startup failure detail: stage={stage} kind={kind:?} error={:#} log={:?}",
                    result.as_ref().err().unwrap(),
                    log.lines().last().unwrap_or_default()
                );
            }
        }
        unreachable!()
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum RestorePhase {
    Startup,
    Handshake,
    Submitted,
}

fn retry_restore(phase: RestorePhase, kind: Option<std::io::ErrorKind>, log: &str) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset, UnexpectedEof};
    // The VMM can close the socket before its vsock error reaches the log.
    // Retry transport errors only while exchanging CONNECT and its reply.
    phase != RestorePhase::Submitted
        && ((phase == RestorePhase::Handshake
            && matches!(kind, Some(BrokenPipe | ConnectionReset | UnexpectedEof)))
            || log.contains("Failure during vcpu run: Out of memory (os error 12)")
            || log.lines().any(|line| {
                line.contains("vsock: error adding local-init connection: UnixRead(")
                    && line.contains("kind: WouldBlock")
            }))
}

#[test]
fn handshake_disconnects_are_recoverable_only_before_the_first_request_byte() {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset, PermissionDenied, UnexpectedEof};
    for kind in [BrokenPipe, ConnectionReset, UnexpectedEof] {
        assert!(retry_restore(RestorePhase::Handshake, Some(kind), ""));
        assert!(!retry_restore(RestorePhase::Submitted, Some(kind), ""));
        assert!(!retry_restore(RestorePhase::Startup, Some(kind), ""));
    }
    assert!(!retry_restore(
        RestorePhase::Handshake,
        Some(PermissionDenied),
        ""
    ));
}

#[test]
fn retry_only_transient_vsock_setup_failures_before_submission() {
    let race =
        "vsock: error adding local-init connection: UnixRead(Os { code: 11, kind: WouldBlock })";
    assert!(retry_restore(RestorePhase::Startup, None, race));
    assert!(!retry_restore(RestorePhase::Submitted, None, race));
    assert!(!retry_restore(
        RestorePhase::Startup,
        None,
        "unrelated read error: kind: WouldBlock"
    ));
    assert!(!retry_restore(
        RestorePhase::Startup,
        None,
        &race.replace("WouldBlock", "InvalidInput")
    ));
}

#[test]
fn retry_only_before_submission_on_kvm_allocation_failure() {
    let oom = "vcpu 0] Failure during vcpu run: Out of memory (os error 12)";
    assert!(retry_restore(RestorePhase::Startup, None, oom));
    assert!(!retry_restore(RestorePhase::Submitted, None, oom));
    assert!(!retry_restore(RestorePhase::Startup, None, "bad snapshot"));
    assert!(!retry_restore(
        RestorePhase::Submitted,
        None,
        "connection reset by peer"
    ));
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
    if let Ok(mut drive) = source_drive() {
        let pin = crate::source_disk::drive_pin(&mut drive)?;
        eprintln!("ZIPCI_SOURCE_READY v1 {pin}");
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
fn source_drive() -> Result<File> {
    use std::os::{fd::AsFd, unix::fs::FileTypeExt};
    // Init opens the read-only drive before dropping privileges. The shell
    // receives /dev/null, and this clone closes before command execution.
    let drive = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    ensure!(
        drive.metadata()?.file_type().is_block_device(),
        "missing source block device"
    );
    Ok(drive)
}

#[cfg(any(target_os = "linux", test))]
fn guest_request(s: &mut (impl Read + Write)) -> Result<()> {
    let VmRequest {
        request,
        benchmark,
        live,
        failed_outputs,
        extended_logs,
    } = wire::recv(s)?;
    use crate::secrets;
    let credentials = match request.version {
        wire::VERSION => None,
        secrets::VERSION if live == Some(1) => {
            s.write_all(secrets::READY)?;
            s.flush()?;
            Some(secrets::Values::receive(s)?)
        }
        _ => bail!("guest protocol version mismatch"),
    };
    let tmp = tempfile::Builder::new().prefix("zipci-job-").tempdir()?;
    let src = tmp.path().join("src");
    let deps = tmp.path().join("deps");
    let out = tmp.path().join("out");
    for d in [&src, &deps, &out] {
        fs::create_dir(d)?;
    }
    let mut timings = benchmark.then(crate::benchmark::GuestTimings::default);
    crate::source_disk::receive(s, tmp.path(), source_drive, timings.as_mut())?;
    let budget = live::limit(extended_logs);
    if extended_logs {
        ensure!(live.is_some(), "extended logs require a live job");
        live::announce(s)?;
    }
    let log_path = tmp.path().join("job.log");
    let mut command = Command::new("/bin/sh");
    command
        .arg("-ec")
        .arg(request.command)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("HOME", tmp.path())
        .env("ZIPCI_DEPS", deps)
        .env("ZIPCI_OUT", &out)
        .current_dir(src)
        .stdin(Stdio::null());
    if credentials.is_none() {
        let log = File::create(&log_path)?;
        command.stdout(log.try_clone()?).stderr(log);
    }
    // Keep the helper's diagnostics separate. An older batch helper ignores
    // this private directory and returns its usual per-member result logs.
    let mut readers = vec![];
    match live {
        None => (),
        Some(1) if credentials.is_some() => (),
        Some(1) => readers.push(
            File::options()
                .read(true)
                .write(extended_logs)
                .open(&log_path)?,
        ),
        Some(n @ 2..=8) => {
            let dir = tmp.path().join("batch-logs");
            fs::create_dir(&dir)?;
            for i in 0..n {
                readers.push(File::create_new(dir.join(i.to_string()))?);
            }
            command.env(live::BATCH_LOGS, dir);
            if extended_logs {
                command.env(live::BATCH_EXTENDED, "1");
            }
            if failed_outputs {
                command.env(live::FAILED_OUTPUTS, "1");
            }
        }
        _ => bail!("invalid guest log count"),
    }
    let start = Instant::now();
    let status = if let Some(keys) = &credentials {
        live::protected(command, keys, s, budget)?
    } else if readers.is_empty() {
        command.status()?
    } else {
        live::follow(&mut command.spawn()?, &readers, s, budget)?
    };
    if let Some(t) = timings.as_mut() {
        t.command = start.elapsed();
    }
    let code = status.code().unwrap_or(1);
    let blocked = credentials
        .as_ref()
        .is_some_and(|keys| !keys.safe_outputs(&out));
    let diagnostics =
        !blocked && code != 0 && failed_outputs && live == Some(1) && wire::diagnostic_files(&out);
    wire::send(
        s,
        &VmReply {
            reply: Reply {
                code: if blocked && code == 0 { 1 } else { code },
                failed_outputs: diagnostics,
                log: if blocked {
                    "Protected job outputs were rejected".into()
                } else if live == Some(1) {
                    String::new()
                } else {
                    wire::limit_log(log_path)?
                },
            },
            timings,
        },
    )?;
    if !blocked && (code == 0 || diagnostics) {
        wire::send_files(s, &out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_summary_and_local_disk_profile_share_the_sealed_identity() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("profile.toml");
        let base = format!(
            "id='{}'\nfirecracker='fc'\nsnapshot='s'\nmemory='m'\nrootfs='r'\nfixed_root=true\n",
            "a".repeat(64)
        );
        fs::write(&path, &base)?;
        let summary = Profile::load(&path)?;
        fs::write(
            &path,
            format!(
                "{base}source_disk={{path='/base',index_sha256='{}'}}\n",
                "b".repeat(64)
            ),
        )?;
        let worker = Profile::load(&path)?;
        assert_eq!(worker.identity(), summary.identity());
        assert!(summary.source_disk().is_none());
        assert!(worker.source_disk().is_some());
        Ok(())
    }

    #[test]
    fn guest_timings_are_opt_in_and_compatible_with_old_snapshots() -> Result<()> {
        let request = Request {
            version: wire::VERSION,
            command: "true".into(),
        };
        let plain = serde_json::to_value(&request)?;
        let legacy: VmRequest = serde_json::from_value(plain.clone())?;
        assert!(!legacy.benchmark);
        assert_eq!(serde_json::to_value(legacy)?, plain);
        let old: VmReply = serde_json::from_value(json!({"code": 0, "log": ""}))?;
        assert!(old.timings.is_none());

        let (mut host, mut guest) = UnixStream::pair()?;
        let worker = thread::spawn(move || guest_request(&mut guest));
        wire::send(
            &mut host,
            &VmRequest {
                request,
                benchmark: true,
                live: None,
                failed_outputs: false,
                extended_logs: false,
            },
        )?;
        let inputs = tempfile::tempdir()?;
        fs::write(inputs.path().join("input"), b"test")?;
        wire::send_files(&mut host, inputs.path())?;
        let reply: VmReply = wire::recv(&mut host)?;
        assert_eq!(reply.reply.code, 0);
        let t = reply.timings.unwrap();
        assert!(t.command > Duration::ZERO && t.materialize > Duration::ZERO);
        assert_eq!(t.verify, Duration::ZERO);
        wire::receive_files(&mut host, tempfile::tempdir()?.path())?;
        worker.join().unwrap()
    }

    #[test]
    fn guest_streams_before_exit_without_replaying_failure_logs() -> Result<()> {
        let signal = tempfile::tempdir()?;
        let path = signal.path().join("release");
        let command = format!(
            r#"printf before >&2
            i=0
            until test -f {path:?}; do
                i=$((i + 1))
                test "$i" -lt 250 || exit 99
                sleep 0.02
            done
            exit 42"#
        );
        let (mut host, mut guest) = UnixStream::pair()?;
        let worker = thread::spawn(move || guest_request(&mut guest));
        wire::send(
            &mut host,
            &json!({"version":wire::VERSION,"command":command,"live":1}),
        )?;
        wire::send_files(&mut host, signal.path())?;
        let mut frame = [0; 10];
        host.read_exact(&mut frame)?;
        assert_eq!(&frame, b"\x80\0\0\x06before");
        fs::write(path, "")?;
        let reply: VmReply = live::Output::Local(&["one"], None).receive(&mut host)?;
        assert_eq!(reply.reply.code, 42);
        assert!(reply.reply.log.is_empty());
        worker.join().unwrap()
    }

    #[test]
    fn only_explicitly_requested_safe_failure_outputs_are_transferred() -> Result<()> {
        let write = r#"printf diagnostic > "$ZIPCI_OUT/report"; exit 7"#;
        for (request, command, expected) in [
            (false, write, false),
            (true, write, true),
            (true, r#"ln -s / "$ZIPCI_OUT/link"; exit 7"#, false),
        ] {
            let (mut host, mut guest) = UnixStream::pair()?;
            let worker = thread::spawn(move || guest_request(&mut guest));
            wire::send(
                &mut host,
                &json!({
                    "version":wire::VERSION,"command":command,"live":1,"failed_outputs":request
                }),
            )?;
            let out = tempfile::tempdir()?;
            wire::send_files(&mut host, out.path())?;
            let reply: VmReply = wire::recv(&mut host)?;
            assert_eq!(reply.reply.code, 7);
            assert_eq!(reply.reply.failed_outputs, expected);
            reply
                .reply
                .receive_outputs(&mut host, out.path(), request, None)?;
            worker.join().unwrap()?;
            assert_eq!(host.read(&mut [0])?, 0);
            if expected {
                assert_eq!(fs::read(out.path().join("report"))?, b"diagnostic");
            } else {
                assert!(wire::scan(out.path())?.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn extended_guest_keeps_failure_output_beyond_the_old_limit() -> Result<()> {
        let (mut host, mut guest) = UnixStream::pair()?;
        let worker = thread::spawn(move || guest_request(&mut guest));
        wire::send(
            &mut host,
            &json!({
                "version":wire::VERSION,"live":1,"extended_logs":true,
                "command":"head -c 300000 /dev/zero; printf failure >&2; exit 7"
            }),
        )?;
        wire::send_files(&mut host, tempfile::tempdir()?.path())?;
        let mut frames = vec![];
        let reply: VmReply =
            live::Output::relay(1, false, &mut frames, None, true).receive(&mut host)?;
        assert_eq!(reply.reply.code, 7);
        assert!(reply.reply.log.is_empty());
        assert!(frames.starts_with(&[255; 4]));
        assert!(frames.len() > wire::LOG_LIMIT as usize);
        assert!(frames.ends_with(b"failure"));
        worker.join().unwrap()
    }

    #[test]
    fn guest_injects_only_with_ack_and_blocks_sensitive_outputs() -> Result<()> {
        use crate::secrets;
        let keys = secrets::Values::new(vec![("TOKEN".into(), "fixture".into())])?;
        for (command, code, file) in [
            (
                r#"test -n "$TOKEN"; printf ok > "$ZIPCI_OUT/data""#,
                0,
                true,
            ),
            (r#"printf %s "$TOKEN" > "$ZIPCI_OUT/data""#, 1, false),
            (r#"touch "$ZIPCI_OUT/$TOKEN"; exit 7"#, 7, false),
            (r#"printf ok > "$ZIPCI_OUT/data"; exit 7"#, 7, true),
        ] {
            let (mut host, mut guest) = UnixStream::pair()?;
            let worker = thread::spawn(move || guest_request(&mut guest));
            wire::send(
                &mut host,
                &json!({
                    "version":secrets::VERSION,"command":command,"live":1,"failed_outputs":true
                }),
            )?;
            let mut ack = vec![0; secrets::READY.len()];
            host.read_exact(&mut ack)?;
            assert_eq!(ack, secrets::READY);
            keys.send(&mut host)?;
            let out = tempfile::tempdir()?;
            wire::send_files(&mut host, out.path())?;
            let reply: VmReply = wire::recv(&mut host)?;
            assert_eq!(reply.reply.code, code);
            assert!(!reply.reply.log.contains("fixture"));
            reply
                .reply
                .receive_outputs(&mut host, out.path(), true, Some(&keys))?;
            assert_eq!(out.path().join("data").exists(), file);
            worker.join().unwrap()?;
            assert_eq!(host.read(&mut [0])?, 0);
        }
        Ok(())
    }

    #[test]
    fn guest_batch_streams_member_logs() -> Result<()> {
        // Re-enter this test as the real batch helper in a dedicated process.
        // This keeps Linux's subreaper policy out of the parent test harness.
        if std::env::var_os("ZIPCI_TEST_CHILD").is_some() {
            return crate::batch_guest::guest();
        }
        let command = format!(
            "ZIPCI_TEST_CHILD=1 exec {:?} --exact vm::tests::guest_batch_streams_member_logs",
            std::env::current_exe()?
        );
        let inputs = tempfile::tempdir()?;
        let deps = inputs.path().join("deps/.zipci");
        fs::create_dir_all(&deps)?;
        let signal = inputs.path().join("release");
        let jobs = [
            json!({"command":format!("printf ready; until test -f {signal:?}; do sleep 0.02; done"),"omit":[],"timeout_secs":5}),
            json!({"command":r#"test -z "$ZIPCI_BATCH_LOGS$ZIPCI_FAILED_OUTPUTS"
                printf details > "$ZIPCI_OUT/report"
                printf failed >&2
                exit 7"#,"omit":[],"timeout_secs":5}),
        ];
        fs::write(deps.join("batch.json"), serde_json::to_vec(&jobs)?)?;
        let (mut host, mut guest) = UnixStream::pair()?;
        let worker = thread::spawn(move || guest_request(&mut guest));
        wire::send(
            &mut host,
            &json!({"version":wire::VERSION,"command":command,"live":2,"failed_outputs":true}),
        )?;
        wire::send_files(&mut host, inputs.path())?;
        let mut frame = [0; 9];
        host.read_exact(&mut frame)?;
        assert_eq!(&frame, b"\x80\0\0\x05ready");
        fs::write(signal, "")?;
        let mut forwarded = vec![];
        let reply: VmReply =
            live::Output::relay(2, true, &mut forwarded, None, false).receive(&mut host)?;
        assert_eq!(reply.reply.code, 0, "{}", reply.reply.log);
        assert_eq!(forwarded, b"\x81\0\0\x06failed");
        let out = tempfile::tempdir()?;
        wire::receive_files(&mut host, out.path())?;
        assert_eq!(fs::read(out.path().join("1/outputs/report"))?, b"details");
        for (i, code) in [0, 7].iter().enumerate() {
            let path = out.path().join(format!("{i}/result.json"));
            let result: crate::batch_guest::Outcome = serde_json::from_slice(&fs::read(path)?)?;
            assert_eq!(result.code, *code);
            assert!(result.log.is_empty());
        }
        worker.join().unwrap()
    }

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
