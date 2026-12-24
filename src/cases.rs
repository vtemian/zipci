//! Expand a cacheable suite before scheduling. Only the selected case becomes
//! part of a child's command and workspace, so siblings don't affect its key.

use super::{Job, Pipeline, Repository, name_ok, path_ok};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_JOBS: usize = 4096;
const MAX_NEEDS: usize = 262_144;
const MAX_INPUTS: usize = 1_048_576;
const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Case {
    pub name: String,
    pub test: String,
    #[serde(default)]
    pub inputs: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Discover {
    pub dir: String,
    pub suffix: String,
}

/// A checked-in assignment describes measured case costs, never a fixed list
/// of files. Discovery still applies at the requested Git revision.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Shards {
    pub count: usize,
    /// Pass all shard selectors as positional arguments in one invocation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub batch: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub timings_ms: BTreeMap<String, u64>,
}

#[derive(Debug)]
pub(crate) struct Group {
    pub indexes: Vec<usize>,
    pub estimate_ms: u64,
}

impl Shards {
    pub fn assign(&self, cases: &[Case]) -> Result<Vec<Group>> {
        ensure!((1..=64).contains(&self.count), "expected 1–64 shards");
        ensure!(
            self.timings_ms.len() <= MAX_JOBS
                && self.timings_ms.iter().all(|(name, ms)| {
                    name_ok(name) && (1..=crate::history::MAX_MS).contains(ms)
                }),
            "expected case names and positive timings of at most one day"
        );
        ensure!(!cases.is_empty(), "shards require cases or discover");
        // Use the median of measured, currently selected cases as the cost
        // of a new case. With no observations every case has equal weight.
        let mut measured: Vec<_> = cases
            .iter()
            .filter_map(|case| self.timings_ms.get(&case.name).copied())
            .collect();
        measured.sort_unstable();
        let fallback = measured.get(measured.len() / 2).copied().unwrap_or(1);
        let mut order: Vec<_> = cases
            .iter()
            .enumerate()
            .map(|(index, case)| {
                let time = self.timings_ms.get(&case.name).copied().unwrap_or(fallback);
                (std::cmp::Reverse(time), &case.name, index)
            })
            .collect();
        order.sort_unstable();
        let mut groups: Vec<_> = (0..self.count.min(cases.len()))
            .map(|_| Group {
                indexes: Vec::new(),
                estimate_ms: 0,
            })
            .collect();
        for (std::cmp::Reverse(time), _, index) in order {
            // At most 64 lanes. A linear scan also makes ties deterministic.
            let lane = groups
                .iter_mut()
                .min_by_key(|g| (g.estimate_ms, g.indexes.len()))
                .unwrap();
            lane.estimate_ms += time;
            lane.indexes.push(index);
        }
        // Timing updates alone should not change command strings and keys.
        for group in &mut groups {
            group.indexes.sort_unstable_by_key(|&i| &cases[i].name);
            if measured.is_empty() {
                group.estimate_ms = 0;
            }
        }
        Ok(groups)
    }
}

/// Quote each selector once. By default a fresh shell isolates each case.
/// Batch mode uses one shell and one output directory for the whole shard.
fn shard(mut job: Job, cases: &[Case], group: Group, batch: bool) -> Job {
    let mut command = String::from(if batch {
        "set --"
    } else {
        "result=0\nfor pair in"
    });
    for i in group.indexes {
        let case = &cases[i];
        job.inputs.extend(case.inputs.iter().cloned());
        let selector = case.test.replace('\'', "'\\''");
        if batch {
            command.push_str(&format!(" '{selector}'"));
        } else {
            command.push_str(&format!(" '{}:{selector}'", case.name));
        }
    }
    if batch {
        command.push('\n');
        command.push_str(&job.command);
    } else {
        let body = job.command.replace('\'', "'\\''");
        command.push_str(&format!(
            r#"; do
    out="$ZIPCI_OUT/${{pair%%:*}}"
    if command -v mkdir >/dev/null; then
        mkdir -p "$out"
    else
        /bin/busybox mkdir -p "$out"
    fi
    ZIPCI_OUT="$out" ZIPCI_TEST="${{pair#*:}}" /bin/sh -ec '{body}' || result=$?
done
exit "$result""#
        ));
    }
    job.command = command;
    job.inputs.sort_unstable();
    job.inputs.dedup();
    job
}
/// Omitted cases describe a normal job. An explicitly empty suite is an error.
pub(crate) fn nonempty<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Case>, D::Error> {
    let cases = Vec::<Case>::deserialize(d)?;
    if cases.is_empty() {
        return Err(serde::de::Error::custom("cases cannot be empty"));
    }
    Ok(cases)
}

impl Discover {
    pub(crate) fn collect(
        &self,
        repo: &Repository,
        suite: &str,
        limit: usize,
    ) -> Result<Vec<Case>> {
        ensure!(
            (self.dir == "." || path_ok(&self.dir))
                && !self.suffix.trim().is_empty()
                && self.suffix.len() <= 4096
                && !self.suffix.contains(['/', '\\', '*', '?', '[', ']'])
                && !self.suffix.chars().any(char::is_control),
            "{suite}: expected a repository directory and literal filename suffix"
        );
        // Retain suite__ and a path digest even when the file stem is long.
        let width = 64usize.saturating_sub(suite.len() + 2 + 1 + 16).min(24);
        ensure!(width > 0, "{suite}: name too long for discovery");
        let prefix = if self.dir == "." {
            String::new()
        } else {
            format!("{}/", self.dir)
        };
        let start = repo.tree.partition_point(|b| b.entry.path < prefix);
        let mut cases = Vec::new();
        for blob in &repo.tree[start..] {
            let path = &blob.entry.path;
            if !path.starts_with(&prefix) {
                break;
            }
            let Some(stem) = path.rsplit('/').next().unwrap().strip_suffix(&self.suffix) else {
                continue;
            };
            ensure!(
                blob.kind == "file" && path_ok(path),
                "{suite}: unsupported test path {path:?}"
            );
            ensure!(
                cases.len() < limit,
                "{suite}: expansion exceeds {MAX_JOBS} jobs"
            );
            let stem = if stem.is_empty() { "test" } else { stem };
            let readable: String = stem
                .chars()
                .take(width)
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let hash = format!("{:x}", Sha256::digest(path.as_bytes()));
            cases.push(Case {
                name: format!("{readable}_{}", &hash[..16]),
                test: path.clone(),
                inputs: vec![path.clone()],
            });
        }
        ensure!(
            !cases.is_empty(),
            "{suite}: no tracked tests matched discovery"
        );
        Ok(cases)
    }
}

fn references_test(command: &str) -> bool {
    command.contains("${ZIPCI_TEST}")
        || command
            .split("$ZIPCI_TEST")
            .skip(1)
            .any(|tail| !tail.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
}

fn members(suite: &str, job: &Job, reserved: &mut BTreeSet<String>) -> Result<Vec<String>> {
    ensure!(job.cache, "{suite}: cases require cache=true");
    if job.shards.as_ref().is_some_and(|s| s.batch) {
        ensure!(
            job.command.contains(r#""$@""#) && !references_test(&job.command),
            "{suite}: batch command must use quoted \"$@\" instead of $ZIPCI_TEST"
        );
    } else {
        ensure!(
            references_test(&job.command),
            "{suite}: command must reference $ZIPCI_TEST"
        );
    }
    let mut names = Vec::with_capacity(job.cases.len());
    let mut selectors = BTreeSet::new();
    for case in &job.cases {
        let name = format!("{suite}__{}", case.name);
        ensure!(
            name_ok(&case.name) && name_ok(&name),
            "{suite}: invalid or overlong case name {name:?}"
        );
        ensure!(reserved.insert(name.clone()), "duplicate job name {name}");
        ensure!(
            !case.test.trim().is_empty()
                && case.test.len() <= 4096
                && !case.test.chars().any(char::is_control),
            "{name}: invalid test selector"
        );
        ensure!(
            selectors.insert(&case.test),
            "{suite}: duplicate test selector"
        );
        ensure!(
            case.inputs.iter().all(|p| p == "." || path_ok(p)),
            "{name}: invalid case input path"
        );
        names.push(name);
    }
    Ok(names)
}

// Account for both dimensions of a suite depending on another suite. Bound
// copied strings as well as counts before materializing any expanded graph.
fn charge(left: &mut usize, entries: usize, copies: usize, what: &str) -> Result<()> {
    *left = left
        .checked_sub(entries.saturating_mul(copies))
        .with_context(|| format!("expanded pipeline exceeds {what} limit"))?;
    Ok(())
}

pub(crate) fn expand(
    pipeline: &mut Pipeline,
    repo: &Repository,
) -> Result<BTreeMap<String, Vec<String>>> {
    let mut suites = BTreeMap::new();
    let mut remaining = MAX_JOBS
        .checked_sub(pipeline.jobs.len())
        .context("too many jobs")?;
    if pipeline
        .jobs
        .values()
        .all(|job| job.cases.is_empty() && job.discover.is_none() && job.shards.is_none())
    {
        return Ok(suites);
    }

    // Only replace the pipeline after the complete expansion succeeds.
    let mut templates = pipeline.jobs.clone();
    let mut assignments = BTreeMap::new();
    let mut reserved: BTreeSet<_> = templates.keys().cloned().collect();
    for (name, job) in &mut templates {
        if let Some(discover) = job.discover.take() {
            ensure!(job.cases.is_empty(), "{name}: use either cases or discover");
            job.cases = discover.collect(repo, name, remaining + 1)?;
        }
        if !job.cases.is_empty() {
            remaining = remaining
                .checked_sub(job.cases.len() - 1)
                .with_context(|| format!("{name}: expansion exceeds {MAX_JOBS} jobs"))?;
            let mut ids = members(name, job, &mut reserved)?;
            if let Some(shards) = job.shards.take() {
                let groups = shards.assign(&job.cases)?;
                ids.clear();
                for part in 1..=groups.len() {
                    let child = format!("{name}__shard_{part}");
                    ensure!(
                        name_ok(&child) && reserved.insert(child.clone()),
                        "{name}: duplicate or overlong shard name {child}"
                    );
                    ids.push(child);
                }
                assignments.insert(name.clone(), (groups, shards.batch));
            }
            suites.insert(name.clone(), ids);
        } else {
            ensure!(
                job.shards.is_none(),
                "{name}: shards require cases or discover"
            );
        }
    }

    let mut jobs = BTreeMap::new();
    let (mut inputs, mut needs, mut bytes) = (MAX_INPUTS, MAX_NEEDS, MAX_BYTES);
    for (name, mut job) in templates {
        // Remove the list before cloning, avoiding quadratic copies and
        // keeping unselected sibling cases out of each job's metadata.
        let cases = std::mem::take(&mut job.cases);
        let copies = suites.get(&name).map_or(1, Vec::len);
        charge(&mut inputs, job.inputs.len(), copies, "input count")?;
        charge(
            &mut inputs,
            job.exclude_inputs.len(),
            copies,
            "exclusion count",
        )?;
        charge(&mut bytes, serde_json::to_vec(&job)?.len(), copies, "size")?;
        for parent in std::mem::take(&mut job.needs) {
            let deps = suites
                .get(&parent)
                .map_or(std::slice::from_ref(&parent), Vec::as_slice);
            charge(&mut needs, deps.len(), copies, "dependency count")?;
            job.needs.extend_from_slice(deps);
        }
        if cases.is_empty() {
            jobs.insert(name, job);
            continue;
        }
        if let Some((groups, batch)) = assignments.remove(&name) {
            for (group, child) in groups.into_iter().zip(&suites[&name]) {
                for &i in &group.indexes {
                    let case = &cases[i];
                    charge(&mut inputs, case.inputs.len(), 1, "input count")?;
                    charge(&mut bytes, serde_json::to_vec(case)?.len(), 1, "size")?;
                }
                let member = shard(job.clone(), &cases, group, batch);
                ensure!(
                    member.command.len() < 128 * 1024,
                    "{child}: shard command too long, increase shard count"
                );
                charge(
                    &mut bytes,
                    member.command.len() - job.command.len(),
                    1,
                    "size",
                )?;
                jobs.insert(child.clone(), member);
            }
            continue;
        }
        for (case, child) in cases.into_iter().zip(&suites[&name]) {
            charge(&mut inputs, case.inputs.len(), 1, "input count")?;
            charge(&mut bytes, serde_json::to_vec(&case)?.len(), 1, "size")?;
            let selector = case.test.replace('\'', "'\\''");
            let mut member = job.clone();
            member.inputs.extend(case.inputs);
            member.command = format!("export ZIPCI_TEST='{selector}'\n{}", job.command);
            jobs.insert(child.clone(), member);
        }
    }
    pipeline.jobs = jobs;
    Ok(suites)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Blob, Entry};
    use std::process::Command;

    fn repository(paths: &[&str]) -> Repository {
        let mut tree: Vec<_> = paths
            .iter()
            .map(|path| Blob {
                kind: "file".into(),
                entry: Entry {
                    path: (*path).into(),
                    size: 1,
                    executable: false,
                },
                oid: "cafe".into(),
            })
            .collect();
        tree.sort_by(|a, b| a.entry.path.cmp(&b.entry.path));
        Repository {
            path: "unused".into(),
            commit: "unused".into(),
            tree,
            readers: Default::default(),
        }
    }

    fn discover() -> Pipeline {
        toml::from_str(
            r#"
            [jobs.unit]
            inputs = ["shared"]
            cache = true
            command = 'run "$ZIPCI_TEST"'
            discover = { dir = "tests", suffix = ".test.js" }
        "#,
        )
        .unwrap()
    }

    #[test]
    fn sharded_execution_quotes_selectors_keeps_outputs_and_propagates_failures() -> Result<()> {
        let mut p: Pipeline = toml::from_str(
            r#"
            [jobs.unit]
            inputs = ["common"]
            cache = true
            command = '''printf '%s' "$ZIPCI_TEST" > "$ZIPCI_OUT/value"
if [ "$ZIPCI_TEST" = "early" ]; then exit 7; fi'''
            cases = [
              {name = "first", test = "early", inputs = ["a"]},
              {name = "last", test = "O'Brien:$(touch hacked); $HOME", inputs = ["b"]},
            ]
            shards = {count = 1}
            [jobs.report]
            command = "publish"
            inputs = []
            needs = ["unit"]
        "#,
        )?;
        let repo = repository(&["common", "a", "b"]);
        let suites = expand(&mut p, &repo)?;
        assert_eq!(suites["unit"], ["unit__shard_1"]);
        assert_eq!(p.jobs["report"].needs, ["unit__shard_1"]);
        let group = &p.jobs["unit__shard_1"];
        assert_eq!(group.inputs, ["a", "b", "common"]);
        assert!(group.shards.is_none() && group.cases.is_empty());
        let dir = tempfile::tempdir()?;
        let status = Command::new("/bin/sh")
            .args(["-ec", &group.command])
            .current_dir(dir.path())
            .env("ZIPCI_OUT", dir.path())
            .status()?;
        assert_eq!(status.code(), Some(7));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("first/value"))?,
            "early"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("last/value"))?,
            "O'Brien:$(touch hacked); $HOME"
        );
        assert!(!dir.path().join("hacked").exists());
        Ok(())
    }

    #[test]
    fn batch_passes_each_selector_once_and_preserves_exit_status() -> Result<()> {
        let mut p: Pipeline = toml::from_str(
            r#"
            [jobs.unit]
            inputs = ["common"]
            cache = true
            command = '''printf '%s\n' "$#" "$@" >> "$ZIPCI_OUT/run"
exit 9'''
            cases = [
              {name = "z", test = "O'Brien:$(touch hacked); $HOME", inputs = ["z"]},
              {name = "a", test = "-a *", inputs = ["a","common"]},
            ]
            shards = {count = 1, batch = true}
            [jobs.report]
            command = "publish"
            inputs = []
            needs = ["unit"]
        "#,
        )?;
        let repo = repository(&["common", "a", "z"]);
        expand(&mut p, &repo)?;
        assert_eq!(p.jobs["report"].needs, ["unit__shard_1"]);
        let group = &p.jobs["unit__shard_1"];
        assert_eq!(group.inputs, ["a", "common", "z"]);
        let dir = tempfile::tempdir()?;
        let status = Command::new("/bin/sh")
            .args(["-ec", &group.command])
            .current_dir(dir.path())
            .env("ZIPCI_OUT", dir.path())
            .status()?;
        assert_eq!(status.code(), Some(9));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("run"))?,
            "2\n-a *\nO'Brien:$(touch hacked); $HOME\n"
        );
        assert!(!dir.path().join("hacked").exists());
        Ok(())
    }

    #[test]
    fn batch_requires_quoted_arguments_and_no_individual_selector() -> Result<()> {
        for command in [
            "test",
            "run $@",
            "run \"$ZIPCI_TEST\"",
            "run \"$@\" \"$ZIPCI_TEST\"",
        ] {
            let mut pipeline: Pipeline = toml::from_str(&format!(
                r#"
                [jobs.unit]
                cache = true
                inputs = []
                command = '{command}'
                cases = [{{ name = "a", test = "one" }}]
                shards = {{ count = 1, batch = true }}
                "#
            ))?;
            let err = expand(&mut pipeline, &repository(&[])).unwrap_err();
            assert!(err.to_string().contains("batch command"), "{err}");
        }
        Ok(())
    }

    #[test]
    fn assignment_is_deterministic_bounded_and_covers_each_case_once() -> Result<()> {
        let cases: Vec<Case> = (0..97)
            .map(|i| Case {
                name: format!("case_{i}"),
                test: i.to_string(),
                inputs: vec![],
            })
            .collect();
        let mut costs = Shards {
            count: 0,
            batch: false,
            timings_ms: BTreeMap::from([
                ("case_0".into(), 300),
                ("case_1".into(), 20),
                ("case_2".into(), 40),
                ("stale".into(), 1000),
            ]),
        };
        assert!(costs.assign(&cases).is_err());
        for count in 1..=64 {
            costs.count = count;
            let bins = costs.assign(&cases)?;
            assert_eq!(bins.len(), count);
            assert!(bins.iter().all(|bin| !bin.indexes.is_empty()));
            assert_eq!(
                bins.iter().map(|b| b.estimate_ms).sum::<u64>(),
                300 + 20 + 40 + 94 * 40
            );
            let mut ids = bins
                .iter()
                .flat_map(|b| b.indexes.iter().copied())
                .collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, (0..97).collect::<Vec<_>>());
        }
        assert_eq!(costs.assign(&cases[..3])?.len(), 3);
        costs.count = 65;
        assert!(costs.assign(&cases).is_err());
        costs.count = 2;
        costs.timings_ms.insert("case_0".into(), 0);
        assert!(costs.assign(&cases).is_err());
        Ok(())
    }

    #[test]
    fn explicit_case_inputs_quoting_and_fan_in() -> Result<()> {
        let mut p: Pipeline = toml::from_str(
            r#"
            [jobs.build]
            command = "build"
            inputs = ["src"]
            [jobs.unit]
            command = '''printf '%s' "$ZIPCI_TEST"'''
            inputs = ["shared"]
            cache = true
            profile = "fast"
            slots = 2
            needs = ["build"]
            cases = [
              {name = "one", test = "O'Brien $(printf wrong); $HOME", inputs = ["a"]},
              {name = "two", test = "module::test_b", inputs = ["b"]},
            ]
            [jobs.report]
            command = "publish"
            inputs = []
            needs = ["build", "unit"]
        "#,
        )?;
        let repo = repository(&["shared", "a", "b"]);
        let suites = expand(&mut p, &repo)?;
        assert_eq!(suites["unit"], ["unit__one", "unit__two"]);
        assert_eq!(p.jobs["report"].needs, ["build", "unit__one", "unit__two"]);
        assert!(!p.jobs.contains_key("unit"));
        let one = &p.jobs["unit__one"];
        assert!(one.cases.is_empty() && one.discover.is_none());
        assert_eq!(one.needs, ["build"]);
        assert_eq!(one.profile.as_deref(), Some("fast"));
        assert_eq!(one.slots, 2);
        assert!(one.cache);
        assert_eq!(one.inputs, ["shared", "a"]);
        assert_eq!(p.jobs["unit__two"].inputs, ["shared", "b"]);
        let output = Command::new("/bin/sh")
            .args(["-ec", &one.command])
            .output()?;
        assert!(output.status.success());
        assert_eq!(output.stdout, b"O'Brien $(printf wrong); $HOME");
        Ok(())
    }

    #[test]
    fn recursive_discovery_is_sorted_selective_and_stable_across_insertions() -> Result<()> {
        let files = [
            "tests/b/same.test.js",
            "tests/a/same.test.js",
            "tests2/c.test.js",
            "tests/c.test.js.disabled",
            "shared",
        ];
        let mut p = discover();
        let suites = expand(&mut p, &repository(&files))?;
        let ids = &suites["unit"];
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert!(
            ids.iter()
                .all(|n| n.starts_with("unit__same_") && name_ok(n))
        );
        let first = &p.jobs[&ids[0]];
        assert_eq!(first.inputs, ["shared", "tests/a/same.test.js"]);
        assert!(
            first
                .command
                .starts_with("export ZIPCI_TEST='tests/a/same.test.js'\n")
        );
        assert_eq!(p.jobs[&ids[1]].inputs, ["shared", "tests/b/same.test.js"]);
        let mut more = files.to_vec();
        more.push("tests/0/other.test.js");
        let mut next = discover();
        let expanded = expand(&mut next, &repository(&more))?;
        assert_eq!(&expanded["unit"][1..], ids);
        for id in ids {
            assert_eq!(
                serde_json::to_value(&p.jobs[id])?,
                serde_json::to_value(&next.jobs[id])?
            );
        }
        Ok(())
    }

    #[test]
    fn yaml_suites_fan_out_and_rejoin() -> Result<()> {
        let mut p = Pipeline::from_file(
            "zipci.yml",
            r#"
tasks:
  a:
    run: 'prepare "$ZIPCI_TEST"'
    inputs: []
    cache: true
    cases:
      - {name: x, test: first}
      - {name: y, test: second}
  b:
    run: 'test "${ZIPCI_TEST}"'
    inputs: []
    cache: true
    needs: a
    discover: {dir: ".", suffix: ".spec"}
  report:
    run: summarize
    needs: b
"#,
        )?;
        let suites = expand(&mut p, &repository(&["b.spec", "nested/a.spec"]))?;
        assert_eq!(suites["b"].len(), 2);
        for child in &suites["b"] {
            assert_eq!(p.jobs[child].needs, ["a__x", "a__y"]);
        }
        assert_eq!(p.jobs["report"].needs, suites["b"]);
        Ok(())
    }

    #[test]
    fn invalid_cases_and_collisions_are_rejected() {
        let repo = repository(&["tests/a.test.js"]);
        for entry in [
            "[]",
            "[{name='x', test='a', typo=true}]",
            "[{name='x', test=''}]",
            "[{name='../x', test='a'}]",
            "[{name='x', test='a', inputs=['../x']}]",
            "[{name='x', test='a'},{name='x', test='b'}]",
            "[{name='x', test='a'},{name='y', test='a'}]",
            "[{name='x', test='a'}]\n[jobs.unit__x]\ncommand='true'\ninputs=[]",
            "[{name='x', test='a'}]\ndiscover={dir='tests',suffix='.js'}",
        ] {
            let text = format!(
                "[jobs.unit]\ncommand='run $ZIPCI_TEST'\ninputs=[]\ncache=true\ncases={entry}"
            );
            let result = toml::from_str::<Pipeline>(&text)
                .map_err(anyhow::Error::from)
                .and_then(|mut p| expand(&mut p, &repo));
            assert!(result.is_err(), "{entry}");
        }
        for command in [
            "test",
            "echo ZIPCI_TEST",
            "run $ZIPCI_TESTER",
            "run $ZIPCI_TEST_2",
        ] {
            let mut p = discover();
            p.jobs.get_mut("unit").unwrap().command = command.into();
            assert!(expand(&mut p, &repo).is_err());
        }
        let mut p = discover();
        p.jobs.get_mut("unit").unwrap().cache = false;
        assert!(expand(&mut p, &repo).is_err());
    }

    #[test]
    fn missing_or_unsafe_discovery_fails_closed() {
        for path in [
            "other/a.test.js",
            "tests/../a.test.js",
            "tests/a\nb.test.js",
        ] {
            assert!(expand(&mut discover(), &repository(&[path])).is_err());
        }
        let mut repo = repository(&["tests/a.test.js"]);
        for (dir, suffix) in [
            ("../tests", ".js"),
            (".", ""),
            ("tests", "*.js"),
            ("tests", "/a.test.js"),
        ] {
            let mut p = discover();
            p.jobs.get_mut("unit").unwrap().discover = Some(Discover {
                dir: dir.into(),
                suffix: suffix.into(),
            });
            assert!(expand(&mut p, &repo).is_err());
        }
        repo.tree[0].kind = "120000".into();
        assert!(expand(&mut discover(), &repo).is_err());
    }

    #[test]
    fn expanded_graph_limits_apply_before_copying_jobs() {
        let paths: Vec<_> = (0..=MAX_JOBS)
            .map(|i| format!("tests/{i}.test.js"))
            .collect();
        let repo = repository(&paths.iter().map(String::as_str).collect::<Vec<_>>());
        let mut p = discover();
        assert!(expand(&mut p, &repo).is_err());
        assert!(p.jobs["unit"].discover.is_some());
        let mut repo = repo;
        repo.tree.pop();
        p.jobs.get_mut("unit").unwrap().inputs = vec!["shared".into(); MAX_INPUTS / MAX_JOBS + 1];
        assert!(
            expand(&mut p, &repo)
                .unwrap_err()
                .to_string()
                .contains("input count")
        );
        let mut p = discover();
        assert_eq!(expand(&mut p, &repo).unwrap()["unit"].len(), MAX_JOBS);
        repo.tree.truncate(513);
        let mut p = discover();
        let mut child = p.jobs["unit"].clone();
        child.needs.push("unit".into());
        p.jobs.insert("other".into(), child);
        assert!(
            expand(&mut p, &repo)
                .unwrap_err()
                .to_string()
                .contains("dependency count")
        );
    }
}
