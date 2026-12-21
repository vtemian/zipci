//! Read-only preflight. Never start a VM, execute a profile binary, contact
//! a worker, or echo untrusted manifest contents in an error.
use crate::vm::Profile;
use anyhow::{Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::CString,
    fs::File,
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const USAGE: &str = "zipci doctor [--server] [--profile FILE] [--json]";
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Serialize)]
struct Check {
    name: &'static str,
    ok: bool,
    message: &'static str,
}

impl Check {
    fn new(name: &'static str, ok: bool, success: &'static str, fix: &'static str) -> Self {
        Self {
            name,
            ok,
            message: if ok { success } else { fix },
        }
    }
}

fn executable(path: &Path) -> bool {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: name is a live NUL-terminated string for the duration of access.
    path.is_file() && unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
}

fn available(program: &str) -> bool {
    env::var_os("PATH")
        .is_some_and(|paths| env::split_paths(&paths).any(|p| executable(&p.join(program))))
}

fn kvm_access() -> bool {
    // Opening the character device checks the worker's actual access. No
    // KVM_CREATE_VM call is made.
    cfg!(target_os = "linux")
        && File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open("/dev/kvm")
            .and_then(|f| f.metadata())
            .is_ok_and(|m| m.file_type().is_char_device())
}

fn client() -> Vec<Check> {
    vec![
        Check::new(
            "platform",
            cfg!(any(target_os = "linux", target_os = "macos")),
            "Supported client platform.",
            "Run the client on macOS or Linux.",
        ),
        Check::new(
            "git",
            available("git"),
            "Git is on PATH.",
            "Install Git and put git on PATH.",
        ),
        Check::new(
            "ssh",
            available("ssh"),
            "SSH client is on PATH.",
            "Install OpenSSH and put ssh on PATH for remote workers.",
        ),
    ]
}

fn server(uid: u32) -> Vec<Check> {
    vec![
        Check::new(
            "platform",
            cfg!(target_os = "linux"),
            "Linux worker host.",
            "Run the worker on Linux with KVM support.",
        ),
        Check::new(
            "user",
            uid != 0,
            "Running as an unprivileged user.",
            "Run doctor as the dedicated non-root worker account.",
        ),
        Check::new(
            "kvm",
            kvm_access(),
            "Worker can open /dev/kvm.",
            "Enable KVM and grant the worker account read/write access to /dev/kvm.",
        ),
    ]
}

// Check original directory entries as well as a fixed disk's target. A
// read-only file can still be replaced by its owner or a writable parent.
fn sealed(path: &Path, fixed_disk: bool, uid: u32) -> bool {
    let Ok(path) = std::path::absolute(path) else {
        return false;
    };
    let Ok(file) = path.symlink_metadata() else {
        return false;
    };
    if file.uid() == uid
        || !path.ancestors().skip(1).all(|p| {
            p.symlink_metadata()
                .is_ok_and(|m| m.is_dir() && m.uid() != uid && m.mode() & 0o022 == 0)
        })
    {
        return false;
    }
    if fixed_disk && file.is_symlink() {
        return path.read_link().is_ok_and(|link| {
            path.parent()
                .is_some_and(|p| sealed(&p.join(link), false, uid))
        });
    }
    file.is_file() && file.mode() & 0o6222 == 0
}

fn fingerprint(files: &[&Path]) -> io::Result<String> {
    let mut sha = Sha256::new();
    for path in files {
        if !path.is_file() {
            return Err(io::Error::other("expected a regular file"));
        }
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        let size = metadata.len();
        if !metadata.is_file() || size == 0 {
            return Err(io::Error::other("expected a nonempty regular file"));
        }
        sha.update(size.to_le_bytes());
        if io::copy(&mut file.take(size.saturating_add(1)), &mut sha)? != size {
            return Err(io::Error::other("file size changed"));
        }
    }
    Ok(format!("{:x}", sha.finalize()))
}

fn profile_checks(checks: &mut Vec<Check>, path: &Path, server: bool, uid: u32) -> Option<Profile> {
    let profile = path
        .metadata()
        .ok()
        .filter(|m| m.is_file() && m.len() <= 1024 * 1024)
        .and_then(|_| Profile::load(path).ok());
    checks.push(Check::new(
        "profile",
        profile.is_some(),
        "Valid profile manifest.",
        "Pass a readable profile.toml under 1 MiB with a valid SHA-256 ID and disk policy.",
    ));
    let p = profile.filter(|_| server)?;
    let mut files: Vec<&Path> = vec![&p.firecracker, &p.snapshot, &p.memory, &p.rootfs];
    if let Some(disk) = &p.source_disk {
        files.push(&disk.path);
        checks.push(Check::new(
            "source_disk",
            sealed(&disk.path, false, uid) && disk.check().is_ok(),
            "Sealed source index matches its pin.",
            "Restore the sealed source drive used at capture.",
        ));
    }
    checks.push(Check::new(
        "permissions",
        sealed(path, false, uid)
            && files[..3].iter().all(|f| sealed(f, false, uid))
            && sealed(&p.rootfs, p.fixed_root, uid),
        "Bundle ownership and mode bits checked.",
        "Use sealed administrator-owned files without setuid or setgid. Protect ancestor directories from worker, group and other writes.",
    ));
    checks.push(Check::new(
        "firecracker",
        executable(&p.firecracker),
        "Firecracker has execute permission.",
        "Install the reviewed Firecracker executable with mode 0555 on an executable filesystem.",
    ));
    let digest = fingerprint(&files);
    checks.push(Check::new(
        "fingerprint",
        digest.as_ref().is_ok_and(|s| s.eq_ignore_ascii_case(&p.id)),
        "Bundle bytes match the profile ID.",
        if digest.is_err() {
            "Check that binary, state, memory and rootfs are readable, nonempty regular files."
        } else {
            "Fingerprint mismatch. Restore the verified snapshot bundle and its original profile."
        },
    ));
    if let Some(host) = &p.https_host {
        let valid = host.parse::<std::net::Ipv6Addr>().is_ok()
            || (!host.is_empty()
                && host.len() <= 254
                && host
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_')));
        checks.push(Check::new(
            "https_host",
            valid,
            "HTTPS destination is a host name or IP.",
            "Set https_host to a host name or IP without credentials, port or path.",
        ));
    }
    Some(p)
}

fn json_report(role: &str, checks: &[Check], profile: Option<&Profile>) -> serde_json::Value {
    let fixes: Vec<_> = checks.iter().filter(|c| !c.ok).map(|c| c.message).collect();
    let mut report = serde_json::json!({
        "version": VERSION, "role": role, "os": env::consts::OS, "arch": env::consts::ARCH,
        "ok": fixes.is_empty(), "checks": checks, "fixes": fixes,
    });
    // The coordinator only needs identity and execution policy. Never export
    // worker-local paths or re-open a manifest after verifying its bundle.
    if let Some(p) = profile.filter(|_| role == "server" && fixes.is_empty()) {
        report["profile"] = serde_json::json!({
            "id": p.id, "fixed_root": p.fixed_root, "writable_root": p.writable_root,
            "https_host": p.https_host,
        });
    }
    report
}

pub(crate) fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<_> = args.collect();
    let json = args.iter().any(|a| a == "--json");
    let worker = args.iter().any(|a| a == "--server");
    let role = if worker { "server" } else { "client" };
    if args.iter().any(|a| matches!(a.as_str(), "--help" | "-h")) {
        let help = format!(
            "{USAGE}\n\
            Default checks Git and SSH on the client. --server checks Linux, worker identity and KVM access.\n\
            --profile validates a manifest. On the server it also verifies the local bundle.\n\
            --json emits a single report. Failed checks return a nonzero exit code."
        );
        if json {
            let mut value = json_report(role, &[], None);
            value["usage"] = help.into();
            println!("{value}");
        } else {
            println!("{help}");
        }
        return Ok(());
    }
    let mut profile = None;
    let mut seen = std::collections::BTreeSet::new();
    let mut args = args.iter();
    let mut valid = true;
    while let Some(flag) = args.next() {
        if !seen.insert(flag) {
            valid = false;
            break;
        }
        match flag.as_str() {
            "--json" | "--server" => {}
            "--profile" => match args.next() {
                Some(file) if !file.is_empty() && !file.starts_with('-') => {
                    profile = Some(PathBuf::from(file))
                }
                _ => valid = false,
            },
            _ => valid = false,
        }
    }
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    let mut checks = if !valid {
        vec![Check::new("arguments", false, "", USAGE)]
    } else if worker {
        server(uid)
    } else {
        client()
    };
    let verified = profile
        .filter(|_| valid)
        .and_then(|path| profile_checks(&mut checks, &path, worker, uid));
    let ok = checks.iter().all(|c| c.ok);
    if json {
        println!("{}", json_report(role, &checks, verified.as_ref()));
    } else {
        println!(
            "ZipCI {VERSION} {role} ({}/{})",
            env::consts::OS,
            env::consts::ARCH
        );
        for check in checks {
            let status = if check.ok { "ok" } else { "failed" };
            println!("{status}  {}  {}", check.name, check.message);
        }
    }
    if !ok {
        bail!("doctor checks failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn only_a_successful_server_report_exports_the_verified_identity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("profile.toml");
        let id = "b".repeat(64);
        fs::write(
            &path,
            format!(
                "id='{id}'\nfixed_root=true\nfirecracker='binary'\nsnapshot='state'\nmemory='memory'\nrootfs='disk'\nhttps_host='example.org'\n"
            ),
        )?;
        let p = Profile::load(&path)?;
        fs::remove_file(path)?;
        let ready = [Check::new("fingerprint", true, "ok", "")];
        let failed = [Check::new("fingerprint", false, "", "restore bundle")];
        assert_eq!(
            json_report("server", &ready, Some(&p))["profile"],
            json!({"id":id,"fixed_root":true,"writable_root":false,"https_host":"example.org"})
        );
        for report in [
            json_report("client", &ready, Some(&p)),
            json_report("server", &failed, Some(&p)),
            json_report("server", &ready, None),
        ] {
            assert!(report.get("profile").is_none());
        }
        Ok(())
    }
}
