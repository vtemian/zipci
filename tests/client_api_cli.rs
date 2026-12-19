use std::{
    fs,
    io::{BufRead, BufReader, Write},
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

fn get(args: &[&str], pages: Vec<(&'static str, &'static str)>) -> anyhow::Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let (_home, mut cmd) = client(&format!("http://{}/", listener.local_addr()?))?;
    let server = thread::spawn(move || {
        for (path, body) in pages {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
            }
            assert!(headers.starts_with(&format!("GET /api/repos/demo/runs{path} HTTP/1.1\r\n")));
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
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    server.join().unwrap();
    Ok(String::from_utf8(out.stdout)?)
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
    Ok(())
}
