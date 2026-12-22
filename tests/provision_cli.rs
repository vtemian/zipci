use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixListener,
    process::Command,
    thread,
};

#[test]
fn provision_only_committed_local_runs() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir.path())
            .args(["-c", "user.name=test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    let path = dir.path().join("zipci.yml");
    fs::write(
        &path,
        "environment:\n  python: '3.14'\ntasks:\n  test:\n    run: echo ok\n",
    )?;
    git(&["add", "zipci.yml"]);
    git(&["commit", "-qm", "test"]);
    let sha = git(&["rev-parse", "HEAD"]);
    fs::write(path, "invalid")?;
    let binary =
        std::env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into());
    let invoke = |args: &[&str]| {
        let out = Command::new(&binary)
            .current_dir(dir.path())
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert!(!out.status.success());
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["stage"].clone()
    };
    for bad in [
        "--connection",
        "--profile",
        "--profiles",
        "--workers",
        "--pipeline",
    ] {
        assert_eq!(
            invoke(&["run", "--provision", "tools", bad, "bogus"]),
            "options"
        );
    }
    assert_eq!(invoke(&["plan", "--provision", "tools"]), "options");
    assert_eq!(
        invoke(&["run", "--provision", "dependencies"]),
        "environment"
    );
    assert_eq!(
        invoke(&["run", "--provision", "unix:relative"]),
        "environment"
    );
    let socket = dir.path().join("provider");
    let mode = format!("unix:{}", socket.display());
    let listener = UnixListener::bind(socket)?;
    let server = thread::spawn(move || {
        for commit in ["wrong", &sha] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = String::new();
            stream.read_to_string(&mut raw).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&raw).unwrap(),
                json!({"schema":1,"commit":sha,"environment":{"python":"3.14"}})
            );
            let response = json!({"schema":1,"commit":commit,"profile":"/missing/profile.toml"});
            writeln!(stream, "{response}").unwrap();
        }
    });
    assert_eq!(invoke(&["run", "--provision", &mode]), "environment");
    assert_eq!(invoke(&["run", "--provision", &mode]), "worker");
    server.join().unwrap();
    Ok(())
}
