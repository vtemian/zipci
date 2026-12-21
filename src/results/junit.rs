//! Only report names, verdicts and durations. Runner output may contain secrets.
use super::{Artifact, MAX_PREVIOUS, read_file, scan};
use anyhow::{Context, Result, bail, ensure};
use quick_xml::{
    Reader,
    events::{BytesStart, Event},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs::File, path::PathBuf};

const MAX_XML: u64 = 2 << 20;
const MAX_INPUT: u64 = 8 << 20;
const MAX_CASES: usize = 4096;

#[derive(Serialize)]
pub(super) struct Case {
    job: String,
    path: String,
    suite: String,
    class: String,
    name: String,
    duration_ms: u64,
    status: &'static str,
    history: Vec<&'static str>,
    flaky: bool,
}

// The report path includes the job. Repeated identifiers in a single attempt
// are ambiguous (e.g. parameterized tests without distinct names).
type Key<'a> = (&'a str, &'a str, &'a str, &'a str);

impl Case {
    fn key(&self) -> Key<'_> {
        (&self.path, &self.suite, &self.class, &self.name)
    }
}

fn observations(cases: &[Case]) -> BTreeMap<Key<'_>, Option<&'static str>> {
    let mut statuses = BTreeMap::new();
    for case in cases {
        statuses
            .entry(case.key())
            .and_modify(|status| *status = None)
            .or_insert(Some(case.status));
    }
    statuses
}

pub(super) fn history(cases: &mut [Case], previous: &[PathBuf], warnings: &mut Vec<String>) {
    if previous.is_empty() {
        return;
    }
    if previous.len() > MAX_PREVIOUS {
        warnings.push(format!(
            "Compared only the first {MAX_PREVIOUS} previous attempts."
        ));
    }
    let unique = {
        let now = observations(cases);
        cases
            .iter()
            .map(|case| now[&case.key()].is_some())
            .collect::<Vec<_>>()
    };
    let mut incomplete = false;
    for dir in previous.iter().take(MAX_PREVIOUS) {
        let Ok((_, old_cases, issues)) = scan(dir) else {
            incomplete = true;
            continue;
        };
        incomplete |= !issues.is_empty();
        let statuses = observations(&old_cases);
        for (case, distinct) in cases.iter_mut().zip(&unique) {
            if !distinct {
                continue;
            }
            if let Some(Some(status)) = statuses.get(&case.key()) {
                case.history.push(*status);
            }
        }
    }
    if incomplete {
        warnings.push("Some previous reports could not be fully read.".into());
    }
    for case in cases {
        let seen = |s| case.status == s || case.history.contains(&s);
        case.flaky = seen("passed") && seen("failed");
    }
}

pub(super) fn summary(cases: Vec<Case>) -> Value {
    let count = |status| cases.iter().filter(|case| case.status == status).count();
    json!({
        "total":cases.len(), "passed":count("passed"), "failed":count("failed"),
        "skipped":count("skipped"), "duration_ms":cases.iter().map(|case| case.duration_ms).sum::<u64>(),
        "flaky":cases.iter().filter(|case| case.flaky).count(), "cases":cases
    })
}

pub(super) fn collect(root: &File, files: &[Artifact], warnings: &mut Vec<String>) -> Vec<Case> {
    let mut remaining = MAX_INPUT;
    let mut cases = Vec::new();
    for (i, file) in files
        .iter()
        .filter(|a| a.path.to_ascii_lowercase().ends_with(".xml"))
        .enumerate()
    {
        if i >= 128 || cases.len() == MAX_CASES {
            warnings.push("JUnit file or test count limit reached.".into());
            break;
        }
        let limit = MAX_XML.min(remaining);
        if file.bytes > limit {
            warnings.push(format!("Skipped oversized XML file {}", file.path));
            continue;
        }
        let parsed = read_file(root, &file.path, limit).and_then(|data| {
            remaining -= data.len() as u64;
            parse(&data, file, MAX_CASES - cases.len())
        });
        match parsed {
            Ok(mut tests) => cases.append(&mut tests),
            Err(_) => warnings.push(format!(
                "Skipped invalid or over-limit XML file {}",
                file.path
            )),
        }
    }
    cases
}

fn fields(tag: &BytesStart<'_>) -> Result<[String; 3]> {
    let mut fields = Default::default();
    let [name, class, time]: &mut [String; 3] = &mut fields;
    for (i, attr) in tag.attributes().enumerate() {
        ensure!(i < 64, "too many attributes");
        let attr = attr?;
        let dest = match attr.key.as_ref() {
            b"name" => &mut *name,
            b"classname" => &mut *class,
            b"time" => &mut *time,
            _ => continue,
        };
        let value = attr.decode_and_unescape_value(tag.decoder())?;
        ensure!(value.len() <= 512, "long attribute");
        *dest = value.into_owned();
    }
    Ok(fields)
}

enum Frame {
    Suites,
    Suite(String),
    Case(Case),
    Other,
}

fn parse(data: &[u8], file: &Artifact, remaining: usize) -> Result<Vec<Case>> {
    let mut reader = Reader::from_str(std::str::from_utf8(data)?);
    reader.config_mut().expand_empty_elements = true;
    let mut seen = false;
    let mut stack = Vec::new();
    let mut cases = Vec::new();
    loop {
        match reader.read_event()? {
            Event::Start(tag) => {
                ensure!(stack.len() < 32, "XML too deep");
                let local = tag.local_name();
                let key = local.as_ref();
                if stack.is_empty() {
                    ensure!(!seen, "multiple XML roots");
                    if !matches!(key, b"testsuite" | b"testsuites") {
                        return Ok(Vec::new());
                    }
                    seen = true;
                }
                let frame = match (key, stack.last_mut()) {
                    (b"testsuites", None | Some(Frame::Suites)) => Frame::Suites,
                    (b"testsuite", None | Some(Frame::Suites | Frame::Suite(_))) => {
                        Frame::Suite(fields(&tag)?[0].clone())
                    }
                    (b"testcase", Some(Frame::Suite(suite))) => {
                        ensure!(cases.len() < remaining, "too many test cases");
                        let [name, class, time] = fields(&tag)?;
                        ensure!(!name.trim().is_empty(), "unnamed test case");
                        let seconds = if time.is_empty() {
                            0.0
                        } else {
                            time.parse::<f64>()?
                        };
                        ensure!((0.0..=31_536_000.0).contains(&seconds), "invalid duration");
                        Frame::Case(Case {
                            job: file.job.clone(),
                            path: file.path.clone(),
                            suite: suite.clone(),
                            class,
                            name,
                            duration_ms: (seconds * 1000.).round() as u64,
                            status: "passed",
                            history: Vec::new(),
                            flaky: false,
                        })
                    }
                    (b"error" | b"failure", Some(Frame::Case(case))) => {
                        case.status = "failed";
                        Frame::Other
                    }
                    (b"skipped", Some(Frame::Case(case))) => {
                        if case.status != "failed" {
                            case.status = "skipped";
                        }
                        Frame::Other
                    }
                    _ => Frame::Other,
                };
                stack.push(frame);
            }
            Event::End(_) => {
                if let Frame::Case(case) = stack.pop().context("unexpected end tag")? {
                    cases.push(case);
                }
            }
            Event::DocType(_) => bail!("DTD not supported"),
            Event::Text(text) if stack.is_empty() => {
                ensure!(text.iter().all(u8::is_ascii_whitespace), "outside root")
            }
            Event::Eof => {
                ensure!(seen && stack.is_empty(), "incomplete XML");
                return Ok(cases);
            }
            _ => {}
        }
    }
}
