//! Expand literal Actions matrices before DAG validation. Substitution is
//! limited to simple scalar values, never action names, conditions or paths.
use super::{ActionJob, inspect};
use crate::name_ok;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

type Row<'a> = BTreeMap<&'a str, &'a str>;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub(super) struct Strategy {
    matrix: BTreeMap<String, Vec<String>>,
    max_parallel: Option<usize>,
}

impl Strategy {
    fn rows(&self) -> Result<Vec<Row<'_>>> {
        ensure!(
            !self.matrix.is_empty() && self.matrix.len() <= 16,
            "expected 1–16 static matrix axes"
        );
        let mut rows = vec![Row::new()];
        for (axis, values) in &self.matrix {
            ensure!(
                name_ok(axis) && !matches!(axis.as_str(), "include" | "exclude"),
                "unsupported matrix axis"
            );
            ensure!(
                !values.is_empty() && values.len() <= 256 / rows.len(),
                "expected 1–256 matrix jobs"
            );
            let mut seen = BTreeSet::new();
            let mut expanded = Vec::new();
            for value in values {
                ensure!(
                    value.len() <= 64
                        && value
                            .as_bytes()
                            .first()
                            .is_some_and(u8::is_ascii_alphanumeric)
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                        && seen.insert(value),
                    "matrix values must be unique simple literals"
                );
                for row in &rows {
                    let mut row = row.clone();
                    row.insert(axis, value);
                    expanded.push(row);
                }
            }
            rows = expanded;
        }
        ensure!(
            self.max_parallel.is_none_or(|n| n >= rows.len()),
            "matrix max-parallel requires a separate concurrency limit"
        );
        Ok(rows)
    }
}

fn replace(field: &mut String, row: &Row<'_>) -> Result<()> {
    if !field.contains("${{") {
        return Ok(());
    }
    let mut rendered = String::new();
    let mut tail = field.as_str();
    while let Some((before, expr)) = tail.split_once("${{") {
        let (key, after) = expr
            .split_once("}}")
            .context("unresolved GitHub expression")?;
        let value = key
            .trim()
            .strip_prefix("matrix.")
            .and_then(|axis| row.get(axis))
            .context("unresolved GitHub expression")?;
        rendered.push_str(before);
        rendered.push_str(value);
        tail = after;
    }
    rendered.push_str(tail);
    *field = rendered;
    Ok(())
}

fn render(job: &mut ActionJob, row: &Row<'_>) -> Result<()> {
    replace(&mut job.runs_on, row)?;
    for s in job
        ._name
        .iter_mut()
        .chain(job.env.iter_mut().map(|(_, v)| v))
    {
        replace(s, row)?;
    }
    for step in &mut job.steps {
        for s in step
            ._name
            .iter_mut()
            .chain(step.run.iter_mut())
            .chain(step.env.iter_mut().map(|(_, v)| v))
            .chain(step.with.values_mut())
        {
            replace(s, row)?;
        }
    }
    // Reject any unexpanded expression, including in a field we don't render.
    inspect(&serde_yaml_ng::to_value(job)?, false)
}

pub(super) fn expand(
    jobs: BTreeMap<String, ActionJob>,
) -> Result<BTreeMap<String, (String, ActionJob)>> {
    if jobs.values().all(|job| job.strategy.is_none()) {
        return Ok(jobs
            .into_iter()
            .map(|(name, job)| (name.clone(), (name, job)))
            .collect());
    }
    let mut output = BTreeMap::new();
    let mut names = BTreeMap::new();
    let mut budget = 8usize * 1024 * 1024;
    for (name, mut job) in jobs {
        ensure!(name_ok(&name), "invalid matrix job name");
        let strategy = job.strategy.take();
        let rows = match &strategy {
            Some(strategy) => strategy.rows()?,
            None => vec![Row::new()],
        };
        ensure!(output.len() + rows.len() <= 256, "matrix exceeds 256 jobs");
        let mut ids = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let id = if rows.len() == 1 {
                name.clone()
            } else {
                format!("{name}__{}", index + 1)
            };
            let mut variant = job.clone();
            render(&mut variant, row).with_context(|| format!("job {name:?}"))?;
            budget = budget
                .checked_sub(serde_json::to_vec(&variant)?.len())
                .context("expanded matrix is too large")?;
            ensure!(
                output.insert(id.clone(), (name.clone(), variant)).is_none(),
                "matrix job name collision"
            );
            ids.push(id);
        }
        names.insert(name, ids);
    }
    for (_, job) in output.values_mut() {
        let mut needs = Vec::new();
        for dependency in &job.needs {
            let ids = names.get(dependency).context("unknown job dependency")?;
            ensure!(
                needs.len() + ids.len() <= 256,
                "too many matrix dependencies"
            );
            needs.extend_from_slice(ids);
        }
        job.needs = needs;
    }
    Ok(output)
}
