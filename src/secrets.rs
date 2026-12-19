//! Secret values use a private, bounded frame outside the command, input
//! manifest and cache. No Debug, Display or general serialization impl.
use aho_corasick::AhoCorasick;
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Write},
    path::Path,
    process::Command,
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

    pub fn inject(&self, command: &mut Command) {
        command.envs(self.pairs.iter().map(|(key, value)| (key, value)));
    }

    #[cfg(test)]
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

    pub fn safe_outputs(&self, root: &Path) -> bool {
        crate::wire::scan(root).is_ok_and(|entries| {
            entries.iter().all(|e| {
                !self.matcher.is_match(e.path.as_bytes())
                    && File::open(root.join(&e.path))
                        .is_ok_and(|f| self.matcher.stream_find_iter(f).next().is_none())
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
