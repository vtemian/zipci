// Run the example's actual shell commands without external tools or KVM.
use anyhow::Result;
use std::{fs, process::Command};

#[test]
fn shared_orders_are_deterministic_and_checked_by_both_consumers() -> Result<()> {
    let pipeline: toml::Value =
        toml::from_str(include_str!("../examples/shared-fixtures/zipci.toml"))?;
    let jobs = &pipeline["jobs"];
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let run = |name: &str| -> Result<bool> {
        let job = &jobs[name];
        assert_eq!(job["cache"].as_bool(), Some(true));
        assert!(job["inputs"].as_array().unwrap().is_empty());
        fs::create_dir_all(root.join(name))?;
        let status = Command::new("/bin/sh")
            .current_dir(root)
            .env_clear()
            .env("PATH", root.join("no-tools"))
            .env("ZIPCI_OUT", root.join(name))
            .env("ZIPCI_DEPS", root)
            .args(["-ec", job["command"].as_str().unwrap()])
            .status()?;
        Ok(status.success())
    };

    let csv = root.join("orders/orders.csv");
    for _ in 0..2 {
        assert!(run("orders")?);
        assert_eq!(fs::read_to_string(&csv)?, "1,125\n2,250\n3,375\n4,500\n");
    }
    for consumer in ["pricing", "billing"] {
        let needs = jobs[consumer]["needs"].as_array().unwrap();
        assert_eq!(needs.as_slice(), [toml::Value::from("orders")]);
        assert!(run(consumer)?);
    }

    // A shifted row price can preserve the invoice total.
    fs::write(&csv, "1,126\n2,249\n3,375\n4,500\n")?;
    assert!(!run("pricing")?);
    assert!(run("billing")?);
    fs::write(&csv, "")?;
    assert!(!run("pricing")?);
    assert!(!run("billing")?);
    Ok(())
}
