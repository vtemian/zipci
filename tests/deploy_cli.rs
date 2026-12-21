#[test]
fn deployments() {
    assert!(
        std::process::Command::new("python3")
            .args(["-IB", "-c", include_str!("deploy_cli.py")])
            .arg(env!("CARGO_BIN_EXE_zipci"))
            .status()
            .unwrap()
            .success()
    );
}
