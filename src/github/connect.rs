//! Register a push (and optionally approved review) hook for one trusted
//! repository. Never modify, delete or silently take over an existing hook.
use super::*;
use std::io::Seek;

fn valid_url(url: &str) -> bool {
    let Some((authority, path)) = url.strip_prefix("https://").and_then(|u| u.split_once('/'))
    else {
        return false;
    };
    let host = match authority.split_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok_and(|n| n > 0) => host,
        Some(_) => return false,
        None => authority,
    };
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && crate::remote::path_ok(&format!("/{path}"))
}

impl Config {
    pub(super) fn connect(&self, url: &str, admin: Option<&Path>, dry: bool) -> Result<Value> {
        ensure!(
            valid_url(url),
            "use an HTTPS webhook URL with a host and simple path, without credentials or query"
        );
        let mut report = self.check()?;
        report["url"] = url.into();
        report["dry_run"] = dry.into();
        report["created"] = false.into();
        if dry {
            return Ok(report);
        }
        let file = admin.context("--admin-token-file is required to register a webhook")?;
        ensure!(
            file.is_absolute(),
            "use an absolute --admin-token-file path"
        );
        let auth = token(file).context("check the private webhook administration token file")?;
        let key = String::from_utf8(self.webhook_key()?)
            .map_err(|_| anyhow::anyhow!("use a UTF-8 webhook secret"))?;
        ensure!(
            self.independent(auth.as_bytes())? && auth != key,
            "use a separate webhook administration credential"
        );

        let mut existing = None;
        for page in 1..=10 {
            let hooks = self.api_as(&auth, &format!("hooks?per_page=100&page={page}"), None)?;
            let hooks = hooks.as_array().context("unexpected hook list")?;
            for hook in hooks {
                if hook["config"]["url"] == url {
                    ensure!(
                        existing.is_none(),
                        "multiple hooks for this URL, review in GitHub"
                    );
                    existing = Some(hook.clone());
                }
            }
            if hooks.len() < 100 {
                break;
            }
            ensure!(page < 10, "too many repository hooks to check safely");
        }
        let events = self.events();
        let hook = match existing {
            Some(hook) => hook,
            None => {
                let body = json!({"name":"web","active":true,"events":events,
                    "config":{"url":url,"secret":key,"content_type":"json","insecure_ssl":"0"}});
                let created = self.api_as(&auth, "hooks", Some(&body))?;
                report["created"] = true.into();
                created
            }
        };
        let config = &hook["config"];
        ensure!(
            hook["active"] == true
                && config["url"] == url
                && config["content_type"] == "json"
                && (config["insecure_ssl"] == "0" || config["insecure_ssl"] == 0)
                && hook["events"]
                    .as_array()
                    .is_some_and(|got| got.len() == events.len()
                        && events.iter().all(|e| got.iter().any(|v| v == *e))),
            "webhook settings differ, inspect the hook in GitHub before changing it"
        );
        report["hook_id"] = hook["id"].as_u64().context("missing webhook ID")?.into();
        report["online"] = true.into();
        report["delivery_verified"] = false.into();
        Ok(report)
    }
}

impl Config {
    pub(super) fn check_access(&self) -> Result<String> {
        let repo = self
            .api("", None)
            .context("check status token access to the GitHub repository")?;
        ensure!(
            repo["full_name"] == self.repo,
            "repository identity differs, check owner/name capitalization"
        );
        let reference = format!("refs/heads/{}", self.branch);
        let (mut git, url) = self.git_remote()?;
        let mut output = tempfile::tempfile()?;
        git.current_dir("/")
            .args(["ls-remote", "--exit-code", "--refs", &url, &reference])
            .stdout(output.try_clone()?)
            .stderr(Stdio::null());
        let phase = Self::watch(&mut git, Duration::from_secs(20), || {
            Ok(STOP.load(Ordering::Relaxed))
        })?;
        output.rewind()?;
        let mut text = String::new();
        output
            .take(reference.len() as u64 + 64)
            .read_to_string(&mut text)?;
        let (sha, name) = text.trim_end().split_once('\t').unwrap_or_default();
        ensure!(
            phase == Phase::Success
                && name == reference
                && sha.len() == 40
                && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "check the GitHub repository credentials, configured transport and branch"
        );
        Ok(sha.to_owned())
    }
}

#[test]
fn branch_lookup_cannot_wait_indefinitely_for_git() {
    let mut cmd = command("sleep");
    cmd.arg("30");
    let err = Config::watch(&mut cmd, Duration::from_millis(50), || Ok(false)).unwrap_err();
    assert!(err.to_string().contains("timed out"));
}
