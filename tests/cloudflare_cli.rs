use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Output};

const CONFIG: &str = r#"
listen = "127.0.0.1:18744"
public_url = "https://ci.example.org"
dispatch = false
[repos]
demo = "/private/repo.toml"
[github]
client_id = "private-client"
secret_file = "/private/secret"
[[github.users]]
id = 42
read = ["demo"]
"#;

fn plan(cfg: &str, args: &[&str]) -> Output {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(cfg.as_bytes()).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zipci"))
        .args(["server", "cloudflare", "plan", "--config"])
        .arg(file.path())
        .args(args)
        .output()
        .unwrap();
    for stream in [&result.stdout, &result.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("private"));
    }
    result
}

#[test]
fn plans_remote_and_local_tunnels_with_dashboard_only_access() {
    let aud = "a".repeat(64);
    let id = "550e8400-e29b-41d4-a716-446655440000";
    let upper = id.to_ascii_uppercase();
    let args = [
        "--tunnel",
        &upper,
        "--access-team",
        "my-team",
        "--access-aud",
        &aud,
        "--public-app",
        "app.example.org=[::1]:8000",
        "--json",
    ];
    let result = plan(CONFIG, &args);
    assert!(result.status.success(), "{:?}", result.stderr);
    let data: Value = serde_json::from_slice(&result.stdout).unwrap();
    let ingress = json!([
        {"hostname":"ci.example.org","service":"http://127.0.0.1:18744",
          "originRequest":{"access":{"teamName":"my-team","audTag":[aud],"required":true}}},
        {"hostname":"app.example.org","service":"http://[::1]:8000"},
        {"service":"http_status:404"}
    ]);
    assert_eq!(data["config"], json!({"ingress":ingress}));
    assert_eq!(
        data["oauth_callback"],
        "https://ci.example.org/auth/github/callback"
    );
    assert_eq!(data["dns"].as_array().unwrap().len(), 2);
    assert_eq!(
        data["dns"][0],
        json!({"type":"CNAME", "name":"app.example.org",
        "content":format!("{id}.cfargotunnel.com"), "proxied":true})
    );
    let local = plan(CONFIG, &args[..args.len() - 1]);
    let yaml: Value = serde_yaml_ng::from_slice(&local.stdout).unwrap();
    assert_eq!(yaml["ingress"], ingress);
    assert_eq!(
        yaml["credentials-file"],
        format!("/etc/cloudflared/{id}.json")
    );
    assert_eq!(yaml["tunnel"], id);
    let minimal = plan(CONFIG, &[]);
    let yaml: Value = serde_yaml_ng::from_slice(&minimal.stdout).unwrap();
    assert_eq!(
        yaml,
        json!({"ingress":[{"hostname":"ci.example.org",
        "service":"http://127.0.0.1:18744"},{"service":"http_status:404"}]})
    );
}

#[test]
fn reports_invalid_origins_and_cloudflared_diagnostics() {
    use std::os::unix::fs::PermissionsExt;
    let out = plan(CONFIG, &["--public-app", "app.example.org=0.0.0.0:80"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid --public-app"));
    let dir = tempfile::tempdir().unwrap();
    let validator = dir.path().join("cloudflared");
    let config = dir.path().join("viewer.toml");
    std::fs::write(&config, CONFIG).unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(
        &validator,
        "#!/bin/sh\necho 'invalid ingress rule' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&validator, std::fs::Permissions::from_mode(0o700)).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zipci"))
        .env("PATH", dir.path())
        .args(["server", "cloudflare", "plan", "--validate", "--config"])
        .arg(config)
        .output()
        .unwrap();
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("invalid ingress rule"));
}

#[test]
fn rejects_ambiguous_routes_and_incomplete_access() {
    for args in [
        &["--access-team", "org"][..],
        &["--access-aud", &"1".repeat(64)],
        &["--access-team", "org", "--access-aud", "short"],
        &[
            "--access-team",
            "other.org",
            "--access-aud",
            &"a".repeat(64),
        ],
        &["--tunnel", "../new"],
        &["--public-app", "ci.example.org=127.0.0.1:80"],
        &["--public-app", "*.example.org=127.0.0.1:80"],
        &["--public-app", "app.example.org=127.0.0.1:18744"],
        &["--public-app", "app.example.org=0.0.0.0:80"],
        &["--public-app", "app.example.org=[::1%1]:80"],
    ] {
        let out = plan(CONFIG, args);
        assert!(!out.status.success() && out.stdout.is_empty(), "{args:?}");
    }
    for (from, to) in [
        ("false", "true"),
        ("18744", "0"),
        ("127.0.0.1", "0.0.0.0"),
        ("https://", "http://"),
        ("ci.example.org", "ci.example.org/path"),
        ("read =", "write ="),
    ] {
        assert!(!plan(&CONFIG.replace(from, to), &[]).status.success());
    }
}
