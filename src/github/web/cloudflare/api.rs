use super::hook;
use crate::github::{command, private_meta};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{io::Write, path::Path, process::Stdio};

pub(super) struct Api {
    token: String,
    pub account: String,
    pub zone: String,
}

impl Api {
    pub fn new(account: String, zone: String, file: &Path) -> Result<Self> {
        for id in [&account, &zone] {
            ensure!(
                id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                "expected 32-digit hexadecimal account and zone IDs"
            );
        }
        ensure!(
            private_meta(file)?.is_file(),
            "expected a private Cloudflare API token file"
        );
        let bytes = hook::read_secret(file).map_err(|_| {
            anyhow::anyhow!("read Cloudflare API token from a private file (0600 or 0400)")
        })?;
        ensure!(
            bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b)),
            "invalid Cloudflare API token"
        );
        Ok(Self {
            account: account.to_ascii_lowercase(),
            zone: zone.to_ascii_lowercase(),
            token: String::from_utf8(bytes)?,
        })
    }

    // Disable curlrc, proxies and redirects. Send the bearer token through
    // stdin only. API responses can contain connector tokens or private routes.
    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let mut child = command("curl")
            .args([
                "--disable",
                "--proto",
                "=https",
                "--config",
                "-",
                "--request",
                method,
                "--header",
                "Content-Type: application/json",
                "--fail",
                "--silent",
                "--max-time",
                "30",
                "--max-filesize",
                "8388608",
            ])
            .arg(format!("https://api.cloudflare.com/client/v4/{path}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting curl for Cloudflare")?;
        let mut input = format!("header = \"Authorization: Bearer {}\"\n", self.token);
        if let Some(data) = body {
            // Quote the body again for the curl configuration parser.
            input.push_str(&format!(
                "data-binary = {}\n",
                serde_json::json!(data.to_string())
            ));
        }
        let sent = child.stdin.take().unwrap().write_all(input.as_bytes());
        let result = child.wait_with_output()?;
        ensure!(
            sent.is_ok() && result.status.success(),
            "Cloudflare request for {path} failed ({}), check token permissions and connectivity",
            result.status
        );
        let data: Value = serde_json::from_slice(&result.stdout)
            .map_err(|_| anyhow::anyhow!("invalid Cloudflare response for {path}"))?;
        ensure!(
            data["success"] == true && !data["result"].is_null(),
            "Cloudflare rejected {path}"
        );
        Ok(data)
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        Ok(self.request("GET", path, None)?["result"].take())
    }

    pub fn write(&self, method: &str, path: &str, data: &Value) -> Result<Value> {
        Ok(self.request(method, path, Some(data))?["result"].take())
    }

    pub fn list(&self, path: &str) -> Result<Vec<Value>> {
        let mut items = vec![];
        let sep = if path.contains('?') { '&' } else { '?' };
        for page in 1..=100 {
            let data = self.request("GET", &format!("{path}{sep}page={page}&per_page=50"), None)?;
            let rows = data["result"]
                .as_array()
                .context("invalid Cloudflare list")?;
            let info = &data["result_info"];
            ensure!(
                info["page"].as_u64().unwrap_or(page) == page,
                "unexpected Cloudflare page"
            );
            items.extend_from_slice(rows);
            if let Some(pages) = info["total_pages"].as_u64() {
                if page >= pages {
                    return Ok(items);
                }
            } else if let Some(total) = info["total_count"].as_u64() {
                if items.len() as u64 >= total {
                    return Ok(items);
                }
            } else if rows.len() < info["per_page"].as_u64().unwrap_or(50) as usize {
                return Ok(items);
            }
            ensure!(!rows.is_empty(), "incomplete Cloudflare list");
        }
        anyhow::bail!("Cloudflare listing exceeds 100 pages")
    }
}
