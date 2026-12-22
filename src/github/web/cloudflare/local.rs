//! Insert new routes into a locally managed config without reformatting it.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub(super) struct Local {
    pub path: PathBuf,
    text: String,
    pub config: Value,
    original: fs::Metadata,
}

fn parse(text: &str) -> Result<Value> {
    serde_yaml_ng::from_str(text).map_err(|_| anyhow::anyhow!("invalid cloudflared YAML"))
}

impl Local {
    pub fn read(path: &Path, id: &str) -> Result<Self> {
        let m = path.symlink_metadata()?;
        // SAFETY: geteuid takes no arguments.
        ensure!(
            m.is_file()
                && m.uid() == unsafe { libc::geteuid() }
                && m.mode() & 0o7022 == 0
                && m.len() <= 8 * 1024 * 1024,
            "use an owned, non-writable-by-others cloudflared config"
        );
        let text = fs::read_to_string(path)?;
        let config = parse(&text)?;
        ensure!(
            config["tunnel"]
                .as_str()
                .is_some_and(|t| t.eq_ignore_ascii_case(id)),
            "local config must specify the selected tunnel UUID"
        );
        Ok(Self {
            path: path.to_owned(),
            text,
            config,
            original: m,
        })
    }

    fn insert(&self, next: &Value) -> Result<String> {
        let old = self.config["ingress"]
            .as_array()
            .context("missing local ingress")?;
        let new = next["ingress"]
            .as_array()
            .context("missing proposed ingress")?;
        let count = old.len().checked_sub(1).context("missing catch-all")?;
        ensure!(
            old[..count] == new[..count],
            "refusing to alter an existing local route"
        );
        let mut lines = self.text.split_inclusive('\n');
        ensure!(
            lines.any(|l| l.split('#').next().unwrap().trim_end() == "ingress:"),
            "use a top-level ingress block in cloudflared YAML"
        );
        let mut offset = self.text.len() - lines.clone().map(str::len).sum::<usize>();
        let mut indent = None;
        let mut seen = 0;
        for line in lines {
            let trimmed = line.trim_start();
            let width = line.len() - trimmed.len();
            if (trimmed.starts_with("- ") || trimmed.trim() == "-")
                && *indent.get_or_insert(width) == width
            {
                if seen == count {
                    let mut text = self.text[..offset].to_owned();
                    let yaml = serde_yaml_ng::to_string(&new[count..new.len() - 1])?;
                    for row in yaml.lines() {
                        text.push_str(&" ".repeat(width));
                        text.push_str(row);
                        text.push('\n');
                    }
                    text.push_str(&self.text[offset..]);
                    ensure!(
                        parse(&text)? == *next,
                        "could not safely merge local ingress"
                    );
                    return Ok(text);
                }
                seen += 1;
            }
            offset += line.len();
        }
        anyhow::bail!("expected a block sequence of ingress rules")
    }

    pub fn save(&self, next: &Value, dry: bool) -> Result<Option<PathBuf>> {
        let dir = self.path.parent().context("missing config directory")?;
        let text = if next == &self.config {
            self.text.clone()
        } else {
            self.insert(next)?
        };
        let mut temp = tempfile::Builder::new().suffix(".yml").tempfile_in(dir)?;
        // Check group preservation even in a dry run. The directory can
        // supply a different group than the existing connector config.
        if temp.as_file().metadata()?.gid() != self.original.gid() {
            std::os::unix::fs::fchown(temp.as_file(), None, Some(self.original.gid()))
                .context("cannot preserve the local cloudflared config group")?;
        }
        temp.write_all(text.as_bytes())?;
        temp.as_file().sync_all()?;
        let status = crate::github::command("cloudflared")
            .args(["tunnel", "--config"])
            .arg(temp.path())
            .args(["ingress", "validate"])
            .output()
            .context("local setup requires cloudflared")?
            .status;
        ensure!(
            status.success(),
            "cloudflared rejected the proposed local ingress"
        );
        ensure!(
            fs::read_to_string(&self.path)? == self.text,
            "local config changed during setup"
        );
        if dry || next == &self.config {
            return Ok(None);
        }
        let mut backup = tempfile::Builder::new()
            .prefix("zipci-")
            .suffix(".bak")
            .tempfile_in(dir)?;
        backup.write_all(self.text.as_bytes())?;
        backup.as_file().sync_all()?;
        let meta = self.path.symlink_metadata()?;
        ensure!(
            meta.is_file()
                && meta.ino() == self.original.ino()
                && meta.dev() == self.original.dev()
                && meta.uid() == self.original.uid()
                && meta.gid() == self.original.gid()
                && meta.mode() == self.original.mode()
                && fs::read_to_string(&self.path)? == self.text,
            "local ownership or config changed"
        );
        temp.as_file().set_permissions(meta.permissions())?;
        let (_, saved) = backup.keep()?;
        temp.persist(&self.path)?;
        Ok(Some(saved))
    }
}
