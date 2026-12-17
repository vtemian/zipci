//! Explicit output contract for a cached, deterministic producer.
use crate::{Job, wire};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Fixture {
    version: String,
    outputs: Vec<String>,
}

impl Fixture {
    pub fn validate(&self, job: &Job) -> Result<()> {
        ensure!(job.cache, "fixture requires cache=true");
        ensure!(crate::name_ok(&self.version), "invalid fixture version");
        ensure!(
            !self.outputs.is_empty(),
            "fixture needs at least one output"
        );
        let mut files = BTreeSet::new();
        for path in &self.outputs {
            ensure!(
                wire::path_ok(path) && files.insert(path.as_str()),
                "invalid or duplicate fixture output {path:?}"
            );
        }
        for path in &files {
            for (index, _) in path.match_indices('/') {
                ensure!(
                    !files.contains(&path[..index]),
                    "fixture file is also a directory: {path}"
                );
            }
        }
        Ok(())
    }

    pub fn check(&self, root: &Path) -> Result<()> {
        // scan_cache also rejects symlinks and special files. Artifact digests
        // are checked independently by the standard product store.
        let entries = wire::scan_cache(root)?;
        let actual: BTreeSet<_> = entries.iter().map(|e| e.path.as_str()).collect();
        let declared: BTreeSet<_> = self.outputs.iter().map(String::as_str).collect();
        if let Some(path) = declared.difference(&actual).next() {
            anyhow::bail!("missing fixture output {path:?}");
        }
        if let Some(path) = actual.difference(&declared).next() {
            anyhow::bail!("undeclared fixture output {path:?}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Inputs, Pipeline, cache_key};
    use std::{collections::BTreeMap, fs};

    const SOURCE: &str = r#"
[jobs.seed]
command = "generate"
cache = true
inputs = []
fixture = { version = "v1", outputs = ["data/orders", "meta"] }
"#;

    #[test]
    fn version_and_contract_invalidate_only_the_producer_recipe() -> Result<()> {
        let key = |config: &str| -> Result<_> {
            let pipeline = Pipeline::parse(config)?;
            cache_key(
                "seed",
                &pipeline.jobs["seed"],
                "runtime",
                None,
                &Inputs::default(),
                &BTreeMap::new(),
            )
        };
        let first = key(SOURCE)?;
        assert_ne!(first, key(&SOURCE.replace("v1", "v2"))?);
        assert_ne!(first, key(&SOURCE.replace("meta", "info"))?);
        assert_ne!(first, key(SOURCE.split("fixture").next().unwrap())?);
        Ok(())
    }

    #[test]
    fn rejects_invalid_contracts_before_execution() {
        for bad in [
            SOURCE.replace("true", "false"),
            SOURCE.replace("v1", ""),
            SOURCE.replace("meta", "../secret"),
            SOURCE.replace("meta", "data/orders"),
            SOURCE.replace("meta", "data"),
            SOURCE.replace(r#""data/orders", "meta""#, ""),
        ] {
            assert!(Pipeline::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn yaml_contract_checks_exact_files_and_rejects_symlinks() -> Result<()> {
        let pipeline = Pipeline::from_file(
            "ci.yaml",
            r#"
tasks:
  build:
    run: generate
    cache: true
    fixture:
      version: v1
      outputs: [data/orders]
"#,
        )?;
        let fixture = pipeline.jobs["build"].fixture.as_ref().unwrap();
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        assert!(fixture.check(root).is_err());
        fs::create_dir(root.join("data"))?;
        fs::write(root.join("data/orders"), "abc")?;
        fixture.check(root)?;
        fs::write(root.join("debug"), "no")?;
        assert!(fixture.check(root).is_err());
        fs::remove_file(root.join("debug"))?;
        fs::remove_file(root.join("data/orders"))?;
        std::os::unix::fs::symlink(".", root.join("data/orders"))?;
        assert!(fixture.check(root).is_err());
        Ok(())
    }
}
