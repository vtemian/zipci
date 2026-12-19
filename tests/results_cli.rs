use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

fn results(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zipci"));
    cmd.args(["server", "results", "--artifacts"]).arg(dir);
    cmd
}

fn report(dir: &Path) -> Value {
    let output = results(dir).arg("--json").output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn lists_and_downloads_only_private_regular_outputs() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("artifacts");
    assert_eq!(report(&dir)["artifacts"], json!([]));
    fs::create_dir_all(dir.join("unit/run"))?;
    let bytes = b"\0\xffpayload";
    fs::write(dir.join("unit/run/a file"), bytes)?;
    fs::File::create(dir.join("unit/b"))?.set_len(33 << 20)?;
    let listing = report(&dir);
    assert_eq!(
        listing["artifacts"],
        json!([
            {"job":"unit","path":"unit/b","bytes":33<<20,"downloadable":false},
            {"job":"unit","path":"unit/run/a file","bytes":bytes.len(),"downloadable":true}
        ])
    );
    let payload = results(&dir)
        .args(["--download", "unit/run/a file"])
        .output()?;
    assert!(payload.status.success());
    assert_eq!(payload.stdout, bytes);
    assert!(
        !results(&dir)
            .args(["--download", "unit/b"])
            .output()?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn unsafe_paths_and_link_swaps_cannot_expose_other_files() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("artifacts");
    fs::create_dir_all(dir.join("unit"))?;
    fs::write(temp.path().join("outside"), "hidden")?;
    fs::write(dir.join("unit/plain"), "ok")?;
    assert_eq!(report(&dir)["artifacts"][0]["path"], "unit/plain");
    fs::remove_file(dir.join("unit/plain"))?;
    symlink("../../outside", dir.join("unit/plain"))?;
    symlink("../..", dir.join("unit/sub"))?;
    fs::hard_link(temp.path().join("outside"), dir.join("unit/hard"))?;
    let listing = report(&dir);
    assert_eq!(listing["artifacts"], json!([]));
    assert!(!listing["warnings"].as_array().unwrap().is_empty());
    for name in [
        "unit/hard",
        "unit/plain",
        "unit/sub/outside",
        "unit/../../outside",
        "/etc/passwd",
        "unit//a",
        "unit/./b",
        r"unit\file",
    ] {
        let output = results(&dir).args(["--download", name]).output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    let alias = temp.path().join("alias");
    symlink(&dir, &alias)?;
    assert!(!results(&alias).output()?.status.success());
    Ok(())
}
