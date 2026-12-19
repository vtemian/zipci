//! Rootless construction of the minimal Linux worker bundle.
use crate::{trace, vm::Profile};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, PermissionsExt, symlink},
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
  [--guest FILE --guest-sha256 HEX] [--fixed-root] [--ubuntu-bash] [--dry-run] [--json]

Use trusted SHA-256 pins, an uncompressed guest vmlinux and static BusyBox.
The guest defaults to this executable. With --ubuntu-bash the protected GNU
package at /usr/bin/zipci can also serve as its own guest. An explicit --guest
must always be static. Use a short, new output path on an executable
filesystem. The bundle will be staged in NEW_DIR/bundle for administrator review.
--fixed-root uses Firecracker v1.18.0 and requires a permanent absolute
--output path. Seal the disk, bundle and parent directories before use.
--ubuntu-bash includes the host's protected Ubuntu Bash runtime and common
BusyBox applets. Review the additional system hashes in inputs.json.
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

    fn install(&self, dest: &Path) -> Result<()> {
        fs::copy(&self.path, dest)?;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
        ensure!(
            trace::fingerprint(dest)? == self.sha,
            "input changed during staging"
        );
        Ok(())
    }

    fn install_static(&self, dest: &Path) -> Result<()> {
        self.install(dest)?;
        ensure!(
            static_elf(dest)?,
            "{} must be a static x86_64 Linux executable",
            dest.display()
        );
        Ok(())
    }
}

// Ubuntu x86_64 uses a small, fixed runtime for Bash and ZipCI. Never run ldd,
// follow arbitrary paths from ELF headers, or copy host configuration.
const UBUNTU_BASH: [&str; 4] = [
    "/bin/bash",
    "/lib64/ld-linux-x86-64.so.2",
    "/lib/x86_64-linux-gnu/libc.so.6",
    "/lib/x86_64-linux-gnu/libtinfo.so.6",
];

const PACKAGE: &str = "/usr/bin/zipci";
const UBUNTU_GUEST: [&str; 2] = [
    "/lib/x86_64-linux-gnu/libgcc_s.so.1",
    "/lib/x86_64-linux-gnu/libm.so.6",
];

fn allowed_target(name: &str, path: &Path) -> bool {
    let Some(real) = path.to_str() else {
        return false;
    };
    let real = real
        .strip_prefix("/usr/")
        .unwrap_or_else(|| real.trim_start_matches('/'));
    let expected = name.trim_start_matches('/');
    match expected {
        "bin/bash"
        | "lib/x86_64-linux-gnu/libc.so.6"
        | "lib/x86_64-linux-gnu/libgcc_s.so.1"
        | "lib/x86_64-linux-gnu/libm.so.6" => real == expected,
        "lib64/ld-linux-x86-64.so.2" => {
            real == expected || real == "lib/x86_64-linux-gnu/ld-linux-x86-64.so.2"
        }
        "lib/x86_64-linux-gnu/libtinfo.so.6" => {
            real == expected
                || real
                    .strip_prefix("lib/x86_64-linux-gnu/libtinfo.so.6.")
                    .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        }
        _ => false,
    }
}

type Runtime = BTreeMap<&'static str, Input>;

fn protected_input(path: PathBuf, max: u64) -> Result<Input> {
    for entry in path.ancestors() {
        let m = entry.symlink_metadata()?;
        ensure!(
            m.uid() == 0 && m.mode() & 0o022 == 0,
            "unprotected Ubuntu runtime input or ancestor at {}",
            entry.display()
        );
        if entry == path {
            ensure!(
                m.is_file() && m.mode() & 0o6000 == 0 && (64..=max).contains(&m.len()),
                "invalid Ubuntu runtime input {}",
                path.display()
            );
        } else {
            ensure!(m.is_dir(), "unexpected runtime directory");
        }
    }
    let sha = trace::fingerprint(&path)?;
    Ok(Input { path, sha })
}

fn ubuntu_runtime(names: &[&'static str]) -> Result<Runtime> {
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "--ubuntu-bash requires x86_64 Ubuntu"
    );
    let mut files = Runtime::new();
    for &name in names {
        let path = Path::new(name)
            .canonicalize()
            .with_context(|| format!("missing Ubuntu runtime input {name}"))?;
        ensure!(
            allowed_target(name, &path),
            "unexpected system target for {name}"
        );
        files.insert(name, protected_input(path, 8 << 20)?);
    }
    Ok(files)
}

struct Guest {
    binary: Input,
    ubuntu_package: bool,
}

impl Guest {
    fn select(supplied: Option<Input>, runtime: &mut Runtime) -> Result<Self> {
        if let Some(binary) = supplied {
            return Ok(Self {
                binary,
                ubuntu_package: false,
            });
        }
        let path = env::current_exe()?;
        // Never use a caller-provided path for a dynamic guest. Copy only the
        // installed program and fixed libraries, all verified after staging.
        if cfg!(target_env = "gnu")
            && path == Path::new(PACKAGE)
            && runtime.contains_key("/bin/bash")
            && !static_elf(&path)?
        {
            let binary = protected_input(path, 32 << 20)?;
            runtime.extend(ubuntu_runtime(&UBUNTU_GUEST)?);
            return Ok(Self {
                binary,
                ubuntu_package: true,
            });
        }
        Ok(Self {
            binary: Input {
                sha: trace::fingerprint(&path)?,
                path,
            },
            ubuntu_package: false,
        })
    }

    fn install(&self, dest: &Path) -> Result<()> {
        if self.ubuntu_package {
            self.binary.install(dest)
        } else {
            self.binary.install_static(dest).context(
                "use --guest with a static Linux ZipCI or the Ubuntu package with --ubuntu-bash",
            )
        }
    }
}

fn install_runtime(root: &Path, runtime: &Runtime) -> Result<()> {
    for (&name, file) in runtime {
        let dest = root.join(name.trim_start_matches('/'));
        fs::create_dir_all(dest.parent().unwrap())?;
        file.install(&dest)?;
    }
    // /usr/bin/env is also the interpreter in common script shebangs.
    fs::create_dir(root.join("usr"))?;
    symlink("../bin", root.join("usr/bin"))?;
    for name in [
        "awk",
        "basename",
        "chmod",
        "cmp",
        "cp",
        "cut",
        "date",
        "dirname",
        "echo",
        "env",
        "false",
        "find",
        "grep",
        "head",
        "ln",
        "ls",
        "mkdir",
        "mktemp",
        "mv",
        "printf",
        "pwd",
        "readlink",
        "rm",
        "rmdir",
        "sed",
        "sha256sum",
        "sleep",
        "tail",
        "tar",
        "test",
        "touch",
        "tr",
        "true",
        "uname",
        "uniq",
        "wc",
        "xargs",
    ] {
        symlink("busybox", root.join("bin").join(name))?;
    }
    Ok(())
}

// Inspect ELF64 headers without running guest executables on the host.
pub(crate) fn static_elf(path: &Path) -> Result<bool> {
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
    guest: &Guest,
    runtime: &Runtime,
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
    guest.install(&bin.join("zipci"))?;
    for name in ["sh", "cat", "sort"] {
        symlink("busybox", bin.join(name))?;
    }

    if !runtime.is_empty() {
        install_runtime(&root, runtime)?;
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
    let mut inputs = json!({
        "firecracker_commit": revision(fixed), "binary": fc.sha, "kernel": kernel.sha,
        "rootfs": trace::fingerprint(&disk)?, "busybox": busybox.sha, "guest": guest.binary.sha
    });
    if !runtime.is_empty() {
        inputs["ubuntu_bash"] = json!(
            runtime
                .iter()
                .map(|(name, input)| (*name, &input.sha))
                .collect::<BTreeMap<_, _>>()
        );
    }
    fs::write(&lock, serde_json::to_vec(&inputs)?)?;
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
            "--json" | "--dry-run" | "--fixed-root" | "--ubuntu-bash" => "",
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
    let mut runtime = if opts.contains_key("--ubuntu-bash") {
        ubuntu_runtime(&UBUNTU_BASH)?
    } else {
        Runtime::new()
    };
    let profile = dir.join("bundle/profile.toml");
    if opts.contains_key("--dry-run") {
        return Ok(
            json!({"ok":true,"dry_run":true,"profile":profile,"firecracker_commit":revision(fixed),"fixed_root":fixed,"ubuntu_bash":!runtime.is_empty()}),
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
    let guest = Guest::select(supplied_guest, &mut runtime)?;
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let id = build(&dir, fixed, &fc, &kernel, &busybox, &guest, &runtime).inspect_err(|_| {
        if fixed {
            let _ = fs::remove_file(dir.join("rootfs"));
        }
        // Remove only our own empty directory. Never recurse into another path.
        let _ = fs::remove_dir(&dir);
    })?;
    Ok(json!({"ok":true,"dry_run":false,"id":id,"profile":profile,
        "firecracker_commit":revision(fixed),"fixed_root":fixed,"ubuntu_bash":!runtime.is_empty(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_targets_are_strictly_limited() {
        for (requested, actual) in UBUNTU_BASH.into_iter().chain(UBUNTU_GUEST).zip([
            "/usr/bin/bash",
            "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
            "/usr/lib/x86_64-linux-gnu/libc.so.6",
            "/usr/lib/x86_64-linux-gnu/libtinfo.so.6.6",
            "/usr/lib/x86_64-linux-gnu/libgcc_s.so.1",
            "/usr/lib/x86_64-linux-gnu/libm.so.6",
        ]) {
            assert!(allowed_target(requested, Path::new(actual)));
            for bad in [
                "/etc/environment",
                "/tmp/bin/bash",
                "/usr/lib/x86_64-linux-gnu/libtinfo.so.6.6.other",
                "/home/user/libc.so.6",
            ] {
                assert!(!allowed_target(requested, Path::new(bad)));
            }
        }
    }

    #[test]
    fn ubuntu_package_libraries_are_available_on_supported_workers() -> Result<()> {
        if cfg!(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_env = "gnu"
        )) && fs::read_to_string("/etc/os-release")
            .is_ok_and(|s| s.lines().any(|l| l == "ID=ubuntu"))
        {
            assert_eq!(ubuntu_runtime(&UBUNTU_GUEST)?.len(), UBUNTU_GUEST.len());
        }
        Ok(())
    }

    #[test]
    fn explicit_guests_still_require_static_elf_even_with_ubuntu_runtime() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input");
        let mut bytes = [0; 120];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[18] = 62;
        bytes[32] = 64;
        bytes[54] = 56;
        bytes[56] = 1;
        for (header, expected) in [(1, true), (3, false)] {
            bytes[64] = header;
            fs::write(&path, bytes)?;
            let input = || -> Result<Input> {
                Ok(Input {
                    path: path.clone(),
                    sha: trace::fingerprint(&path)?,
                })
            };
            let mut runtime = Runtime::from([("/bin/bash", input()?)]);
            let guest = Guest::select(Some(input()?), &mut runtime)?;
            assert!(!guest.ubuntu_package);
            assert_eq!(runtime.len(), 1);
            let dest = dir.path().join(format!("guest-{header}"));
            assert_eq!(guest.install(&dest).is_ok(), expected);
        }
        assert!(protected_input(path, 32 << 20).is_err());
        Ok(())
    }

    #[test]
    fn stages_only_pinned_inputs_and_relative_applet_links() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("root");
        let source = temp.path().join("fixture");
        fs::write(&source, b"not executed")?;
        let files = UBUNTU_BASH
            .into_iter()
            .chain(UBUNTU_GUEST)
            .map(|name| {
                Ok((
                    name,
                    Input {
                        path: source.clone(),
                        sha: trace::fingerprint(&source)?,
                    },
                ))
            })
            .collect::<Result<Runtime>>()?;
        install_runtime(&root, &files)?;
        for name in UBUNTU_BASH.into_iter().chain(UBUNTU_GUEST) {
            let path = root.join(name.trim_start_matches('/'));
            assert_eq!(trace::fingerprint(&path)?, files[name].sha);
        }
        assert_eq!(fs::read_link(root.join("usr/bin"))?, Path::new("../bin"));
        assert_eq!(
            fs::read_link(root.join("usr/bin/env"))?,
            Path::new("busybox")
        );
        fs::write(source, b"changed")?;
        assert!(install_runtime(&temp.path().join("changed"), &files).is_err());
        Ok(())
    }
}
