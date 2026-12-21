//! Append a complete gzip member per block. A cursor always points between
//! members, so readers can reconnect without decompressing the whole run.
use super::{archive, jobs};
use anyhow::{Context, Result, ensure};
use flate2::{Compression, bufread::GzDecoder, write::GzEncoder};
use serde::Serialize;
use std::{
    fs::{self, File},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub(super) const EXPIRED: &str = "[Log expired under the repository retention policy]\n";
const BLOCK: usize = 32 * 1024;
const PAGE: usize = 128 * 1024;
const LIMIT: u64 = 16 * 1024 * 1024;

pub(super) fn attempt(state: &Path, id: u64) -> PathBuf {
    state.join("attempts").join(id.to_string())
}

fn path(state: &Path, id: u64, name: &str) -> Result<PathBuf> {
    ensure!(
        crate::name_ok(name) || name == "@runner",
        "invalid job name"
    );
    Ok(attempt(state, id).join("logs").join(format!("{name}.gz")))
}

pub(crate) fn emit(name: &str, text: &str) -> Result<()> {
    if let Some((state, id)) = jobs::context()? {
        append(&state, id, name, text)?;
    }
    Ok(())
}

pub(super) fn append(state: &Path, id: u64, name: &str, mut text: &str) -> Result<()> {
    let path = path(state, id, name)?;
    fs::create_dir_all(path.parent().unwrap())?;
    // One writer per (run, job), including a separate runner diagnostic stream.
    let mut file = File::options()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let mut bytes = file.metadata()?.len();
    while !text.is_empty() && bytes < LIMIT {
        let mut n = text.len().min(BLOCK);
        while !text.is_char_boundary(n) {
            n -= 1
        }
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&text.as_bytes()[..n])?;
        let data = encoder.finish()?;
        bytes += data.len() as u64;
        file.write_all(&data)?;
        if bytes >= LIMIT {
            let mut end = GzEncoder::new(Vec::new(), Compression::fast());
            end.write_all(b"\n[compressed log limit reached]\n")?;
            file.write_all(&end.finish()?)?;
        }
        text = &text[n..];
    }
    Ok(())
}

#[derive(Serialize, Debug)]
pub(super) struct Page {
    pub text: String,
    pub offset: u64,
    pub done: bool,
}

fn read(path: &Path, offset: u64, terminal: bool) -> Result<Page> {
    let mut page = Page {
        text: String::new(),
        offset,
        done: terminal,
    };
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound && offset == 0 => return Ok(page),
        Err(e) => return Err(e.into()),
    };
    let end = file.metadata()?.len();
    ensure!(offset <= end, "invalid log offset");
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(offset))?;
    while page.offset < end {
        let mut block = Vec::new();
        let result = GzDecoder::new(&mut reader)
            .take(BLOCK as u64 + 1)
            .read_to_end(&mut block);
        if matches!(&result,Err(e) if e.kind()==io::ErrorKind::UnexpectedEof) {
            if terminal {
                page.text.push_str("\n[interrupted log block]\n")
            }
            break;
        }
        result?;
        ensure!(block.len() <= BLOCK, "invalid log block");
        page.text.extend(
            std::str::from_utf8(&block)?
                .chars()
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t')),
        );
        page.offset = reader.stream_position()?;
        if page.text.len() >= PAGE {
            page.done = terminal && page.offset >= end;
            break;
        }
    }
    Ok(page)
}

pub(super) fn page(state: &Path, id: u64, name: &str, offset: u64) -> Result<Page> {
    let run = archive::detail(state, id)?;
    let terminal = !matches!(
        run["phase"].as_str(),
        Some("running" | "queued" | "cancelling")
    );
    let job = run["jobs"]
        .as_array()
        .context("missing jobs")?
        .iter()
        .find(|j| j["name"] == name);
    ensure!(
        name == "@runner" || job.is_some() || !terminal,
        "unknown job"
    );
    if run["data_expired"] == true {
        return Ok(Page {
            text: EXPIRED.into(),
            offset,
            done: true,
        });
    }
    let done = terminal
        || job.is_some_and(|j| !matches!(j["status"].as_str(), Some("running" | "pending")));
    read(&path(state, id, name)?, offset, done)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursor_survives_partial_writes_and_utf8_boundaries() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let p = path(root, 7, "unit")?;
        assert!(append(root, 7, "../x", "no").is_err());
        let msg = "界".repeat(PAGE);
        append(root, 7, "unit", &msg)?;
        let mut got = String::new();
        let mut cursor = 0;
        loop {
            let part = read(&p, cursor, true)?;
            got.push_str(&part.text);
            assert!(part.offset > cursor);
            cursor = part.offset;
            if part.done {
                break;
            }
        }
        assert_eq!(got, msg);
        append(root, 7, "unit", "more\x1b\n")?;
        let data = fs::read(&p)?;
        fs::write(&p, &data[..data.len() - 3])?;
        let partial = read(&p, cursor, false)?;
        assert!(partial.text.is_empty() && !partial.done);
        assert_eq!(partial.offset, cursor);
        fs::write(&p, data)?;
        assert_eq!(read(&p, cursor, true)?.text, "more\n");
        assert!(read(&p, u64::MAX, true).is_err());
        Ok(())
    }
}
