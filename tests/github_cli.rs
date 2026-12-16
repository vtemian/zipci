use std::process::Command;

#[test]
fn signed_github_workflow() {
    // Embed the offline fixture for cross-built test executables on a worker.
    let binary =
        std::env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into());
    let status = Command::new("python3")
        .args(["-IB", "-c", include_str!("github_cli.py")])
        .arg(binary)
        .status()
        .expect("running GitHub fixture with python3");
    assert!(status.success());
}
