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
    time::{Duration, Instant},
};

mod service;
mod wait;
pub use wait::WaitExit;

const MAX_BODY: usize = 2 * 1024 * 1024;
const STATUS_BYTES: usize = 4; // curl appends a newline and three digits.
const HELP: &str = "zipci runs [--sha SHA] [--before ID] [--config FILE] [--json]
zipci start [--sha SHA] [--target JOB] [--config FILE] [--json]
zipci status ID [--config FILE] [--json]
zipci wait ID [--timeout SECONDS] [--config FILE] [--json]
zipci stop ID [--config FILE] [--json]
zipci logs ID [--job NAME] [--follow | --page] [--offset N] [--config FILE] [--json]
zipci show ID [--json]
zipci results ID [--json]
zipci artifact ID --path JOB/FILE --output NEW_FILE [--json]
zipci rerun ID [--failed | --target JOB] [--config FILE] [--json]
zipci cancel ID [--config FILE] [--json]
zipci deploy list [--before ID]
zipci deploy request RUN_ID --environment NAME
zipci deploy <approve|reject|rollback|confirm-applied|confirm-unchanged> DEPLOYMENT_ID
Deployment commands return JSON. Review the current state and authorization before any write.
Start uses the configured branch tip. Use --sha to require an exact commit.
Stop requests cancellation. Check status until the run is terminal.
Wait defaults to 300 seconds. Exit 0 for success, 2 for other terminal phases,
124 on timeout or 1 for command errors. A timeout leaves the run alone.
All accept --repo ALIAS and --config FILE (default ~/.config/zipci/client.toml).";

const READ: &[&str] = &[
    "runs", "status", "wait", "show", "logs", "results", "artifact",
];
const WRITE: &[&str] = &["start", "stop", "cancel", "rerun"];

pub fn supports(action: &str) -> bool {
    matches!(action, "service" | "deploy") || READ.contains(&action) || WRITE.contains(&action)
}

pub fn help_json(usage: &str) -> Result<()> {
    let mut commands = json!({});
    for &name in READ.iter().chain(WRITE) {
        let flags: &[&str] = match name {
            "runs" => &["--sha", "--before"],
            "start" => &["--sha", "--target"],
            "wait" => &["--timeout"],
            "logs" => &["--job", "--offset", "--page", "--follow"],
            "rerun" => &["--failed", "--target"],
            "artifact" => &["--path", "--output"],
            _ => &[],
        };
        let required: &[&str] = match name {
            "runs" | "start" => &[],
            "artifact" => &["ID", "--path", "JOB/FILE", "--output", "NEW_FILE"],
            _ => &["ID"],
        };
        commands[name] = json!({
            "access": if WRITE.contains(&name) { "write" } else { "read" },
            "required_args": required, "flags": flags,
        });
    }
    print_json(&json!({
        "ok": true, "usage": usage,
        "run_control": {
            "commands": commands,
            "common_flags": ["--config", "--repo", "--json"],
            "exclusive_flags": [["--follow","--page"], ["--target","--failed"]],
            "active_phases": ["queued", "running", "cancelling"],
            "terminal_phases": ["success", "failure", "error", "cancelled", "stale"],
            "wait": {"default_seconds":300, "exit_codes":{
                "success":0, "command_error":1, "unsuccessful":WaitExit::Unsuccessful.code(),
                "timeout":WaitExit::Timeout.code()
            }},
            "logs": {"format":"jsonl", "cursor":"offset", "single_page":"--page"}
        }
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Client {
    server: String,
    #[serde(default)]
    repo: String,
    token_file: PathBuf,
    #[serde(skip)]
    deadline: Option<Instant>,
}

#[derive(Debug)]
struct HttpFailure {
    code: u16,
    hint: &'static str,
}

impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ZipCI returned HTTP {}, {}", self.code, self.hint)
    }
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
        // Reports expand JUnit cases. Run details can contain up to 262,144
        // job dependencies, including the same name across hundreds of shards.
        let detail = path
            .rsplit_once("/runs/")
            .is_some_and(|(_, id)| id.parse::<u64>().is_ok());
        let limit = if detail || path.ends_with("/results") {
            32 * 1024 * 1024
        } else {
            MAX_BODY
        };
        let bytes = self.transfer(path, body, limit, "application/json")?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn artifact(&self, id: u64, name: &str, output: &Path) -> Result<()> {
        ensure!(!self.repo.is_empty(), "missing repository alias");
        ensure!(
            crate::wire::path_ok(name)
                && name
                    .split_once('/')
                    .is_some_and(|(job, _)| crate::name_ok(job)),
            "expected JOB/FILE"
        );
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("path", name)
            .finish();
        let path = format!("repos/{}/runs/{id}/artifacts?{query}", self.repo);
        let bytes = self.transfer(
            &path,
            None,
            crate::results::MAX_DOWNLOAD as usize,
            "application/octet-stream",
        )?;
        let mut file =
            tempfile::NamedTempFile::new_in(output.parent().context("missing output directory")?)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(output)
            .context("cannot publish artifact to new output file")?;
        print_json(&json!({"id":id,"path":name,"bytes":bytes.len()}))
    }

    fn transfer(
        &self,
        path: &str,
        body: Option<&Value>,
        limit: usize,
        accept: &str,
    ) -> Result<Vec<u8>> {
        let text = read(&self.token_file, true).context("reading client token")?;
        let token = text.trim_end_matches(['\r', '\n']);
        ensure!(
            !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)),
            "invalid client token"
        );
        let starting = path.ends_with("/runs") && body.is_some();
        // Preview and approval may inspect six workflows over sequential API calls.
        // Manual starts can refresh an installation token and verify Git and API access.
        let timeout = Duration::from_secs(if path.starts_with("setup") {
            150
        } else if starting {
            75
        } else {
            15
        });
        let remaining = self
            .deadline
            .map(|d| d.saturating_duration_since(Instant::now()));
        let budget = remaining.unwrap_or(timeout).min(timeout);
        // Curl treats a zero timeout as unlimited.
        let seconds = format!("{:.3}", budget.as_secs_f64().max(0.001));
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
            &seconds,
            "--max-filesize",
            &limit.to_string(),
            "--header",
            &format!("Accept: {accept}"),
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
            .take((limit + STATUS_BYTES + 1) as u64)
            .read_to_end(&mut data);
        let status = child.wait()?;
        if status.code() == Some(28) && remaining.is_some_and(|time| time <= timeout) {
            return Err(WaitExit::Timeout.into());
        }
        sent?;
        ensure!(
            received? <= limit + STATUS_BYTES && status.success(),
            "ZipCI request failed or response too large, check current state before repeating a write"
        );
        let end = data
            .len()
            .checked_sub(STATUS_BYTES)
            .context("missing HTTP status")?;
        ensure!(data[end] == b'\n', "missing HTTP status");
        let code = std::str::from_utf8(&data[end + 1..])?.parse::<u16>()?;
        if !(200..300).contains(&code) {
            let hint = match (code, path) {
                (401, _) => "check the service token",
                (403, _) => "check service permissions",
                (409, _) if starting => "expected SHA differs from the configured branch tip",
                (409, "setup/approve") => {
                    "check registered repositories, key uniqueness and a fresh preview"
                }
                (409, "setup") => "check service status before connecting again",
                (422, "setup/preview") => {
                    "check the native pipeline or migrate unsupported workflows"
                }
                (502, _) => "check the GitHub credential, repository access and connectivity",
                (503, _) if starting => "check the repository dispatcher and queue before retrying",
                _ => "inspect service state before retrying",
            };
            return Err(anyhow::Error::msg(HttpFailure { code, hint }));
        }
        data.truncate(end);
        Ok(data)
    }
}

pub(crate) fn unsafe_char(c: char) -> bool {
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

#[derive(PartialEq)]
enum LogMode {
    Snapshot,
    Page,
    Follow,
}

fn logs(
    client: &Client,
    id: u64,
    job: &str,
    mode: LogMode,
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
        if done || mode == LogMode::Page || (mode == LogMode::Snapshot && next == offset) {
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

fn display_detail(run: &Value, structured: bool) -> Result<()> {
    if structured {
        return print_json(run);
    }
    display(run)?;
    if let Some(stage) = run["failure_stage"].as_str() {
        println!(
            "  Failure during {}",
            stage
                .chars()
                .filter(|&c| !unsafe_char(c))
                .collect::<String>()
        );
    }
    for job in run["jobs"].as_array().context("missing jobs")? {
        let name = job["name"].as_str().context("missing job name")?;
        let status = job["status"].as_str().context("missing job status")?;
        ensure!(
            crate::name_ok(name) && crate::name_ok(status),
            "invalid job detail"
        );
        println!("  {status:<12} {name}");
    }
    Ok(())
}

pub fn run(action: &str, args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<_> = args.collect();
    let structured = args.iter().any(|a| a == "--json");
    if structured && args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        return match action {
            "service" => print_json(&json!({"ok":true,"usage":service::HELP})),
            _ => help_json(HELP),
        };
    }
    let result = execute(action, args.into_iter());
    if let Err(error) = &result {
        if structured && !error.is::<WaitExit>() {
            let mut reply = json!({"ok":false, "error":format!("{error:#}")});
            if let Some(http) = error.downcast_ref::<HttpFailure>() {
                reply["http_status"] = http.code.into();
            }
            print_json(&reply)?;
        }
    }
    result
}

fn execute(action: &str, mut args: impl Iterator<Item = String>) -> Result<()> {
    if action == "service" {
        return service::run(args);
    }
    let mut environment = None;
    let deploy = if action == "deploy" {
        match args.next().as_deref() {
            Some("--help" | "-h") => {
                println!("{HELP}");
                return Ok(());
            }
            Some(
                name @ ("list" | "request" | "approve" | "reject" | "rollback" | "confirm-applied"
                | "confirm-unchanged"),
            ) => Some(name.to_string()),
            _ => bail!("{HELP}"),
        }
    } else {
        None
    };
    let action = if action == "stop" { "cancel" } else { action };
    let list = action == "runs" || deploy.as_deref() == Some("list");
    let mut failed = false;
    let mut sha = None;
    let mut timeout = None;
    let mut repo = None;
    let (mut path, mut output) = (None, None);
    let (mut id, mut job, mut mode, mut offset) = (None, None, LogMode::Snapshot, None);
    let (mut config, mut before, mut structured, mut help) = (None, None, false, false);
    while let Some(arg) = args.next() {
        let mut next = || args.next().filter(|v| !v.starts_with('-') && !v.is_empty());
        match arg.as_str() {
            "--config" if config.is_none() => {
                config = Some(PathBuf::from(next().context("--config requires FILE")?))
            }
            "--repo" if repo.is_none() => {
                let name = next().context("--repo requires ALIAS")?;
                ensure!(crate::name_ok(&name), "invalid repository alias");
                repo = Some(name);
            }
            "--path" if action == "artifact" && path.is_none() => {
                path = Some(next().context("--path requires JOB/FILE")?)
            }
            "--output" if action == "artifact" && output.is_none() => {
                output = Some(PathBuf::from(next().context("--output requires NEW_FILE")?))
            }
            "--target" if matches!(action, "start" | "rerun") && job.is_none() => {
                let name = next().context("--target requires JOB")?;
                ensure!(crate::name_ok(&name), "invalid job name");
                job = Some(name);
            }
            "--environment" if deploy.as_deref() == Some("request") && environment.is_none() => {
                let name = next().context("--environment requires NAME")?;
                ensure!(crate::name_ok(&name), "invalid environment name");
                environment = Some(name);
            }
            "--sha" if matches!(action, "start" | "runs") && sha.is_none() => {
                let revision = next().context("--sha requires SHA")?;
                ensure!(
                    crate::github::valid_sha(&revision),
                    "expected a full lowercase commit SHA"
                );
                sha = Some(revision);
            }
            "--timeout" if action == "wait" && timeout.is_none() => {
                let seconds = next()
                    .context("--timeout requires SECONDS")?
                    .parse::<u64>()?;
                ensure!(
                    (1..=86400).contains(&seconds),
                    "expected --timeout 1 to 86400 seconds"
                );
                timeout = Some(seconds);
            }
            "--before" if list && before.is_none() => {
                before = Some(run_id(&next().context("--before requires ID")?)?)
            }
            "--job" if action == "logs" && job.is_none() => {
                job = Some(next().context("--job requires NAME")?)
            }
            "--offset" if action == "logs" && offset.is_none() => {
                offset = Some(next().context("--offset requires N")?.parse::<u64>()?)
            }
            "--follow" if action == "logs" && mode == LogMode::Snapshot => mode = LogMode::Follow,
            "--page" if action == "logs" && mode == LogMode::Snapshot => mode = LogMode::Page,
            "--failed" if action == "rerun" && !failed => failed = true,
            _ if !list && action != "start" && id.is_none() && !arg.starts_with('-') => {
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
    if let Some(operation) = deploy {
        ensure!(!client.repo.is_empty(), "missing repository alias");
        let base = format!("repos/{}/deployments", client.repo);
        let result = match operation.as_str() {
            "list" => {
                let suffix = before.map(|id| format!("?before={id}")).unwrap_or_default();
                client.api(&format!("{base}{suffix}"), None)?
            }
            "request" => {
                let environment = environment.context("--environment required")?;
                let run_id = id.context("expected a run ID")?;
                client.api(
                    &base,
                    Some(&json!({"environment":environment, "run_id":run_id})),
                )?
            }
            _ => {
                let id = id.context("expected a deployment ID")?;
                client.api(&format!("{base}/{id}/{operation}"), Some(&json!({})))?
            }
        };
        return print_json(&result);
    }
    if action == "artifact" {
        return client.artifact(
            id.context("expected a run ID")?,
            &path.context("--path required")?,
            &output.context("--output required")?,
        );
    }
    if action == "wait" {
        return wait::run(
            client,
            id.context("expected a run ID")?,
            timeout.unwrap_or(300),
            structured,
        );
    }
    if action == "status" {
        let id = id.context("expected a run ID")?;
        let run = client.request(&format!("/{id}"), None)?;
        ensure!(run["id"] == id, "unexpected run ID");
        return display_detail(&run, structured);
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
            mode,
            offset.unwrap_or_default(),
            structured,
        );
    }
    if matches!(action, "start" | "rerun" | "cancel") {
        let (path, mut body) = if action == "start" {
            (String::new(), json!({}))
        } else {
            let id = id.context("expected a run ID")?;
            (format!("/{id}/{action}"), json!({"failed":failed}))
        };
        if let Some(sha) = sha {
            body["sha"] = json!(sha);
        }
        if let Some(job) = job {
            body["target"] = json!(job);
        }
        let run = client.request(&path, Some(&body))?;
        if action == "start" {
            let revision = &run["target"]["sha"];
            ensure!(
                run["id"]
                    .as_u64()
                    .is_some_and(|id| (1..=i64::MAX as u64).contains(&id))
                    && revision.as_str().is_some_and(crate::github::valid_sha)
                    && (body["sha"].is_null() || revision == &body["sha"])
                    && run["target"]["review"].is_null()
                    && run["job"] == body["target"]
                    && run["failed_only"] != true
                    && matches!(run["phase"].as_str(), Some("queued" | "running")),
                "unexpected start response, check runs before retrying"
            );
        }
        return if structured {
            print_json(&run)
        } else {
            display(&run)
        };
    }
    let mut filters = Vec::new();
    if let Some(before) = before {
        filters.push(format!("before={before}"));
    }
    if let Some(sha) = &sha {
        filters.push(format!("sha={sha}"));
    }
    let query = if filters.is_empty() {
        String::new()
    } else {
        format!("?{}", filters.join("&"))
    };
    let page = client.request(&query, None)?;
    let runs = page["runs"].as_array().context("missing runs")?;
    if let Some(sha) = sha {
        ensure!(
            runs.iter().all(|r| r["target"]["sha"] == sha),
            "service did not honor the commit filter"
        );
    }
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
