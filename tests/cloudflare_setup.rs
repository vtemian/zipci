#[test]
fn plan_against_cloudflare() {
    let binary =
        std::env::var_os("ZIPCI_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_zipci").into());
    assert!(
        std::process::Command::new("python3")
            .args(["-IB", "-c", include_str!("cloudflare_setup.py")])
            .arg(binary)
            .status()
            .unwrap()
            .success()
    );
}
