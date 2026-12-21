//! Secret values use a private, bounded frame outside the command, input
//! manifest and cache. No Debug, Display or general serialization impl.
mod store;
pub use store::load;

use aho_corasick::AhoCorasick;
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::BTreeSet,
    io::{Read, Write},
};

pub const VERSION: u32 = 2;
pub const READY: &[u8] = b"ZIPCI_SECRETS 1\n";
const MAX_KEYS: usize = 16;
const MAX_VALUE: usize = 4096;

pub fn validate(names: &[String]) -> Result<()> {
    ensure!(names.len() <= MAX_KEYS, "too many secret names");
    let mut seen = BTreeSet::new();
    for name in names {
        ensure!(
            (1..=64).contains(&name.len())
                && name.as_bytes()[0].is_ascii_uppercase()
                && name
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                && !["ZIPCI_", "LD_", "DYLD_", "LC_", "BASH_"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
                && !matches!(
                    name.as_str(),
                    "HOME"
                        | "PATH"
                        | "SHELL"
                        | "SHLVL"
                        | "IFS"
                        | "PWD"
                        | "OLDPWD"
                        | "CDPATH"
                        | "TMPDIR"
                        | "TMP"
                        | "TEMP"
                        | "ENV"
                        | "LANG"
                        | "LANGUAGE"
                        | "SHELLOPTS"
                        | "BASHOPTS"
                        | "PS4"
                        | "GLOBIGNORE"
                )
                && seen.insert(name),
            "invalid, reserved or duplicate secret name"
        );
    }
    Ok(())
}

pub struct Values {
    pairs: Vec<(String, String)>,
    matcher: AhoCorasick,
}

impl Values {
    pub fn new(pairs: Vec<(String, String)>) -> Result<Self> {
        ensure!(!pairs.is_empty(), "missing secrets");
        validate(&pairs.iter().map(|(key, _)| key.clone()).collect::<Vec<_>>())?;
        ensure!(
            pairs.iter().all(|(_, v)| (1..=MAX_VALUE).contains(&v.len())
                && v.chars()
                    .all(|c| !c.is_control() || matches!(c, '\n' | '\t'))),
            "invalid secret value"
        );
        let matcher = AhoCorasick::new(pairs.iter().map(|(_, v)| v.as_bytes()))
            .map_err(|_| anyhow!("cannot initialize secret filter"))?;
        Ok(Self { pairs, matcher })
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn inject(&self, command: &mut std::process::Command) {
        command.envs(self.pairs.iter().map(|(key, value)| (key, value)));
    }

    pub fn handshake(&self, stream: &mut (impl Read + Write)) -> Result<()> {
        let mut ack = [0; READY.len()];
        stream.read_exact(&mut ack)?;
        ensure!(ack == READY, "guest does not support protected jobs");
        self.send(stream)
    }

    pub fn send(&self, output: &mut impl Write) -> Result<()> {
        output.write_all(&[self.pairs.len() as u8])?;
        for (key, value) in &self.pairs {
            output.write_all(&[key.len() as u8])?;
            output.write_all(&(value.len() as u16).to_be_bytes())?;
            output.write_all(key.as_bytes())?;
            output.write_all(value.as_bytes())?;
        }
        output.flush()?;
        Ok(())
    }

    pub fn receive(input: &mut impl Read) -> Result<Self> {
        fn string(input: &mut impl Read, len: usize) -> Result<String> {
            let mut buf = vec![0; len];
            input.read_exact(&mut buf)?;
            String::from_utf8(buf).map_err(|_| anyhow!("invalid secret encoding"))
        }
        let mut count = [0];
        input.read_exact(&mut count)?;
        ensure!(
            (1..=MAX_KEYS).contains(&(count[0] as usize)),
            "invalid secret count"
        );
        let mut pairs = Vec::new();
        for _ in 0..count[0] {
            let mut sizes = [0; 3];
            input.read_exact(&mut sizes)?;
            let len = u16::from_be_bytes([sizes[1], sizes[2]]) as usize;
            ensure!(
                (1..=64).contains(&sizes[0]) && (1..=MAX_VALUE).contains(&len),
                "invalid secret frame"
            );
            pairs.push((string(input, sizes[0] as usize)?, string(input, len)?));
        }
        Self::new(pairs)
    }

    // Independently validate the receiver's byte stream before each write.
    // The guest may have changed a file after its own preflight.
    pub fn allows(&self, path: &str) -> bool {
        !self.matcher.is_match(path.as_bytes())
    }

    pub fn checked<'a>(&'a self, input: &'a mut impl Read) -> impl Read + 'a {
        struct Guard<'a, R> {
            matcher: &'a AhoCorasick,
            tail: Vec<u8>,
            reader: R,
        }
        impl<R: Read> Read for Guard<'_, R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.reader.read(buf)?;
                self.tail.extend_from_slice(&buf[..n]);
                if self.matcher.is_match(&self.tail) {
                    return Err(std::io::Error::other("protected artifact rejected"));
                }
                let used = self
                    .tail
                    .len()
                    .saturating_sub(self.matcher.max_pattern_len() - 1);
                self.tail.drain(..used);
                Ok(n)
            }
        }
        Guard {
            matcher: &self.matcher,
            tail: vec![],
            reader: input,
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn safe_outputs(&self, root: &std::path::Path) -> bool {
        crate::wire::scan(root).is_ok_and(|entries| {
            entries.iter().all(|e| {
                !self.matcher.is_match(e.path.as_bytes())
                    && std::fs::File::open(root.join(&e.path))
                        .is_ok_and(|f| self.matcher.stream_find_iter(f).next().is_none())
            })
        })
    }
}

// Keep the longest potential split match in memory. Search all overlapping
// occurrences so a shorter value cannot expose the suffix of a longer one.
pub struct Redactor<'a> {
    matcher: &'a AhoCorasick,
    pending: Vec<u8>,
    covered: usize,
}

impl<'a> Redactor<'a> {
    pub fn new(keys: &'a Values) -> Self {
        Self {
            matcher: &keys.matcher,
            pending: vec![],
            covered: 0,
        }
    }

    pub fn push(&mut self, input: &[u8], end: bool) -> Vec<u8> {
        self.pending.extend_from_slice(input);
        let n = if end {
            self.pending.len()
        } else {
            self.pending
                .len()
                .saturating_sub(self.matcher.max_pattern_len() - 1)
        };
        let mut spans = vec![0; n];
        for found in self.matcher.find_overlapping_iter(&self.pending) {
            if let Some(span) = spans.get_mut(found.start()) {
                *span = found.end().max(*span);
            }
        }
        let mut out = Vec::with_capacity(n);
        for (i, end) in spans.into_iter().enumerate() {
            if i >= self.covered {
                if end > i {
                    out.extend_from_slice(b"***");
                } else {
                    out.push(self.pending[i]);
                }
            }
            self.covered = self.covered.max(end);
        }
        self.covered = self.covered.saturating_sub(n);
        self.pending.drain(..n);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn hide_overlapping_values_at_every_split_including_one_byte_frames() -> Result<()> {
        let v = Values::new(vec![
            ("A".into(), "fixture".into()),
            ("B".into(), "fixt".into()),
            ("C".into(), "tures".into()),
        ])?;
        let text = b"before fixtures after fixture";
        for width in 1..=text.len() {
            let mut r = Redactor::new(&v);
            let mut out = Vec::new();
            for chunk in text.chunks(width) {
                out.extend(r.push(chunk, false));
                assert!(r.pending.len() < 7);
            }
            out.extend(r.push(&[], true));
            assert_eq!(out, b"before *** after ***");
        }
        Ok(())
    }

    #[test]
    fn legacy_guests_never_receive_values() -> Result<()> {
        use std::{net::Shutdown, os::unix::net::UnixStream};
        let (mut client, mut guest) = UnixStream::pair()?;
        guest.write_all(b"old guest")?;
        guest.shutdown(Shutdown::Write)?;
        let v = Values::new(vec![("KEY".into(), "fixture".into())])?;
        assert!(v.handshake(&mut client).is_err());
        drop(client);
        assert_eq!(guest.read(&mut [0])?, 0);
        Ok(())
    }

    #[test]
    fn receive_filter_stops_a_split_secret_before_writing_it() -> Result<()> {
        let v = Values::new(vec![("KEY".into(), "fixture".into())])?;
        let mut bytes = &b"fixture"[..];
        let mut checked = v.checked(&mut bytes);
        checked.read_exact(&mut [0; 3])?;
        assert!(checked.read_exact(&mut [0; 4]).is_err());
        assert!(!v.allows("name-fixture.xml"));
        Ok(())
    }

    #[test]
    fn both_pipeline_formats_restrict_secret_jobs() -> Result<()> {
        let toml = "[jobs.deploy]\ncommand='true'\ninputs=[]\nsecrets=['API_TOKEN']";
        let yaml = "tasks:\n  deploy:\n    run: 'true'\n    inputs: []\n    secrets: [API_TOKEN]\n";
        for (path, text) in [("zipci.toml", toml), ("zipci.yml", yaml)] {
            let pipeline = crate::Pipeline::from_file(path, text)?;
            assert_eq!(pipeline.jobs["deploy"].secrets, ["API_TOKEN"]);
        }
        for option in ["cache=true", "batch_group='deploy'", "auto_inputs=true"] {
            assert!(crate::Pipeline::parse(&format!("{toml}\n{option}")).is_err());
        }
        for name in [
            "",
            "key",
            "0TOKEN",
            "A-B",
            "../KEY",
            "PATH",
            "ZIPCI_OUT",
            "LD_PRELOAD",
            "BASH_ENV",
            "TOKEN','TOKEN",
        ] {
            assert!(crate::Pipeline::parse(&toml.replace("API_TOKEN", name)).is_err());
        }
        Ok(())
    }

    #[test]
    fn bounded_secret_frames_reject_malformed_data() -> Result<()> {
        for bytes in [
            &[0][..],
            &[17],
            &[1, 0, 0, 1],
            &[1, 1, 16, 1],
            &[1, 1, 0, 2, b'A', b'x'],
        ] {
            assert!(Values::receive(&mut &bytes[..]).is_err());
        }
        let mut frame = vec![];
        Values::new(vec![("KEY".into(), "fixture".into())])?.send(&mut frame)?;
        let decoded = Values::receive(&mut &frame[..])?;
        assert!(decoded.matcher.is_match("fixture"));
        Ok(())
    }

    #[test]
    fn detect_literal_values_in_names_and_across_binary_reads() -> Result<()> {
        let v = Values::new(vec![("KEY".into(), "fixture".into())])?;
        let root = tempfile::tempdir()?;
        let path = root.path().join("safe");
        let mut data = vec![255; 65534];
        fs::write(&path, &data)?;
        assert!(v.safe_outputs(root.path()));
        data.extend_from_slice(b"fixture");
        fs::write(&path, data)?;
        assert!(!v.safe_outputs(root.path()));
        fs::remove_file(path)?;
        fs::write(root.path().join("fixture.txt"), "")?;
        assert!(!v.safe_outputs(root.path()));
        Ok(())
    }
}
