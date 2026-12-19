//! Exchange a short-lived, OpenSSL-signed App JWT for an installation token.
use super::{Config, archive, command, token};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as URL};
use serde_json::json;
use std::{
    ffi::CString,
    fs::File,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::Path,
    process::Stdio,
    sync::Mutex,
};

pub(super) type Cache = Mutex<Option<(u64, String)>>;

pub(super) fn validate_token(s: &str) -> Result<()> {
    ensure!(
        (1..=4096).contains(&s.len())
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
        "invalid GitHub token"
    );
    Ok(())
}

fn private_key(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    // SAFETY: geteuid has no arguments.
    ensure!(
        m.is_file()
            && m.uid() == unsafe { libc::geteuid() }
            && m.nlink() == 1
            && matches!(m.mode() & 0o7777, 0o400 | 0o600)
            && (1..=16384).contains(&m.len()),
        "expected a private, user-owned App key file"
    );
    Ok(file)
}

fn jwt(app: u64, path: &Path, now: u64) -> Result<String> {
    let header = URL.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = json!({"iat":now.saturating_sub(60),"exp":now+540,"iss":app.to_string()});
    let message = format!("{header}.{}", URL.encode(claims.to_string()));
    let file = private_key(path)?;
    let fd = file.as_raw_fd();
    let mut cmd = command("openssl");
    cmd.args([
        "dgst",
        "-sha256",
        "-passin",
        "pass:",
        "-sign",
        &format!("/dev/fd/{fd}"),
        "-binary",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    // SAFETY: the checked descriptor stays alive through spawn. Only the
    // signing child inherits it, and fcntl is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("starting OpenSSL")?;
    let sent = child.stdin.take().unwrap().write_all(message.as_bytes());
    let result = child.wait_with_output()?;
    sent?;
    ensure!(
        result.status.success() && (256..=1024).contains(&result.stdout.len()),
        "GitHub App signing failed"
    );
    Ok(format!("{message}.{}", URL.encode(result.stdout)))
}

fn expiry(s: &str) -> Result<u64> {
    let utc = CString::new(s)?;
    // SAFETY: both strings are terminated, tm is initialized, and strptime
    // returns null or a pointer to the remainder of the live input.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let end = libc::strptime(utc.as_ptr(), c"%Y-%m-%dT%H:%M:%SZ".as_ptr(), &mut tm);
        ensure!(
            !end.is_null() && *end == 0,
            "invalid installation token expiry"
        );
        Ok(libc::timegm(&mut tm).try_into()?)
    }
}

impl Config {
    pub(super) fn validate_auth(&self) -> Result<()> {
        ensure!(
            matches!(
                (
                    &self.token_file,
                    &self.app_private_key_file,
                    self.installation_id,
                    self.checks_app_id
                ),
                (Some(_), None, None, _) | (None, Some(_), Some(1..), Some(1..))
            ),
            "configure token_file or checks_app_id, installation_id and app_private_key_file"
        );
        Ok(())
    }

    pub(super) fn independent(&self, secret: &[u8]) -> Result<bool> {
        if let Some(path) = &self.token_file {
            return Ok(token(path)?.as_bytes() != secret);
        }
        let mut bytes = Vec::new();
        private_key(
            self.app_private_key_file
                .as_deref()
                .context("missing App key")?,
        )?
        .take(16385)
        .read_to_end(&mut bytes)?;
        Ok(bytes.trim_ascii() != secret.trim_ascii())
    }

    pub(super) fn api_token(&self) -> Result<String> {
        if let Some(path) = &self.token_file {
            return token(path);
        }
        let mut cache = self
            .installation_token
            .lock()
            .map_err(|_| anyhow::anyhow!("token cache unavailable"))?;
        let now = archive::now()?;
        if let Some((expiry, cached)) = &*cache {
            if *expiry > now + 300 {
                return Ok(cached.clone());
            }
        }
        let app = self.checks_app_id.context("missing App ID")?;
        let installation = self.installation_id.context("missing installation ID")?;
        let key = self
            .app_private_key_file
            .as_deref()
            .context("missing App key")?;
        let (_, repo) = self.repo.split_once('/').context("missing repository")?;
        let mut body =
            json!({"repositories":[repo],"permissions":{"checks":"write","contents":"read"}});
        if !self.approvers.is_empty() || !self.trusted_pr_authors.is_empty() {
            body["permissions"]["pull_requests"] = "read".into()
        }
        let result = Self::request(
            "POST",
            &format!("app/installations/{installation}/access_tokens"),
            Some(&body),
            &jwt(app, key, now)?,
        )?;
        let t = result["token"]
            .as_str()
            .context("missing installation token")?;
        validate_token(t)?;
        let end = expiry(
            result["expires_at"]
                .as_str()
                .context("missing installation expiry")?,
        )?;
        ensure!(end > now + 30, "expired installation token");
        *cache = Some((end.min(now + 3600), t.into()));
        Ok(t.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn rejects_shared_keys_and_header_injection() -> Result<()> {
        let root = tempfile::tempdir()?;
        let key = root.path().join("app.pem");
        fs::write(&key, "fixture")?;
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644))?;
        assert!(private_key(&key).is_err());
        fs::set_permissions(&key, fs::Permissions::from_mode(0o400))?;
        private_key(&key)?;
        let link = root.path().join("alias");
        symlink(&key, &link)?;
        assert!(private_key(&link).is_err());
        fs::hard_link(&key, root.path().join("shared"))?;
        assert!(private_key(&key).is_err());
        assert!(validate_token("token\r\nX-Foo: bar").is_err());
        assert!(expiry("2027-01-01T10:00:00Zmore").is_err());
        Ok(())
    }
}
