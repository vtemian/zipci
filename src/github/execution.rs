//! Only the service operator can select host files and remote workers.
use super::{Command, Path, PathBuf, private_meta};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{env, os::unix::fs::MetadataExt};

#[derive(Default, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    workers: Option<PathBuf>,
    profiles: Option<PathBuf>,
    bundles: Option<PathBuf>,
    observer: Option<PathBuf>,
    batch_helper: Option<PathBuf>,
    batch_profile: Option<String>,
    secrets_dir: Option<PathBuf>,
}

impl Policy {
    fn paths(&self) -> impl Iterator<Item = (&'static str, &Path, bool)> {
        [
            ("--workers", &self.workers, false),
            ("--profiles", &self.profiles, true),
            ("--bundles", &self.bundles, true),
            ("--observer", &self.observer, false),
            ("--batch-helper", &self.batch_helper, false),
        ]
        .into_iter()
        .filter_map(|(flag, path, dir)| Some((flag, path.as_deref()?, dir)))
    }

    pub(super) fn validate(&self) -> Result<()> {
        for (flag, path, dir) in self.paths() {
            ensure!(path.is_absolute(), "{flag} requires an absolute path");
            let m = path
                .symlink_metadata()
                .with_context(|| format!("checking {flag}"))?;
            ensure!(
                m.mode() & 0o022 == 0 && (if dir { m.is_dir() } else { m.is_file() }),
                "invalid or writable {flag} path"
            );
        }
        if let Some(path) = &self.workers {
            crate::workers::Pool::load(path)?;
        }
        if let Some(name) = &self.batch_profile {
            ensure!(
                crate::name_ok(name) && self.profiles.is_some(),
                "invalid batch profile"
            );
        }
        if let Some(dir) = &self.secrets_dir {
            ensure!(
                dir.is_absolute() && private_meta(dir)?.is_dir(),
                "invalid job secrets directory"
            );
        }
        Ok(())
    }

    pub(super) fn apply(&self, cmd: &mut Command, push: bool) -> Result<()> {
        self.validate()?;
        for (flag, path, _) in self.paths() {
            cmd.arg(flag).arg(path);
        }
        if let Some(name) = &self.batch_profile {
            cmd.arg("--batch-profile").arg(name);
        }
        if self.workers.is_some() {
            if let Some(socket) = env::var_os("SSH_AUTH_SOCK") {
                cmd.env("SSH_AUTH_SOCK", socket);
            }
        }
        // command() cleared the parent environment. A PR never receives
        // access to job secrets, even after a trusted review or a retry.
        if push {
            if let Some(dir) = &self.secrets_dir {
                cmd.env("ZIPCI_SECRETS_DIR", dir);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn only_pushes_can_resolve_credentials_and_policy_is_rechecked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let pool = dir.path().join("workers");
        fs::write(
            &pool,
            "[[workers]]\nname='one'\nhost='builder'\nprogram='/bin/zipci'\nprofile='/opt/image'\nslots=3",
        )?;
        let policy: Policy = toml::from_str(&format!(
            "workers='{}'\nprofiles='{1}'\nbatch_profile='linux'\nsecrets_dir='{1}'",
            pool.display(),
            dir.path().display()
        ))?;
        for push in [true, false] {
            let mut cmd = crate::github::command("zipci");
            policy.apply(&mut cmd, push)?;
            assert_eq!(
                cmd.get_envs().any(|(key, _)| key == "ZIPCI_SECRETS_DIR"),
                push
            );
            let args = cmd.get_args().collect::<Vec<_>>();
            assert_eq!(args[0], "--workers");
            assert_eq!(args[1], pool);
            assert_eq!(args[4], "--batch-profile");
        }
        fs::set_permissions(&pool, fs::Permissions::from_mode(0o666))?;
        assert!(policy.apply(&mut Command::new("zipci"), true).is_err());
        Ok(())
    }
}
