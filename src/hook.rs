//! Optional loopback-only GitHub receiver. Put a TLS proxy enforcing
//! request deadlines and body limits in front. Handlers should recheck the
//! current trusted branch tip before use, as deliveries can be out of order.
use anyhow::{Context, Result, ensure};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 25 * 1024 * 1024;
const REPLAY_WINDOW: usize = 4096;

pub(crate) fn read_secret(path: &Path) -> Result<Vec<u8>> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("opening webhook secret")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && matches!(meta.mode() & 0o7777, 0o600 | 0o400),
        "webhook secret must be a private regular file (mode 0600 or 0400)"
    );
    let mut secret = Vec::new();
    file.take(4097).read_to_end(&mut secret)?;
    ensure!(
        secret.len() <= 4096,
        "webhook secret file exceeds 4096 bytes"
    );
    if secret.ends_with(b"\n") {
        secret.pop();
        if secret.ends_with(b"\r") {
            secret.pop();
        }
    }
    ensure!(
        !secret.iter().all(u8::is_ascii_whitespace),
        "empty webhook secret"
    );
    Ok(secret)
}

pub(crate) fn authenticate(secret: &[u8], signature: &str, body: &[u8]) -> Option<[u8; 32]> {
    let hex = signature.strip_prefix("sha256=")?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut tag = [0u8; 32];
    for (i, byte) in tag.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).ok()?;
    mac.update(body);
    mac.verify_slice(&tag).ok()?;
    Some(tag)
}

#[derive(Deserialize)]
struct Push {
    repository: Repository,
    #[serde(rename = "ref")]
    reference: String,
    deleted: bool,
    after: String,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

// The wake-up channel carries at most one signal. Replace obsolete pending
// work without interrupting a running handler or blocking the HTTP response.
struct Queue {
    latest: Arc<Mutex<Option<String>>>,
    wake: mpsc::SyncSender<()>,
}

impl Queue {
    fn new(mut handle: impl FnMut(String) + Send + 'static) -> Result<Self> {
        let latest = Arc::new(Mutex::new(None));
        let next = Arc::clone(&latest);
        let (wake, ready) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("zipci-push".into())
            .spawn(move || {
                while ready.recv().is_ok() {
                    let sha = next.lock().unwrap().take();
                    if let Some(sha) = sha {
                        handle(sha);
                    }
                }
            })?;
        Ok(Self { latest, wake })
    }

    fn submit(&self, sha: String) -> bool {
        *self.latest.lock().unwrap() = Some(sha);
        !matches!(
            self.wake.try_send(()),
            Err(mpsc::TrySendError::Disconnected(_))
        )
    }
}

// A single request per connection behind a buffering TLS proxy. Set a hard
// deadline across all reads so slowly trickled data cannot keep it alive.
struct TimedRead<'a>(&'a TcpStream, Instant);

impl Read for TimedRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.1.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.0.set_read_timeout(Some(remaining))?;
        self.0.read(buf)
    }
}

fn read_status(err: io::Error) -> u16 {
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => 408,
        _ => 400,
    }
}

fn header<'a>(headers: &[httparse::Header<'a>], name: &str) -> Option<&'a str> {
    let mut fields = headers.iter().filter(|h| h.name.eq_ignore_ascii_case(name));
    let value = std::str::from_utf8(fields.next()?.value).ok()?;
    fields.next().is_none().then_some(value)
}

type Submit = dyn FnMut(&str, &str, [u8; 32], &[u8]) -> u16;

pub(crate) struct Receiver {
    events: &'static [&'static str],
    secret: Vec<u8>,
    recent: VecDeque<(String, [u8; 32])>,
    submit: Box<Submit>,
}

impl Receiver {
    fn read_request(&mut self, mut reader: impl BufRead) -> Result<u16, u16> {
        let mut head = Vec::new();
        let mut limited = reader.by_ref().take(MAX_HEAD as u64);
        while !head.ends_with(b"\r\n\r\n") {
            if limited.limit() == 0 {
                return Err(431);
            }
            if limited.read_until(b'\n', &mut head).map_err(read_status)? == 0 {
                return Err(400);
            }
        }
        let mut fields = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut fields);
        match req.parse(&head) {
            Ok(httparse::Status::Complete(n)) if n == head.len() => {}
            Err(httparse::Error::TooManyHeaders) => return Err(431),
            _ => return Err(400),
        }
        if req.method != Some("POST") {
            return Err(405);
        }
        if !matches!(req.path, Some("/" | "/github")) {
            return Err(404);
        }
        for h in req.headers.iter() {
            if h.name.eq_ignore_ascii_case("Transfer-Encoding") {
                return Err(400);
            }
            if h.name.eq_ignore_ascii_case("Expect") {
                return Err(417);
            }
        }
        let raw_len = header(req.headers, "Content-Length").ok_or(411u16)?;
        if raw_len.is_empty() || !raw_len.bytes().all(|b| b.is_ascii_digit()) {
            return Err(400);
        }
        let len = raw_len.parse::<usize>().map_err(|_| 413u16)?;
        if len > MAX_BODY {
            return Err(413);
        }
        let mut body = vec![0; len];
        reader.read_exact(&mut body).map_err(read_status)?;
        Ok(self.receive(req.headers, &body))
    }

    fn receive(&mut self, headers: &[httparse::Header<'_>], body: &[u8]) -> u16 {
        let Some(event) = header(headers, "X-GitHub-Event").filter(|e| self.events.contains(e))
        else {
            return 204;
        };
        if !header(headers, "Content-Type").is_some_and(|t| {
            t.split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        }) {
            return 415;
        }
        let Some(tag) = header(headers, "X-Hub-Signature-256")
            .and_then(|sig| authenticate(&self.secret, sig, body))
        else {
            return 401;
        };
        let Some(id) = header(headers, "X-GitHub-Delivery").filter(|s| {
            (1..=128).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }) else {
            return 400;
        };
        // Delivery IDs are outside the HMAC. Also check the authenticated
        // tag so changing only the header cannot resubmit a known body.
        if self
            .recent
            .iter()
            .any(|(old, mac)| old == id || *mac == tag)
        {
            return 204;
        }
        let result = (self.submit)(event, id, tag, body);
        if result != 202 {
            return result;
        }
        if self.recent.len() == REPLAY_WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back((id.to_owned(), tag));
        202
    }

    pub(crate) fn new(
        events: &'static [&'static str],
        secret: Vec<u8>,
        submit: impl FnMut(&str, &str, [u8; 32], &[u8]) -> u16 + 'static,
    ) -> Self {
        Self {
            events,
            secret,
            recent: VecDeque::new(),
            submit: Box::new(submit),
        }
    }

    fn pushes(repo: String, reference: String, secret: Vec<u8>, queue: Queue) -> Self {
        Self::new(&["push"], secret, move |_, _, _, body| {
            let Ok(push) = serde_json::from_slice::<Push>(body) else {
                return 400;
            };
            if push.deleted || push.reference != reference || push.repository.full_name != repo {
                return 204;
            }
            if !matches!(push.after.len(), 40 | 64)
                || !push.after.bytes().all(|c| c.is_ascii_hexdigit())
                || push.after.bytes().all(|c| c == b'0')
            {
                return 400;
            }
            if !queue.submit(push.after.to_ascii_lowercase()) {
                return 503;
            }
            202
        })
    }
}

pub(crate) fn loopback(address: &str) -> Result<SocketAddr> {
    let addr: SocketAddr = address.parse().context("--listen requires an IP:port")?;
    ensure!(
        addr.ip().is_loopback(),
        "webhook listener must bind to loopback"
    );
    Ok(addr)
}

pub fn listen(mut args: impl Iterator<Item = String>) -> Result<()> {
    let mut options = BTreeMap::new();
    while let Some(flag) = args.next() {
        ensure!(
            matches!(
                flag.as_str(),
                "--repo" | "--ref" | "--listen" | "--secret-file" | "--handler"
            ),
            "unknown listener flag {flag}"
        );
        let value = args
            .next()
            .with_context(|| format!("{flag} requires a value"))?;
        ensure!(
            options.insert(flag.clone(), value).is_none(),
            "duplicate flag {flag}"
        );
    }
    let repo = options
        .remove("--repo")
        .context("--repo OWNER/REPO required")?;
    let reference = options
        .remove("--ref")
        .context("--ref refs/heads/BRANCH required")?;
    ensure!(
        repo.split_once('/')
            .is_some_and(|(owner, name)| !owner.is_empty()
                && !name.is_empty()
                && !name.contains('/')),
        "expected OWNER/REPO"
    );
    ensure!(
        reference
            .strip_prefix("refs/heads/")
            .is_some_and(|s| !s.is_empty()),
        "expected a fully qualified branch ref"
    );
    let addr = loopback(options.get("--listen").context("--listen required")?)?;
    let secret = read_secret(Path::new(
        options
            .get("--secret-file")
            .context("--secret-file required")?,
    ))?;
    let handler = options.remove("--handler").context("--handler required")?;
    let meta = fs::symlink_metadata(&handler).context("checking handler")?;
    ensure!(
        Path::new(&handler).is_absolute()
            && meta.is_file()
            && meta.mode() & 0o111 != 0
            && meta.mode() & 0o022 == 0,
        "--handler must be an absolute regular executable protected from group and other writes"
    );
    let queue = Queue::new(move |sha| {
        match Command::new(&handler)
            .arg(&sha)
            .stdin(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => eprintln!("push handler for {sha} exited with {status}"),
            Err(err) => eprintln!("cannot run push handler for {sha}: {err}"),
        }
    })?;
    let receiver = Receiver::pushes(repo, reference, secret, queue);
    let listener = TcpListener::bind(addr).context("binding webhook listener")?;
    eprintln!("Listening for signed pushes on {}", listener.local_addr()?);
    serve(listener, receiver, || false)
}

pub(crate) fn serve(
    listener: TcpListener,
    mut receiver: Receiver,
    stopping: impl Fn() -> bool,
) -> Result<()> {
    for stream in listener.incoming() {
        if stopping() {
            break;
        }
        let mut stream = match stream {
            Ok(stream) => stream,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        stream.set_nonblocking(false)?;
        let request = BufReader::new(TimedRead(&stream, Instant::now() + Duration::from_secs(5)));
        let status = receiver.read_request(request).unwrap_or_else(|s| s);
        // RFC 9112 allows an empty reason phrase. No request data is echoed.
        if stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .is_ok()
        {
            let fields = match status {
                204 => "",
                405 => "Allow: POST\r\nContent-Length: 0\r\n",
                _ => "Content-Length: 0\r\n",
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} \r\nConnection: close\r\n{fields}\r\n"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const PUSH: &str = r#"{"ref":"refs/heads/main","repository":{"full_name":"sample/app"},"deleted":false,"after":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;

    #[test]
    fn github_hmac_vector() {
        // Public test vector from GitHub's "Validating webhook deliveries".
        let secret = b"It's a Secret to Everybody";
        let signature = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        assert!(authenticate(secret, signature, b"Hello, World!").is_some());
        assert!(authenticate(secret, signature, b"Hello, World!\n").is_none());
        assert!(authenticate(b"different", signature, b"Hello, World!").is_none());
        assert!(authenticate(secret, "sha256=oops", b"Hello, World!").is_none());
    }

    fn request(body: &str, id: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(b"fixture").unwrap();
        mac.update(body.as_bytes());
        let sig = format!("sha256={:x}", mac.finalize().into_bytes());

        format!(
            "POST /github HTTP/1.1\r\nContent-Type: application/json; charset=utf-8\r\n\
        X-GitHub-Event: push\r\nX-GitHub-Delivery: {id}\r\nX-Hub-Signature-256: {sig}\r\n\
        Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn only_a_matching_authenticated_push_runs_once() -> Result<()> {
        let (sent, received) = mpsc::channel();
        let queue = Queue::new(move |sha| {
            let _ = sent.send(sha);
        })?;
        let mut receiver = Receiver::pushes(
            "sample/app".into(),
            "refs/heads/main".into(),
            b"fixture".to_vec(),
            queue,
        );

        let mut post = |raw: &str| receiver.read_request(raw.as_bytes()).unwrap_or_else(|s| s);
        let valid = request(PUSH, "one");
        assert_eq!(post(&valid.replace("sample/app", "source/app")), 401);
        assert_eq!(
            post(&valid.replace("Content-Type", "X-HUB-Signature-256: other\r\nContent-Type")),
            401
        );
        assert_eq!(
            post("POST / HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n"),
            413
        );
        assert_eq!(post("POST / HTTP/1.1\r\n\r\n"), 411);
        assert_eq!(post("POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nfoo"), 400);
        assert_eq!(
            post(&valid.replace("Content-Type", "content-length: 1\r\nContent-Type")),
            411
        );
        assert_eq!(
            post(&valid.replace("Content-Type", "Transfer-Encoding: chunked\r\nContent-Type")),
            400
        );
        assert_eq!(
            post(&format!(
                "POST / HTTP/1.1\r\nX: {}\r\n\r\n",
                "a".repeat(MAX_HEAD)
            )),
            431
        );
        for (old, new, status) in [
            ("sample/app", "other/app", 204),
            ("main", "feature", 204),
            ("false", "true", 204),
            ("aaaaaaaa", "aaa;echo", 400),
            ("aaaaaaaa", "aaaa", 400),
            ("aaaaaaaa", "00000000", 400),
        ] {
            let body = PUSH.replace(old, new);
            assert_eq!(post(&request(&body, "one")), status);
        }
        assert_eq!(post(&valid), 202);
        assert_eq!(
            received.recv_timeout(Duration::from_secs(3))?,
            "a".repeat(40)
        );
        assert_eq!(post(&request(PUSH, "two")), 204);
        let long = PUSH.replace(&"a".repeat(40), &"B".repeat(64));
        assert_eq!(post(&request(&long, "one")), 204);
        assert_eq!(post(&request(&long, "two")), 202);
        assert_eq!(
            received.recv_timeout(Duration::from_secs(3))?,
            "b".repeat(64)
        );
        Ok(())
    }

    #[test]
    fn coalesces_pending_work_without_killing_running_handler() -> Result<()> {
        let (started, jobs) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let queue = Queue::new(move |job| {
            let _ = started.send(job);
            let _ = wait.recv();
        })?;
        assert!(queue.submit("first".into()));
        assert_eq!(jobs.recv_timeout(Duration::from_secs(3))?, "first");
        assert!(queue.submit("superseded".into()));
        assert!(queue.submit("last".into()));
        assert!(jobs.try_recv().is_err());
        release.send(())?;
        assert_eq!(jobs.recv_timeout(Duration::from_secs(3))?, "last");
        release.send(())?;
        Ok(())
    }

    #[test]
    fn requires_loopback_and_private_regular_secret() -> Result<()> {
        assert!(loopback("0.0.0.0:8000").is_err());
        assert!(loopback("[::]:8000").is_err());
        assert!(loopback("127.0.0.1:8000").is_ok());
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("key");
        fs::write(&path, "fixture\r\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(read_secret(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert_eq!(read_secret(&path)?, b"fixture");
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&path, &alias)?;
        assert!(read_secret(&alias).is_err());
        fs::write(&path, "\n")?;
        assert!(read_secret(&path).is_err());
        Ok(())
    }
}
