//! Rootless construction of the minimal Linux worker bundle.
use crate::{trace, vm::Profile};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, FileExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};

const SNAPSHOT: &str = include_str!("../scripts/snapshot.py");
const INIT: &[u8] = include_bytes!("../scripts/init");
const PIN: &str = "535f6894c13f93ea2f83e1037a06ffcdefd6c386";
fn revision(fixed: bool) -> &'static str {
    if fixed { "v1.18.0" } else { PIN }
}

const HELP: &str = "\
zipci setup-server --output NEW_DIR
  --firecracker FILE --firecracker-sha256 HEX
  --kernel FILE --kernel-sha256 HEX
  --busybox FILE --busybox-sha256 HEX
  [--guest FILE --guest-sha256 HEX] [--fixed-root] [--dry-run] [--json]

Use trusted SHA-256 pins, an uncompressed guest vmlinux and static BusyBox.
The guest defaults to this executable. Supply a static Linux ZipCI with --guest
if this CLI is dynamically linked. Use a short, new output path on an executable
filesystem. The bundle will be staged in NEW_DIR/bundle for administrator review.
--fixed-root uses Firecracker v1.18.0 and requires a permanent absolute
--output path. Seal the disk, bundle and parent directories before use.
Requires non-root x86_64 Linux with KVM, Python 3.10+ and e2fsprogs.
--dry-run checks the supplied hashes and destination only. It never writes,
starts a VM or installs anything. Run zipci doctor --server for host checks.";

struct Input {
    path: PathBuf,
    sha: String,
}

impl Input {
    fn checked(opts: &BTreeMap<&str, &str>, flag: &str) -> Result<Self> {
        let path = PathBuf::from(opts.get(flag).with_context(|| format!("missing {flag}"))?);
        let pin = format!("{flag}-sha256");
        let hash = opts
            .get(pin.as_str())
            .with_context(|| format!("missing {pin}"))?;
        ensure!(
            hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid {pin}"
        );
        let sha = trace::fingerprint(&path).with_context(|| format!("reading {flag}"))?;
        ensure!(
            sha.eq_ignore_ascii_case(hash),
            "SHA-256 mismatch for {flag}"
        );
        Ok(Self { path, sha })
    }

    fn install_static(&self, dest: &Path) -> Result<()> {
        fs::copy(&self.path, dest)?;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
        ensure!(
            trace::fingerprint(dest)? == self.sha,
            "input changed during staging"
        );
        ensure!(
            static_elf(dest)?,
            "{} must be a static x86_64 Linux executable",
            dest.display()
        );
        Ok(())
    }
}

// A minimal guest has no dynamic loader. Check ELF64 headers without running
// either guest executable on the host or depending on binutils.
fn static_elf(path: &Path) -> Result<bool> {
    let file = File::open(path)?;
    let mut hdr = [0; 64];
    file.read_exact_at(&mut hdr, 0)?;
    if !hdr.starts_with(b"\x7fELF\x02\x01") || hdr[18..20] != [62, 0] {
        return Ok(false);
    }
    let table = u64::from_le_bytes(hdr[32..40].try_into()?);
    let stride = u16::from_le_bytes(hdr[54..56].try_into()?);
    let count = u16::from_le_bytes(hdr[56..58].try_into()?);
    ensure!(
        stride == 56 && (1..=1024).contains(&count),
        "invalid ELF program headers"
    );
    for i in 0..count {
        let mut kind = [0; 4];
        let offset = table
            .checked_add(u64::from(i) * 56)
            .context("invalid ELF offset")?;
        file.read_exact_at(&mut kind, offset)?;
        if u32::from_le_bytes(kind) == 3 {
            // PT_INTERP
            return Ok(false);
        }
    }
    Ok(true)
}

fn tool(cmd: &mut Command) -> Result<String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let result = cmd
        .env("LC_ALL", "C")
        .output()
        .with_context(|| format!("starting {name}"))?;
    ensure!(
        result.status.success(),
        "{name} failed: {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

fn e2fs(tool: &str) -> Command {
    let sbin = Path::new("/usr/sbin").join(tool);
    Command::new(if sbin.is_file() { sbin } else { tool.into() })
}

fn build(
    dir: &Path,
    fixed: bool,
    fc: &Input,
    kernel: &Input,
    busybox: &Input,
    guest: &Input,
) -> Result<String> {
    let stage = tempfile::tempdir_in(dir)?;
    let root = stage.path().join("root");
    let bin = root.join("bin");
    for sub in [&bin, &root.join("tmp"), &root.join("dev")] {
        fs::create_dir_all(sub)?;
    }
    fs::write(root.join("init"), INIT)?;
    fs::set_permissions(root.join("init"), fs::Permissions::from_mode(0o755))?;
    busybox.install_static(&bin.join("busybox"))?;
    guest
        .install_static(&bin.join("zipci"))
        .context("use --guest with a static Linux ZipCI")?;
    for name in ["sh", "cat", "sort"] {
        symlink("busybox", bin.join(name))?;
    }

    // v1.18.0 embeds this absolute path. Its disk must outlive the staging area.
    let disk = if fixed { dir } else { stage.path() }.join("rootfs");
    File::create_new(&disk)?.set_len(64 * 1024 * 1024)?;
    tool(
        e2fs("mkfs.ext4")
            .args(["-q", "-F", "-d"])
            .arg(&root)
            .arg(&disk),
    )?;
    // Create the device node only inside the image. debugfs can exit zero
    // even on command errors, so verify the result in a separate invocation.
    let commands = stage.path().join("console");
    fs::write(
        &commands,
        "cd /dev\nmknod console c 5 1\nset_inode_field console mode 020600\n",
    )?;
    tool(e2fs("debugfs").args(["-w", "-f"]).arg(commands).arg(&disk))?;
    let stat = tool(e2fs("debugfs").args(["-R", "stat /dev/console"]).arg(&disk))?;
    ensure!(
        stat.contains("character special"),
        "could not create guest /dev/console with debugfs"
    );

    fs::set_permissions(&disk, fs::Permissions::from_mode(0o444))?;
    let lock = stage.path().join("inputs.json");
    fs::write(
        &lock,
        serde_json::to_vec(&json!({
            "firecracker_commit": revision(fixed), "binary": fc.sha, "kernel": kernel.sha,
            "rootfs": trace::fingerprint(&disk)?, "busybox": busybox.sha, "guest": guest.sha
        }))?,
    )?;
    let bundle = dir.join("bundle");
    // The embedded builder independently verifies its private copies of
    // Firecracker, kernel and disk before launching the snapshot process.
    tool(
        Command::new("python3")
            .args(["-I", "-c", SNAPSHOT])
            .args(fixed.then_some("--fixed-root"))
            .arg(&fc.path)
            .arg(&kernel.path)
            .arg(&disk)
            .arg(lock)
            .arg(&bundle),
    )?;
    Ok(Profile::load(&bundle.join("profile.toml"))?.id)
}

fn install_command(dir: &Path, id: &str, fixed: bool) -> String {
    let source = format!("'{}'", dir.to_string_lossy().replace('\'', "'\\''"));
    let (install, target) = if fixed {
        (
            format!(
                "sudo chown -h root:root -- {source} {source}/rootfs {source}/bundle {source}/bundle/* && sudo chmod 0555 -- {source}"
            ),
            format!("{source}/bundle"),
        )
    } else {
        (
            format!(
                "sudo mkdir -p /srv/zipci && sudo mkdir -m 0755 /srv/zipci/bundle && sudo cp -aT --no-preserve=ownership {source}/bundle /srv/zipci/bundle"
            ),
            "/srv/zipci/bundle".into(),
        )
    };
    format!(
        "{install} && (cd {target} && test \"$(zipci fingerprint binary state memory rootfs)\" = '{id}') && zipci doctor --server --profile {target}/profile.toml"
    )
}

fn setup(words: &[String]) -> Result<Value> {
    let mut opts = BTreeMap::new();
    let mut args = words.iter().map(String::as_str);
    while let Some(key) = args.next() {
        let value = match key {
            "--json" | "--dry-run" | "--fixed-root" => "",
            "--output"
            | "--firecracker"
            | "--firecracker-sha256"
            | "--kernel"
            | "--kernel-sha256"
            | "--busybox"
            | "--busybox-sha256"
            | "--guest"
            | "--guest-sha256" => args
                .next()
                .filter(|s| !s.is_empty() && !s.starts_with("--"))
                .with_context(|| format!("{key} needs a value"))?,
            _ => bail!("unknown option {key}"),
        };
        ensure!(opts.insert(key, value).is_none(), "duplicate option {key}");
    }
    let output = Path::new(opts.get("--output").context("missing --output")?);
    let fixed = opts.contains_key("--fixed-root");
    ensure!(
        !fixed || output.is_absolute(),
        "--fixed-root needs an absolute, permanent --output path"
    );
    let parent = output.parent().context("use a new output directory")?;
    let parent = if parent.as_os_str().is_empty() {
        env::current_dir()?
    } else {
        parent.canonicalize().context("output parent must exist")?
    };
    let dir = parent.join(output.file_name().context("use a new output directory")?);
    ensure!(
        matches!(dir.symlink_metadata(), Err(err) if err.kind() == io::ErrorKind::NotFound),
        "output must be a new directory"
    );
    let fc = Input::checked(&opts, "--firecracker")?;
    let kernel = Input::checked(&opts, "--kernel")?;
    let busybox = Input::checked(&opts, "--busybox")?;
    let supplied_guest = if opts.contains_key("--guest") || opts.contains_key("--guest-sha256") {
        Some(Input::checked(&opts, "--guest")?)
    } else {
        None
    };
    let profile = dir.join("bundle/profile.toml");
    if opts.contains_key("--dry-run") {
        return Ok(
            json!({"ok":true,"dry_run":true,"profile":profile,"firecracker_commit":revision(fixed),"fixed_root":fixed}),
        );
    }
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "requires x86_64 Linux KVM"
    );
    // SAFETY: geteuid has no arguments or preconditions.
    ensure!(
        unsafe { libc::geteuid() } != 0,
        "use a non-root account with KVM access"
    );
    File::options()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .context("need read/write access to /dev/kvm")?;
    tool(Command::new("python3").args([
        "-I",
        "-c",
        "import sys; sys.exit(0 if sys.version_info >= (3,10) else 'need Python 3.10+')",
    ]))?;
    let guest = match supplied_guest {
        Some(input) => input,
        None => {
            let path = env::current_exe()?;
            Input {
                sha: trace::fingerprint(&path)?,
                path,
            }
        }
    };
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let id = build(&dir, fixed, &fc, &kernel, &busybox, &guest).inspect_err(|_| {
        if fixed {
            let _ = fs::remove_file(dir.join("rootfs"));
        }
        // Remove only our own empty directory. Never recurse into another path.
        let _ = fs::remove_dir(&dir);
    })?;
    Ok(json!({"ok":true,"dry_run":false,"id":id,"profile":profile,
        "firecracker_commit":revision(fixed),"fixed_root":fixed,
        "install_command":install_command(&dir,&id,fixed),
        "requirement":"Review the files and protect all parent directories against worker writes before installation."}))
}

pub fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let words: Vec<_> = args.collect();
    let structured = words.iter().any(|a| a == "--json");
    let pin = revision(words.iter().any(|a| a == "--fixed-root"));
    if words.iter().any(|a| a == "--help" || a == "-h") {
        if structured {
            println!(
                "{}",
                json!({"ok":true,"usage":HELP,"firecracker_commit":pin})
            );
        } else {
            println!("{HELP}\nFirecracker revision {pin}");
        }
        return Ok(());
    }
    let value = setup(&words).inspect_err(|e| {
        if structured {
            println!("{}", json!({"ok":false,"error":format!("{e:#}")}));
        }
    })?;
    if structured {
        println!("{value}");
    } else if value["dry_run"] == true {
        println!("Hashes and destination verified. No changes made.");
    } else {
        println!(
            "Staged {} (id {})\n{}\nReview the following command and run it with sudo access.\n{}",
            value["profile"],
            value["id"],
            value["requirement"].as_str().unwrap(),
            value["install_command"].as_str().unwrap()
        );
    }
    Ok(())
}
