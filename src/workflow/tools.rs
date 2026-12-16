//! Lower supported setup actions to guest probes. Only allow-listed tools
//! and numeric versions enter these probes, never action code or credentials.
use super::{Fields, Mode, Row, Service, validate_env};
use anyhow::{Result, bail, ensure};

fn numeric(value: &str) -> bool {
    (1..=3).contains(&value.split('.').count())
        && value
            .split('.')
            .all(|n| !n.is_empty() && n.len() <= 3 && n.bytes().all(|c| c.is_ascii_digit()))
}

fn check(probe: &str, prefix: &str, version: &str) -> String {
    if version.is_empty() {
        return probe.into();
    }
    let expected = format!("{prefix}{version}");
    // Match complete components. Python 3.1 must never accept 3.10.
    let suffix = if version.split('.').count() < 3 {
        format!(" | '{expected}.'*")
    } else {
        String::new()
    };
    format!(
        "case \"$({probe})\" in '{expected}' | '{expected} '*{suffix}) ;; *) echo 'Expected {expected}' >&2; exit 1 ;; esac"
    )
}

pub(super) fn setup_action(
    action: &str,
    reference: &str,
    options: &Fields,
    mode: Mode,
    row: &mut Row,
    commands: &mut Vec<String>,
) -> Result<&'static str> {
    let (tool, key, probe, prefix) = match action {
        "actions/setup-node" => ("node", "node-version", "node --version", "v"),
        "actions/setup-python" => ("python", "python-version", "python --version", "Python "),
        "actions/setup-go" => ("go", "go-version", "go version", "go version go"),
        "astral-sh/setup-uv" => ("uv", "version", "uv --version", "uv "),
        "dtolnay/rust-toolchain" | "actions-rust-lang/setup-rust-toolchain" => {
            ("rust", "toolchain", "rustc --version", "rustc ")
        }
        _ => bail!("unsupported action {action:?}"),
    };
    ensure!(
        mode != Mode::Plain,
        "cannot assume installed toolchain without --baked or --environment"
    );
    for (name, value) in options {
        if name == key {
            continue;
        }
        // Cache options describe Actions' package cache. Never infer that
        // a job is deterministic or enable ZipCI result caching from them.
        let cache_hint = match (tool, name.as_str()) {
            ("node", "cache") => value == "npm",
            ("python", "cache") => value == "pip",
            ("go" | "rust", "cache") | ("uv", "enable-cache") => {
                matches!(value.as_str(), "true" | "false")
            }
            ("python" | "node" | "go" | "uv", "cache-dependency-path") => true,
            _ => false,
        };
        ensure!(
            mode == Mode::Environment && cache_hint,
            "unsupported options on {action}"
        );
        row.package_cache_review = true;
    }
    let mut version = options.get(key).map_or("", String::as_str);
    if action == "dtolnay/rust-toolchain" {
        if reference == "master" {
            ensure!(
                !version.is_empty(),
                "pin a numeric or stable Rust toolchain"
            );
        } else {
            ensure!(
                version.is_empty() || version == reference,
                "conflicting tool versions"
            );
            version = reference;
        }
    }
    if tool == "rust" && version == "stable" {
        version = "";
    } else if mode == Mode::Environment && matches!(tool, "go" | "node") {
        if let Some(prefix) = version.strip_suffix(".x") {
            ensure!(
                numeric(prefix) && prefix.split('.').count() < 3,
                "pin a numeric tool version"
            );
            version = prefix;
        }
    }
    ensure!(
        version.is_empty() || numeric(version),
        "pin a numeric tool version"
    );
    row.require(tool, version)?;
    if tool == "node" && mode == Mode::Baked {
        ensure!(
            version.split('.').count() == 3,
            "pin the full numeric Node version"
        );
        commands.push(format!("test \"$(node --version)\" = v{version}"));
    } else {
        commands.push(check(probe, prefix, version));
    }
    Ok(tool)
}

// The guest probes stand in for simple readiness commands. Do not
// silently discard a different health assertion or an unrelated Docker flag.
fn readiness_options(name: &str, value: &str) -> bool {
    let mut parts = value.split("--");
    if !parts.next().unwrap().trim().is_empty() {
        return false;
    }
    parts.all(|part| {
        let Some((flag, raw)) = part
            .trim()
            .split_once(|c: char| c == '=' || c.is_whitespace())
        else {
            return false;
        };
        let raw = raw.trim();
        let arg = ['\'', '"']
            .iter()
            .find_map(|q| raw.strip_prefix(*q)?.strip_suffix(*q))
            .unwrap_or(raw);
        match flag {
            "health-cmd" => matches!(
                (name, arg),
                (
                    "postgres",
                    "pg_isready" | "pg_isready -U postgres" | "pg_isready -U postgres -d postgres"
                ) | ("redis", "redis-cli ping")
            ),
            "health-retries" => arg.parse::<u32>().is_ok(),
            "health-interval"
            | "health-timeout"
            | "health-start-period"
            | "health-start-interval" => ["ms", "s", "m"].iter().any(|unit| {
                arg.strip_suffix(unit)
                    .is_some_and(|s| s.parse::<u32>().is_ok())
            }),
            _ => false,
        }
    })
}

pub(super) fn service_check(
    name: &str,
    service: &Service,
    mode: Mode,
    row: &mut Row,
) -> Result<String> {
    ensure!(
        mode != Mode::Plain,
        "services require --environment or a reviewed --baked snapshot"
    );
    let (port, ready, probe) = match name {
        "postgres" => (
            "5432",
            "pg_isready -h 127.0.0.1",
            "psql -h 127.0.0.1 -U postgres -d postgres -Atc 'SHOW server_version'",
        ),
        "redis" => (
            "6379",
            "redis-cli ping | grep -qx PONG",
            "redis-cli --raw INFO server | sed -n 's/^redis_version://p' | tr -d '\\r'",
        ),
        _ => bail!("unsupported service {name:?}"),
    };
    let original = if mode == Mode::Baked {
        service.image.split('@').next().unwrap()
    } else {
        &service.image
    };
    let (image, tag) = original.split_once(':').unwrap_or((original, ""));
    ensure!(image == name, "unsupported image for {name}");
    ensure!(
        service.ports.iter().all(|p| p == &format!("{port}:{port}")),
        "unsupported port mapping for {name}"
    );
    validate_env(&service.env)?;
    if let Some(options) = &service.options {
        ensure!(
            if mode == Mode::Baked {
                options
                    .split_whitespace()
                    .filter(|s| s.starts_with('-'))
                    .all(|flag| flag.starts_with("--health-"))
            } else {
                readiness_options(name, options)
            },
            "only service health checks can be replaced by snapshot readiness checks"
        );
    }
    let version = match tag {
        "" | "latest" => "",
        tag if numeric(tag) => tag,
        _ if mode == Mode::Baked => "",
        _ => bail!("pin a numeric service version"),
    };
    row.require(name, version)?;
    let check_version = mode == Mode::Environment && !version.is_empty();
    row.service_checks.insert(
        name.into(),
        if check_version {
            "readiness_and_version"
        } else {
            "readiness"
        },
    );
    if mode == Mode::Baked {
        eprintln!("Verify the baked {name} service, version, environment, port and health check.");
        return Ok(ready.into());
    }
    // Only the default disposable local services are available. Custom
    // credentials, database initialization or ports need a reviewed image.
    ensure!(
        service.env.iter().all(|(k, v)| {
            name == "postgres"
                && matches!(
                    (k.as_str(), v.as_str()),
                    ("POSTGRES_USER" | "POSTGRES_DB", "postgres")
                        | ("POSTGRES_HOST_AUTH_METHOD", "trust")
                )
        }),
        "unsupported service environment"
    );
    if version.is_empty() {
        Ok(ready.into())
    } else {
        Ok(format!("{ready}\n{}", check(probe, "", version)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    #[test]
    fn guest_probes_gate_the_job_on_complete_version_components() -> Result<()> {
        let workflow = r#"jobs:
  test:
    runs-on: ubuntu-latest
    services:
      postgres: {image: "postgres:16"}
      redis: {image: "redis:7"}
    steps:
      - uses: actions/setup-go@v5
        with: {go-version: "1.22.x"}
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with: {toolchain: "1.91"}
      - uses: actions/setup-node@v4
        with: {node-version: "22"}
      - run: echo ran
"#;
        let (source, _) = super::super::analyze(workflow, Mode::Environment, false)?;
        let command = &crate::Pipeline::parse(&source)?.jobs["test"].command;
        let dir = tempfile::tempdir()?;
        let stub = |name: &str, text: &str| -> Result<()> {
            let path = dir.path().join(name);
            fs::write(&path, format!("#!/bin/sh\nprintf '%s\\n' '{text}'\n"))?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            Ok(())
        };
        stub("pg_isready", "ready")?;
        stub("redis-cli", r#"unused"#)?;
        let redis = dir.path().join("redis-cli");
        let set_redis = |version: &str| {
            fs::write(
                &redis,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = ping ]; then echo PONG; else printf 'redis_version:{version}\\r\\n'; fi\n"
                ),
            )
        };
        set_redis("7.0.15")?;
        let probes = [
            (
                "go",
                "go version go1.22.1 linux/amd64",
                "go version go1.220.1 linux/amd64",
            ),
            ("rustc", "rustc 1.91.1 (build)", "rustc 1.9.1"),
            ("node", "v22.23.4", "v220.23.4"),
            ("psql", "16.8 (Ubuntu)", "17.1"),
        ];
        for (command, right, _) in probes {
            stub(command, right)?;
        }
        let run = || {
            Command::new("/bin/sh")
                .args(["-ec", command])
                .current_dir(dir.path())
                .env_clear()
                .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                .output()
        };
        let passed = run()?;
        assert!(passed.status.success(), "{passed:?}");
        assert!(passed.stdout.ends_with(b"ran\n"));
        for (command, right, wrong) in probes {
            stub(command, wrong)?;
            let failed = run()?;
            assert!(
                !failed.status.success() && !failed.stdout.ends_with(b"ran\n"),
                "{command}"
            );
            stub(command, right)?;
        }
        set_redis("70.0.1")?;
        assert!(!run()?.status.success());
        Ok(())
    }
}
