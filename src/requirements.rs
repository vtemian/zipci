//! Best-effort guest prerequisites. Never invoke a shell or resolve repository
//! paths here. Only literal executable names on the worker probe list can leave
//! this module. Dynamic commands and the contents of scripts need review.
use crate::Pipeline;
use std::collections::BTreeSet;

// These names are also embedded in the fixed worker smoke test.
pub(crate) const ALLOWLIST: &[&str] = &[
    "bash",
    "bun",
    "cargo",
    "cat",
    "cc",
    "clang",
    "cmake",
    "composer",
    "curl",
    "docker",
    "dotnet",
    "env",
    "gcc",
    "git",
    "go",
    "grep",
    "java",
    "javac",
    "make",
    "mvn",
    "node",
    "npm",
    "npx",
    "pg_isready",
    "php",
    "pip",
    "pip3",
    "pnpm",
    "pre-commit",
    "psql",
    "pytest",
    "python",
    "python3",
    "redis-cli",
    "redis-server",
    "ruby",
    "ruff",
    "rustc",
    "sh",
    "sha256sum",
    "sort",
    "uv",
    "yarn",
];

pub(crate) fn tools(pipeline: &Pipeline) -> BTreeSet<String> {
    // All jobs start through /bin/sh, even ones that only use builtins.
    let mut found = BTreeSet::from(["sh".to_owned()]);
    for job in pipeline.jobs.values() {
        scan(&job.command, &mut found, 0);
    }
    found
}

fn record(word: &str, found: &mut BTreeSet<String>) {
    let name = ["/bin/", "/usr/bin/", "/usr/local/bin/"]
        .iter()
        .find_map(|dir| word.strip_prefix(dir))
        .unwrap_or(word);
    if ALLOWLIST.contains(&name) {
        found.insert(name.to_owned());
    }
}

fn command(words: &[String], found: &mut BTreeSet<String>, depth: usize) {
    let mut words = words.iter().map(String::as_str);
    while let Some(word) = words.next() {
        match word {
            "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "!" | "{" | "exec"
            | "command" => continue,
            "env" | "/usr/bin/env" | "/bin/env" => record(word, found),
            "-i" | "--ignore-environment" | "--" => continue,
            _ if word.contains('=') => continue,
            "sh" | "/bin/sh" | "bash" | "/bin/bash" | "/usr/bin/bash" if depth < 3 => {
                record(word, found);
                // Unwrap the literal interpreter invocation emitted by the
                // Actions importer, including explicit Bash's pipefail option.
                while let Some(arg) = words.next() {
                    match arg {
                        "-c" | "-ec" | "-ce" | "-lc" => {
                            if let Some(script) = words.next() {
                                scan(script, found, depth + 1);
                            }
                            break;
                        }
                        "-o" | "-eo" => {
                            words.next();
                        }
                        _ if arg.starts_with('-') => continue,
                        _ => break,
                    }
                }
                break;
            }
            _ => {
                record(word, found);
                break;
            }
        }
    }
}

fn scan(script: &str, found: &mut BTreeSet<String>, depth: usize) {
    let mut chars = script.chars();
    let mut quote = None;
    let mut word = String::new();
    let mut words = Vec::new();
    while let Some(c) = chars.next() {
        let rest = chars.as_str();
        match c {
            _ if quote == Some(c) => quote = None,
            _ if quote == Some('\'') => word.push(c),
            '\\' => {
                if let Some(next) = chars.next().filter(|n| *n != '\n') {
                    word.push(next);
                }
            }
            '$' if rest.starts_with('(') => {
                // In particular, baked tool checks use "$(node --version)".
                if let Some(first) = rest[1..].trim_start().split([' ', '\t', '\n', ')']).next() {
                    record(first, found);
                }
                word.push(c);
            }
            _ if quote.is_some() => word.push(c),
            '\'' | '"' => quote = Some(c),
            '#' if word.is_empty() => {
                chars.by_ref().take_while(|c| *c != '\n').for_each(drop);
                command(&words, found, depth);
                words.clear();
            }
            '<' if rest.starts_with('<') => {
                // Don't treat a here-document body as commands.
                if !word.is_empty() {
                    words.push(word);
                }
                command(&words, found, depth);
                return;
            }
            ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')' => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                if !matches!(c, ' ' | '\t' | '\r') {
                    command(&words, found, depth);
                    words.clear();
                }
            }
            _ => word.push(c),
        }
    }
    if quote.is_none() {
        if !word.is_empty() {
            words.push(word);
        }
        command(&words, found, depth);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    #[test]
    fn probe_names_are_safe_distinct_shell_words() {
        assert!(ALLOWLIST.len() <= 64);
        assert!(ALLOWLIST.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(ALLOWLIST.iter().all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        }));
    }

    #[test]
    fn command_positions_only() -> Result<()> {
        let p = Pipeline::parse(
            r#"
[jobs.test]
inputs = []
command = '''
# bash -c 'go build'
VALUE='npm; mvn' /usr/bin/python3 -m pytest && cargo test | sort
printf '%s' '$(docker run)' "git && curl"
./private/bin/java --token never-display-this
cat <<EOF
node script.js
EOF
'''
"#,
        )?;
        assert_eq!(
            tools(&p).into_iter().collect::<Vec<_>>(),
            ["cargo", "cat", "python3", "sh", "sort"]
        );
        Ok(())
    }

    #[test]
    fn reads_imported_shell_wrappers_and_baked_checks() -> Result<()> {
        let text = r#"
env:
  DEMO: "don't run $(docker build)"
jobs:
  checks:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/setup-node@v4
        with: {node-version: 22.1.0}
      - run: |
          echo 'just an argument: go'
          npm ci && npm test
          python3 -m unittest
        shell: bash
        working-directory: project
      - run: make test
        shell: sh
"#;
        let p = Pipeline::parse(&crate::workflow::import(text, true, false)?)?;
        assert_eq!(
            tools(&p).into_iter().collect::<Vec<_>>(),
            ["bash", "env", "make", "node", "npm", "python3", "sh"]
        );
        Ok(())
    }
}
