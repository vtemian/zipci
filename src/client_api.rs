//! Commands for a user-selected ZipCI service. Never discover credentials in a checkout.
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    fs::File,
    io::{Read, Write},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

mod service;

const MAX_BODY: usize = 2 * 1024 * 1024;
const STATUS_BYTES: usize = 4; // curl appends a newline and three digits.
const HELP: &str = "zipci runs [--before ID] [--config FILE] [--json]
zipci logs ID [--job NAME] [--follow] [--offset N] [--config FILE] [--json]
zipci show ID [--json]
zipci results ID [--json]
zipci rerun ID [--failed | --target JOB] [--config FILE] [--json]
zipci cancel ID [--config FILE] [--json]
All accept --repo ALIAS and --config FILE (default ~/.config/zipci/client.toml).";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Client {
    server: String,
    #[serde(default)]
    repo: String,
    token_file: PathBuf,
}

fn read(path: &Path, secret: bool) -> Result<String> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    // SAFETY: geteuid has no arguments.
    ensure!(
        m.is_file() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0,
        "expected a user-owned regular file without group or public write access"
    );
    ensure!(
        !secret || matches!(m.mode() & 0o7777, 0o400 | 0o600),
        "token file must be private (mode 0400 or 0600)"
    );
    let mut text = String::new();
    file.take(4097).read_to_string(&mut text)?;
    ensure!(text.len() <= 4096, "file exceeds 4096 bytes");
    Ok(text)
}

fn origin(url: &str) -> bool {
    let Some((scheme, host)) = url.split_once("://") else {
        return false;
    };
    if let Ok(addr) = host.parse::<SocketAddr>() {
        return addr.port() != 0
            && (scheme == "https" || scheme == "http" && addr.ip().is_loopback());
    }
    if scheme == "http" {
        return host == "[::1]" || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
    }
    if scheme != "https" {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return ip.parse::<Ipv6Addr>().is_ok();
    }
    let name = match host.split_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok_and(|p| p > 0) => name,
        Some(_) => return false,
        None => host,
    };
    name.split('.').all(|part| {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

impl Client {
    fn load(config: Option<PathBuf>) -> Result<Self> {
        let path = if let Some(path) = config {
            path
        } else {
            let home = PathBuf::from(env::var_os("HOME").context("HOME is unset")?);
            ensure!(home.is_absolute(), "HOME must be absolute");
            home.join(".config/zipci/client.toml")
        };
        let text = read(&path, false).context("reading client config, use --config FILE")?;
        let mut client: Self =
            toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid client config"))?;
        client.server = client.server.trim_end_matches('/').into();
        ensure!(
            origin(&client.server),
            "server must be an HTTPS origin or literal loopback HTTP origin"
        );
        ensure!(
            client.repo.is_empty() || crate::name_ok(&client.repo),
            "invalid repository alias"
        );
        client.token_file = path
            .parent()
            .context("missing config directory")?
            .join(client.token_file);
        Ok(client)
    }

    fn request(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        ensure!(
            !self.repo.is_empty(),
            "missing repository alias in client config"
        );
        self.api(&format!("repos/{}/runs{path}", self.repo), body)
    }

    fn api(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        let text = read(&self.token_file, true).context("reading client token")?;
        let token = text.trim_end_matches(['\r', '\n']);
        ensure!(
            !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)),
            "invalid client token"
        );
        let mut curl = Command::new("curl");
        curl.args([
            "--disable",
            "--silent",
            "--globoff",
            "--no-location",
            "--noproxy",
            "*",
            "--proto",
            "=https,http",
            "--max-time",
            "15",
            "--max-filesize",
            &MAX_BODY.to_string(),
            "--header",
            "Accept: application/json",
            "--write-out",
            "\n%{http_code}",
        ]);
        let input = if let Some(data) = body {
            curl.args([
                "--header",
                "Content-Type: application/json",
                "--header",
                "X-ZipCI-Request: 1",
                "--config",
                "-",
            ]);
            // JSON-quote the compact, single-line JSON body for curl's config parser.
            // Neither the service bearer nor GitHub credentials belong in argv.
            format!(
                "header = \"Authorization: Bearer {token}\"\ndata-binary = {}\n",
                json!(data.to_string())
            )
        } else {
            curl.args(["--header", "@-"]);
            format!("Authorization: Bearer {token}\n")
        };
        let mut child = curl
            .arg(format!("{}/api/{path}", self.server))
            .stderr(Stdio::null())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting curl")?;
        let sent = child.stdin.take().unwrap().write_all(input.as_bytes());
        let mut data = Vec::new();
        let received = child
            .stdout
            .take()
            .unwrap()
            .take((MAX_BODY + STATUS_BYTES + 1) as u64)
            .read_to_end(&mut data);
        let status = child.wait()?;
        sent?;
        ensure!(
            received? <= MAX_BODY + STATUS_BYTES && status.success(),
            "ZipCI request failed or response too large"
        );
        let (body, code) = std::str::from_utf8(&data)?
            .rsplit_once('\n')
            .context("missing HTTP status")?;
        let code = code.parse::<u16>()?;
        ensure!((200..300).contains(&code), "ZipCI returned HTTP {code}");
        Ok(serde_json::from_str(body)?)
    }
}

fn unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

// serde_json escapes C0 controls. Encode C1 and bidirectional controls too,
// preserving the decoded values for programs consuming the JSON stream.
fn print_json(value: &Value) -> Result<()> {
    use std::fmt::Write as _;
    let mut line = String::new();
    for c in value.to_string().chars() {
        if unsafe_char(c) {
            write!(line, "\\u{:04x}", c as u32)?;
        } else {
            line.push(c);
        }
    }
    writeln!(std::io::stdout().lock(), "{line}")?;
    Ok(())
}

fn display(run: &Value) -> Result<()> {
    let id = run["id"].as_u64().context("missing run ID")?;
    let phase = run["phase"].as_str().context("missing phase")?;
    let sha: String = run["target"]["sha"]
        .as_str()
        .context("missing revision")?
        .chars()
        .take(12)
        .collect();
    let review = run["target"]["review"]["number"]
        .as_u64()
        .map(|n| format!("PR #{n} "))
        .unwrap_or_default();
    let title = run["title"].as_str().unwrap_or_default();
    let line = format!("{id}  {phase:<12} {sha}  {review}{title}");
    println!(
        "{}",
        line.chars()
            .filter(|&c| !unsafe_char(c))
            .collect::<String>()
            .trim_end()
    );
    Ok(())
}

fn logs(
    client: &Client,
    id: u64,
    job: &str,
    follow: bool,
    mut offset: u64,
    structured: bool,
) -> Result<()> {
    ensure!(job == "@runner" || crate::name_ok(job), "invalid job name");
    let mut first = true;
    loop {
        let page = client.request(&format!("/{id}/logs?job={job}&offset={offset}"), None)?;
        let text = page["text"].as_str().context("missing log text")?;
        let next = page["offset"].as_u64().context("missing log offset")?;
        let done = page["done"].as_bool().context("missing log status")?;
        ensure!(
            next >= offset && (next > offset || done || text.is_empty()),
            "invalid log offset"
        );
        if structured {
            if first || next != offset || done {
                print_json(&page)?;
            }
        } else {
            let safe: String = text
                .chars()
                .filter(|&c| !unsafe_char(c) || matches!(c, '\n' | '\t'))
                .collect();
            let mut out = std::io::stdout().lock();
            write!(out, "{safe}")?;
            out.flush()?;
        }
        if done || (!follow && next == offset) {
            return Ok(());
        }
        if next == offset {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        first = false;
        offset = next;
    }
}

fn run_id(text: &str) -> Result<u64> {
    let n: u64 = text.parse().context("expected a run ID")?;
    ensure!((1..=i64::MAX as u64).contains(&n), "invalid run ID");
    Ok(n)
}

pub fn run(action: &str, mut args: impl Iterator<Item = String>) -> Result<()> {
    if action == "service" {
        return service::run(args);
    }
    let mut failed = false;
    let mut repo = None;
    let (mut id, mut job, mut follow, mut offset) = (None, None, false, None);
    let (mut config, mut before, mut structured, mut help) = (None, None, false, false);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" if config.is_none() => {
                config = Some(PathBuf::from(
                    args.next().context("--config requires FILE")?,
                ))
            }
            "--repo" if repo.is_none() => {
                let name = args.next().context("--repo requires ALIAS")?;
                ensure!(crate::name_ok(&name), "invalid repository alias");
                repo = Some(name);
            }
            "--target" if action == "rerun" && job.is_none() => {
                let name = args.next().context("--target requires JOB")?;
                ensure!(crate::name_ok(&name), "invalid job name");
                job = Some(name);
            }
            "--before" if action == "runs" && before.is_none() => {
                before = Some(run_id(&args.next().context("--before requires ID")?)?)
            }
            "--job" if action == "logs" && job.is_none() => {
                job = Some(args.next().context("--job requires NAME")?)
            }
            "--offset" if action == "logs" && offset.is_none() => {
                offset = Some(args.next().context("--offset requires N")?.parse::<u64>()?)
            }
            "--follow" if action == "logs" && !follow => follow = true,
            "--failed" if action == "rerun" && !failed => failed = true,
            _ if action != "runs" && id.is_none() && !arg.starts_with('-') => {
                id = Some(run_id(&arg)?)
            }
            "--json" if !structured => structured = true,
            "--help" | "-h" => help = true,
            _ => bail!("{HELP}"),
        }
    }
    if help {
        if structured {
            println!("{}", json!({"ok":true,"usage":HELP}))
        } else {
            println!("{HELP}")
        }
        return Ok(());
    }
    ensure!(!(failed && job.is_some()), "choose --failed or --target");
    let mut client = Client::load(config)?;
    if let Some(alias) = repo {
        client.repo = alias;
    }
    if matches!(action, "show" | "results") {
        let id = id.context("expected a run ID")?;
        let suffix = if action == "results" { "/results" } else { "" };
        return print_json(&client.request(&format!("/{id}{suffix}"), None)?);
    }
    if action == "logs" {
        let id = id.context("logs requires a run ID")?;
        return logs(
            &client,
            id,
            job.as_deref().unwrap_or("@runner"),
            follow,
            offset.unwrap_or_default(),
            structured,
        );
    }
    if matches!(action, "rerun" | "cancel") {
        let id = id.context("expected a run ID")?;
        let mut body = json!({"failed":failed});
        if let Some(name) = job {
            body["target"] = json!(name);
        }
        let run = client.request(&format!("/{id}/{action}"), Some(&body))?;
        return if structured {
            print_json(&run)
        } else {
            display(&run)
        };
    }
    let page = client.request(
        &before.map(|id| format!("?before={id}")).unwrap_or_default(),
        None,
    )?;
    let runs = page["runs"].as_array().context("missing runs")?;
    if structured {
        print_json(&page)?;
    } else if runs.is_empty() {
        println!("No runs found.");
    } else {
        for run in runs {
            display(run)?;
        }
    }
    Ok(())
}
