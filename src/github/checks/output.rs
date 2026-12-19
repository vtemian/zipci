//! Summarize counts and trusted metadata. Never post logs, XML text or commands.
use super::{Config, Run};
use crate::github::{archive, git, logs};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn source(cfg: &Config, sha: &str) -> Result<(String, String)> {
    ensure!(cfg.pipeline.is_none(), "operator pipeline");
    let repo = cfg.state.join("mirror.git");
    let listing = git()
        .arg("-C")
        .arg(&repo)
        .args(["ls-tree", "-l", "-z", sha, "--"])
        .args(crate::onboard::PIPELINES)
        .output()?;
    ensure!(listing.status.success(), "missing tree");
    let entry = std::str::from_utf8(&listing.stdout)?
        .strip_suffix('\0')
        .context("missing pipeline")?;
    let (meta, path) = entry.split_once('\t').context("missing path")?;
    ensure!(
        crate::onboard::PIPELINES.contains(&path),
        "ambiguous pipeline"
    );
    let fields = meta.split_whitespace().collect::<Vec<_>>();
    ensure!(
        fields.len() == 4
            && matches!(fields[0], "100644" | "100755")
            && fields[1] == "blob"
            && fields[3].parse::<u64>()? <= 1024 * 1024,
        "unsupported pipeline"
    );
    let blob = git()
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "blob", fields[2]])
        .output()?;
    ensure!(blob.status.success(), "missing pipeline blob");
    Ok((path.into(), String::from_utf8(blob.stdout)?))
}

fn lines(path: &str, text: &str) -> Result<BTreeMap<String, usize>> {
    let mut result = BTreeMap::new();
    if path == "zipci.toml" {
        #[derive(Deserialize)]
        struct Tables {
            jobs: BTreeMap<String, toml::Spanned<serde::de::IgnoredAny>>,
        }
        let doc: Tables = toml::from_str(text)?;
        for (name, job) in doc.jobs {
            let line = text[..job.span().start]
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                + 1;
            result.insert(name, line);
        }
        return Ok(result);
    }
    // Only annotate direct, unambiguous block children of the tasks key.
    let mut tasks = text
        .lines()
        .enumerate()
        .skip_while(|(_, line)| line.trim_end() != "tasks:")
        .skip(1);
    let mut indent = None;
    for (index, line) in &mut tasks {
        let key = line.trim();
        if key.is_empty() || key.starts_with('#') {
            continue;
        }
        let depth = line.len() - line.trim_start().len();
        if depth == 0 {
            break;
        }
        if depth == *indent.get_or_insert(depth) {
            if let Some(name) = key.strip_suffix(':').filter(|s| crate::name_ok(s)) {
                result.insert(name.into(), index + 1);
            }
        }
    }
    Ok(result)
}

fn annotations(cfg: &Config, run: &Run, failed: &[&str]) -> Result<Vec<Value>> {
    let (path, text) = source(cfg, &run.target.sha)?;
    let positions = lines(&path, &text)?;
    Ok(failed
        .iter()
        .filter_map(|name| {
            let line = positions.get(*name)?;
            let message = format!(
                "Job {name} failed in ZipCI run #{}. Inspect the job log in ZipCI.",
                run.id
            );
            Some(json!({
                "path":path, "start_line":line, "end_line":line,
                "annotation_level":"failure", "message":message
            }))
        })
        .take(50)
        .collect())
}

pub(super) fn summary(cfg: &Config, run: &Run) -> Value {
    let mut output = json!({"title":format!("ZipCI run #{} · {:?}",run.id,run.phase)});
    let mut text = format!("Attempt {}", run.attempt.max(1));
    if let Ok(detail) = archive::detail(&cfg.state, run.id) {
        let jobs = detail["jobs"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let count = |status: &str| jobs.iter().filter(|j| j["status"] == status).count();
        text.push_str(&format!(
            "\n\n**Jobs** · {} passed · {} cached · {} failed · {} blocked · {} cancelled",
            count("passed"),
            count("cached"),
            count("failed"),
            count("blocked"),
            count("cancelled")
        ));
        let failed = jobs
            .iter()
            .filter(|j| j["status"] == "failed")
            .filter_map(|j| j["name"].as_str().filter(|s| crate::name_ok(s)))
            .collect::<Vec<_>>();
        if !failed.is_empty() {
            if let Ok(items) = annotations(cfg, run, &failed) {
                output["annotations"] = items.into();
            }
        }
    }
    let dir = logs::attempt(&cfg.state, run.id).join("artifacts");
    if let Ok(result) = crate::results::report(&dir, &[]) {
        let tests = &result["tests"];
        if tests["total"].as_u64().unwrap_or_default() > 0 {
            text.push_str(&format!(
                "\n\n**Reported tests** · {} passed · {} failed · {} skipped · {} ms total",
                tests["passed"], tests["failed"], tests["skipped"], tests["duration_ms"]
            ));
        }
    }
    output["summary"] = text.into();
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn annotations_use_definition_lines_and_skip_multiline_content() -> Result<()> {
        let doc = "[jobs.build]\ncommand='''\n[jobs.test]\n'''\n[jobs.test]\ncommand='true'\n";
        let result = lines("zipci.toml", doc)?;
        assert_eq!(result["build"], 1);
        assert_eq!(result["test"], 5);
        let doc = "tasks:\n  build:\n    run: |\n      test:\n  test:\n    run: true\n";
        let result = lines("zipci.yml", doc)?;
        assert_eq!(result["build"], 2);
        assert_eq!(result["test"], 5);
        Ok(())
    }
}
