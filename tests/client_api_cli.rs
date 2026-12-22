use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    process::Command,
    thread,
};

fn client(server: &str) -> anyhow::Result<(tempfile::TempDir, Command)> {
    let home = tempfile::tempdir()?;
    let dir = home.path().join(".config/zipci");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("token"), "client-token\n")?;
    fs::set_permissions(dir.join("token"), fs::Permissions::from_mode(0o600))?;
    fs::write(
        dir.join("client.toml"),
        format!("server='{server}'\nrepo='demo'\ntoken_file='token'"),
    )?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zipci"));
    cmd.env("HOME", home.path());
    Ok((home, cmd))
}

fn get(args: &[&str], pages: Vec<(&str, &str)>) -> anyhow::Result<String> {
    requests(args, pages, None)
}

fn requests(
    args: &[&str],
    pages: Vec<(&str, &str)>,
    post: Option<&'static str>,
) -> anyhow::Result<String> {
    let out = invoke(args, pages, post)?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn invoke(
    args: &[&str],
    pages: Vec<(&str, &str)>,
    post: Option<&'static str>,
) -> anyhow::Result<std::process::Output> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let (_home, mut cmd) = client(&format!("http://{}/", listener.local_addr()?))?;
    let repo = if args.windows(2).any(|p| p == ["--repo", "other"]) {
        "other"
    } else {
        "demo"
    };
    let pages: Vec<_> = pages
        .into_iter()
        .map(|(path, body)| (path.to_owned(), body.to_owned()))
        .collect();
    let server = thread::spawn(move || {
        for (path, body) in pages {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
            }
            let method = if post.is_some() { "POST" } else { "GET" };
            assert!(headers.starts_with(&format!(
                "{method} /api/repos/{repo}/runs{path} HTTP/1.1\r\n"
            )));
            if let Some(payload) = post {
                assert!(headers.contains("\r\nContent-Type: application/json\r\n"));
                assert!(headers.contains("\r\nX-ZipCI-Request: 1\r\n"));
                assert!(headers.contains(&format!("\r\nContent-Length: {}\r\n", payload.len())));
                let mut data = vec![0; payload.len()];
                reader.read_exact(&mut data).unwrap();
                assert_eq!(data, payload.as_bytes());
            }
            assert!(headers.contains("\r\nAuthorization: Bearer client-token\r\n"));
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let out = cmd.args(args).output()?;
    server.join().unwrap();
    Ok(out)
}

#[test]
fn wait_prints_one_snapshot_and_distinguishes_ci_outcomes() -> anyhow::Result<()> {
    let active = r#"{"id":7,"phase":"running"}"#;
    let success = r#"{"id":7,"phase":"success","status_pending":true}"#;
    let text = get(
        &["client", "wait", "7", "--timeout", "8", "--json"],
        vec![("/7", active), ("/7", success)],
    )?;
    assert_eq!(text.trim(), success);
    for (response, code) in [
        (r#"{"id":7,"phase":"failure"}"#, 2),
        (r#"{"id":7,"phase":"error"}"#, 2),
        (r#"{"id":7,"phase":"stale"}"#, 2),
        (r#"{"id":7,"phase":"cancelled"}"#, 2),
        (r#"{"id":7,"phase":"cancelling"}"#, 124),
        (r#"{"id":7,"phase":"unknown"}"#, 1),
        (r#"{"id":8,"phase":"success"}"#, 1),
    ] {
        let out = invoke(
            &["wait", "7", "--timeout", "1", "--json"],
            vec![("/7", response)],
            None,
        )?;
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let result: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        match code {
            1 => assert_eq!(result["ok"], false),
            2 => assert_eq!(String::from_utf8(out.stdout)?.trim(), response),
            _ => {
                assert_eq!(result["timed_out"], true);
                assert_eq!(result["phase"], "cancelling");
            }
        }
    }
    Ok(())
}

#[test]
fn wait_deadline_also_limits_a_stalled_first_status_request() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let (_home, mut cmd) = client(&format!("http://{}", listener.local_addr()?))?;
    // Measure the stalled connection, excluding process startup on busy hosts.
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let began = std::time::Instant::now();
        stream.read_to_end(&mut Vec::new()).unwrap();
        began.elapsed()
    });
    let out = cmd
        .args(["wait", "1", "--json", "--timeout", "1"])
        .output()?;
    assert_eq!(out.status.code(), Some(124), "{out:?}");
    let elapsed = server.join().unwrap();
    assert!(
        (800..1500).contains(&elapsed.as_millis()),
        "elapsed {elapsed:?}"
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(result["id"], 1);
    assert_eq!(result["timed_out"], true);
    assert!(result.get("phase").is_none());
    Ok(())
}

#[test]
fn lists_runs_and_paginates_in_json() -> anyhow::Result<()> {
    let body = r#"{"runs":[{"id":418,"phase":"running","target":{"sha":"abcdef123456789","review":{"number":4}},"title":"hello\n\u001bworld"}]}"#;
    let text = get(&["runs"], vec![("", body)])?;
    assert_eq!(text, "418  running      abcdef123456  PR #4 helloworld\n");
    let json = get(
        &["client", "runs", "--before", "418", "--json"],
        vec![("?before=418", r#"{"runs":[]}"#)],
    )?;
    assert_eq!(json.trim(), r#"{"runs":[]}"#);
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let matching = get(
        &["runs", "--sha", sha, "--before", "9", "--json"],
        vec![(
            "?before=9&sha=0123456789abcdef0123456789abcdef01234567",
            r#"{"runs":[{"id":7,"target":{"sha":"0123456789abcdef0123456789abcdef01234567"}}]}"#,
        )],
    )?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&matching)?["runs"][0]["id"],
        7
    );
    Ok(())
}

#[test]
fn rejects_unsafe_servers_and_unprotected_tokens_before_connecting() -> anyhow::Result<()> {
    for server in [
        "http://localhost",
        "http://ci.example.org",
        "http://127.0.0.1@ci.example.org",
        "http://[::2]:1234",
        "https://ci.example.org/?url",
        "https://user:password@ci.example.org",
        "file:///tmp/localhost",
    ] {
        let (home, mut cmd) = client(server)?;
        let out = cmd.env("PATH", home.path()).arg("runs").output()?;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("HTTPS origin"));
    }
    let (home, mut cmd) = client("https://ci.example.org:443")?;
    let token = home.path().join(".config/zipci/token");
    cmd.env("PATH", home.path()).arg("runs");
    fs::set_permissions(&token, fs::Permissions::from_mode(0o644))?;
    assert!(String::from_utf8(cmd.output()?.stderr)?.contains("token file must be private"));
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600))?;
    fs::write(&token, "secret\r\nX-header: injected")?;
    let out = String::from_utf8(cmd.output()?.stderr)?;
    assert!(out.contains("invalid client token") && !out.contains("secret"));
    let dest = token.with_extension("other");
    fs::rename(&token, &dest)?;
    std::os::unix::fs::symlink(dest, token)?;
    assert!(String::from_utf8(cmd.output()?.stderr)?.contains("reading client token"));
    Ok(())
}

#[test]
fn curl_receives_credentials_only_on_stdin_and_never_relays_redirect_bodies() -> anyhow::Result<()>
{
    let (home, mut cmd) = client("https://ci.example.org")?;
    let curl = home.path().join("curl");
    fs::write(
        &curl,
        r#"#!/bin/sh
set -eu
[ "$1" = "--disable" ]
case "$*" in *client-token*|*--location*) exit 7 ;; esac
IFS= read -r header
[ "$header" = "Authorization: Bearer client-token" ]
printf 'private response content\n302'
"#,
    )?;
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o700))?;
    let out = cmd
        .env("PATH", home.path())
        .env_remove("HOME")
        .args(["runs", "--config"])
        .arg(home.path().join(".config/zipci/client.toml"))
        .output()?;
    assert!(!out.status.success() && out.stdout.is_empty());
    let error = String::from_utf8(out.stderr)?;
    assert!(
        error.contains("HTTP 302") && !error.contains("private") && !error.contains("client-token")
    );
    let out = cmd.arg("--json").output()?;
    let error: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(error["http_status"], 302);
    assert!(!out.status.success() && error["ok"] == false);
    assert!(!error.to_string().contains("private") && !error.to_string().contains("client-token"));
    Ok(())
}

#[test]
fn json_safely_encodes_terminal_controls_without_losing_data() -> anyhow::Result<()> {
    let body = r#"{"runs":[{"title":"headline\u009b\u202e"}]}"#;
    let text = get(&["runs", "--json"], vec![("", body)])?;
    assert_eq!(text.trim(), body);
    Ok(())
}

#[test]
fn follows_job_logs_through_idle_pages_and_sanitizes_text() -> anyhow::Result<()> {
    let text = get(
        &["logs", "418", "--job", "django", "--follow"],
        vec![
            (
                "/418/logs?job=django&offset=0",
                r#"{"text":"first\n","offset":19,"done":false}"#,
            ),
            (
                "/418/logs?job=django&offset=19",
                r#"{"text":"","offset":19,"done":false}"#,
            ),
            (
                "/418/logs?job=django&offset=19",
                r#"{"text":"\tsecond\r\u001b\u009b\u202e\n","offset":32,"done":true}"#,
            ),
        ],
    )?;
    assert_eq!(text, "first\n\tsecond\n");
    Ok(())
}

#[test]
fn resumes_default_runner_logs_and_stops_when_caught_up() -> anyhow::Result<()> {
    let text = get(
        &["client", "logs", "418", "--offset", "13", "--json"],
        vec![
            (
                "/418/logs?job=@runner&offset=13",
                r#"{"text":"next","offset":31,"done":false}"#,
            ),
            (
                "/418/logs?job=@runner&offset=31",
                r#"{"text":"","offset":31,"done":false}"#,
            ),
        ],
    )?;
    let page: serde_json::Value = serde_json::from_str(&text)?;
    assert_eq!(page["offset"], 31);
    assert_eq!(page["text"], "next");
    assert_eq!(page["done"], false);
    Ok(())
}

#[test]
fn reads_exactly_one_log_page_and_preserves_the_resume_cursor() -> anyhow::Result<()> {
    let text = get(
        &[
            "logs", "418", "--page", "--json", "--job", "test", "--offset", "9",
        ],
        vec![(
            "/418/logs?job=test&offset=9",
            r#"{"text":"more","offset":75,"done":false}"#,
        )],
    )?;
    let page: serde_json::Value = serde_json::from_str(&text)?;
    assert_eq!(page["offset"], 75);
    assert_eq!(page["done"], false);
    assert_eq!(page["text"], "more");
    for args in [
        ["--follow", "--page"],
        ["--page", "--follow"],
        ["--page", "--page"],
    ] {
        let (home, mut cmd) = client("https://ci.example.org")?;
        let out = cmd
            .env("PATH", home.path())
            .args(["logs", "418"])
            .args(args)
            .output()?;
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("starting curl"));
    }
    Ok(())
}

#[test]
fn rejects_bad_log_requests_without_sending_credentials() -> anyhow::Result<()> {
    let (home, mut cmd) = client("https://ci.example.org")?;
    let out = cmd
        .env("PATH", home.path())
        .args(["logs", "418", "--job", "a&offset=123"])
        .output()?;
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stderr)?.contains("invalid job name"));
    Ok(())
}

#[test]
fn controls_the_configured_branch_and_reports_job_status() -> anyhow::Result<()> {
    let queued =
        r#"{"id":7,"phase":"queued","target":{"sha":"0123456789abcdef0123456789abcdef01234567"}}"#;
    assert_eq!(
        requests(&["start", "--json"], vec![("", queued)], Some("{}"))?.trim(),
        queued
    );
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let partial = r#"{"id":8,"job":"unit","phase":"queued","target":{"sha":"0123456789abcdef0123456789abcdef01234567"}}"#;
    let started = requests(
        &[
            "client", "start", "--target", "unit", "--sha", sha, "--repo", "other", "--json",
        ],
        vec![("", partial)],
        Some(r#"{"sha":"0123456789abcdef0123456789abcdef01234567","target":"unit"}"#),
    )?;
    assert_eq!(started.trim(), partial);
    for wrong in [
        queued.to_owned(),
        partial.replace(sha, &"a".repeat(40)),
        partial.replace("unit", "other"),
        partial.replace(r#""id":8"#, r#""id":0"#),
    ] {
        let out = invoke(
            &["start", "--sha", sha, "--target", "unit", "--json"],
            vec![("", &wrong)],
            Some(r#"{"sha":"0123456789abcdef0123456789abcdef01234567","target":"unit"}"#),
        )?;
        let error: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(error["error"].as_str().unwrap().contains("check runs"));
    }
    let detail = r#"{"id":7,"jobs":[{"name":"unit","status":"failed"}],"phase":"failure","target":{"sha":"abc"}}"#;
    let status = get(&["status", "7", "--json"], vec![("/7", detail)])?;
    assert_eq!(status.trim(), detail);
    let text = get(&["client", "status", "7"], vec![("/7", detail)])?;
    assert!(text.contains("failure") && text.contains("failed       unit"));
    let stopped = r#"{"id":7,"phase":"cancelling"}"#;
    assert_eq!(
        requests(
            &["stop", "7", "--json"],
            vec![("/7/cancel", stopped)],
            Some(r#"{"failed":false}"#)
        )?
        .trim(),
        stopped
    );
    Ok(())
}

#[test]
fn rejects_invalid_controls_as_json_before_sending_credentials() -> anyhow::Result<()> {
    for args in [
        &["start", "42"][..],
        &["start", "--sha", "HEAD"],
        &["start", "--target", "-bad"],
        &["start", "--config"],
        &["start", "--failed"],
        &["status"],
        &["wait", "1", "--timeout", "0"],
        &["wait", "1", "--timeout", "86401"],
        &["status", "1", "--timeout", "30"],
        &["stop", "0"],
        &["stop", "7", "--target", "unit"],
    ] {
        let (home, mut cmd) = client("https://ci.example.org")?;
        let out = cmd
            .env("PATH", home.path())
            .args(args)
            .arg("--json")
            .output()?;
        let error: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert!(!out.status.success() && error["ok"] == false, "{args:?}");
        assert!(!error.to_string().contains("starting curl"));
    }
    Ok(())
}

#[test]
fn posts_rerun_and_cancel_with_the_requested_scope() -> anyhow::Result<()> {
    let next = r#"{"id":419,"phase":"queued","target":{"sha":"abc"},"rerun_of":418}"#;
    let text = requests(
        &["rerun", "418", "--failed"],
        vec![("/418/rerun", next)],
        Some(r#"{"failed":true}"#),
    )?;
    assert_eq!(text, "419  queued       abc\n");
    let full = requests(
        &["client", "rerun", "418", "--json"],
        vec![("/418/rerun", next)],
        Some(r#"{"failed":false}"#),
    )?;
    let run: serde_json::Value = serde_json::from_str(&full)?;
    assert_eq!(run["id"], 419);
    assert_eq!(run["rerun_of"], 418);
    let cancel = requests(
        &["cancel", "418", "--json"],
        vec![("/418/cancel", r#"{"id":418,"phase":"cancelling"}"#)],
        Some(r#"{"failed":false}"#),
    )?;
    let run: serde_json::Value = serde_json::from_str(&cancel)?;
    assert_eq!(run["phase"], "cancelling");
    Ok(())
}

#[test]
fn rejects_missing_ids_and_mismatched_action_flags() -> anyhow::Result<()> {
    for args in [
        &["runs", "--sha", "main"][..],
        &["runs", "--sha", "abc&before=4"],
        &["cancel", "418", "--failed"],
        &["rerun", "--failed"],
        &["rerun", "418", "--follow"],
        &["rerun", "418", "--failed", "--target", "unit"],
        &["runs", "--repo", "../other"],
        &["cancel", "418", "--target", "unit"],
        &["show", "418", "--target", "unit"],
        &["cancel", "0"],
        &["server", "cancel", "418"],
    ] {
        let (home, mut cmd) = client("https://ci.example.org")?;
        let out = cmd.env("PATH", home.path()).args(args).output()?;
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("starting curl"));
    }
    Ok(())
}

#[test]
fn selects_a_repository_inspects_jobs_and_retries_a_target() -> anyhow::Result<()> {
    let details = r#"{"id":7,"jobs":[{"name":"unit","status":"failed"}]}"#;
    assert_eq!(
        get(
            &["show", "7", "--repo", "other", "--json"],
            vec![("/7", details)]
        )?
        .trim(),
        details
    );
    let results = r#"{"tests":{"failed":1}}"#;
    assert_eq!(
        get(&["client", "results", "7"], vec![("/7/results", results)])?.trim(),
        results
    );
    let queued = r#"{"id":8,"job":"unit","rerun_of":7}"#;
    assert_eq!(
        requests(
            &[
                "rerun", "7", "--repo", "other", "--target", "unit", "--json"
            ],
            vec![("/7/rerun", queued)],
            Some(r#"{"failed":false,"target":"unit"}"#)
        )?
        .trim(),
        queued
    );
    Ok(())
}

#[test]
fn json_help_and_errors_are_machine_readable_before_setup() -> anyhow::Result<()> {
    let (home, mut cmd) = client("https://ci.example.org")?;
    let out = cmd
        .env("PATH", home.path())
        .args(["service", "--help", "--json"])
        .output()?;
    let value: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert!(out.status.success() && value["usage"].as_str().unwrap().contains("--digest"));
    let (_, mut cmd) = client("https://ci.example.org")?;
    let out = cmd.args(["runs", "--repo", "..", "--json"]).output()?;
    let value: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert!(!out.status.success() && value["ok"] == false && value["error"].is_string());
    Ok(())
}

#[test]
fn rejects_options_in_place_of_missing_values_before_sending_a_write() -> anyhow::Result<()> {
    for flags in [
        &["service", "approve", "--alias", "--json"][..],
        &["artifact", "7", "--path", "job/file", "--output", "--json"],
        &["rerun", "7", "--repo", "--json"],
        &["deploy", "request", "7", "--environment", "--json"],
    ] {
        let (home, mut cmd) = client("https://ci.example.org")?;
        let out = cmd.env("PATH", home.path()).args(flags).output()?;
        assert!(!out.status.success());
        assert!(String::from_utf8(out.stderr)?.contains("requires"));
    }
    Ok(())
}

#[test]
fn reads_large_result_sets() -> anyhow::Result<()> {
    let report = format!(r#"{{"cases":["{}"]}}"#, "x".repeat(2 * 1024 * 1024));
    let received = get(&["results", "1"], vec![("/1/results", &report)])?;
    assert!(received.len() > 2 * 1024 * 1024);
    Ok(())
}

#[test]
fn inspects_and_waits_for_large_job_graphs() -> anyhow::Result<()> {
    let names = (0..512)
        .map(|i| format!("compile_{i:04}"))
        .collect::<Vec<_>>();
    let jobs = (0..512)
        .map(|i| {
            serde_json::json!({
                "name":format!("test_{i:04}"), "needs":names, "status":"passed"
            })
        })
        .collect::<Vec<_>>();
    let detail = serde_json::json!({"id":8, "phase":"success", "jobs":jobs}).to_string();
    assert!(detail.len() > 2 * 1024 * 1024);
    for action in ["status", "wait"] {
        let result = get(&[action, "8", "--json"], vec![("/8", &detail)])?;
        assert_eq!(result.trim(), detail);
    }
    Ok(())
}

#[test]
fn discovers_run_controls_offline_from_root_client_and_command_help() -> anyhow::Result<()> {
    for prefix in [vec![], vec!["client"], vec!["wait"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_zipci"))
            .env_clear()
            .args(prefix)
            .args(["--help", "--json"])
            .output()?;
        assert!(out.status.success());
        let help: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        let api = &help["run_control"];
        for action in ["start", "stop", "rerun", "cancel"] {
            assert_eq!(api["commands"][action]["access"], "write");
        }
        for action in ["status", "logs", "wait", "results", "artifact"] {
            assert_eq!(api["commands"][action]["access"], "read");
            assert_eq!(api["commands"][action]["required_args"][0], "ID");
        }
        assert_eq!(api["wait"]["exit_codes"]["timeout"], 124);
        assert_eq!(api["logs"]["cursor"], "offset");
        assert!(help["usage"].as_str().unwrap().contains("--page"));
    }
    Ok(())
}
