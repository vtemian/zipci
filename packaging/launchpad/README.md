# Ubuntu PPA releases

[Launchpad](https://ubuntu.com/docs/launchpad/user/PPA/) builds amd64 and arm64 binaries from signed source packages. It rejects prebuilt `.deb` uploads. The `zipci` package installs the client and worker at `/usr/bin/zipci`, plus example files and scripts under `/usr/share/zipci`. It starts no services.

| `--series` | Ubuntu | Build tools |
| --- | --- | --- |
| `jammy` | 22.04 | `cargo-1.91` and `rustc-1.91` |
| `noble` | 24.04 | `cargo-1.91` and `rustc-1.91` |
| `resolute` | 26.04 | Distribution Cargo and Rust |

Both architectures support client use. Snapshot provisioning currently requires an amd64 Linux server with KVM. The PPA uses the native GNU toolchain. For a minimal guest, supply the matching static Linux release with `--guest` and `--guest-sha256` to `zipci setup-server`. The snapshot builder needs Python 3.11+ on `PATH`, including on Jammy.

## Prepare unsigned source

Use Git, Python 3.11.4+, stable Cargo and Ubuntu’s `dpkg-dev`. Start in a clean checkout of the reviewed release. Select the same commit and packaging revision for all three series.

```sh
commit=$(git rev-parse HEAD)
series=resolute
out=$(mktemp -d)/"$series"
cargo fetch --locked --target x86_64-unknown-linux-gnu --target aarch64-unknown-linux-gnu
python3 packaging/launchpad/prepare.py --ref "$commit" --series "$series" --revision 1 "$out"
```

Only `cargo fetch` needs network access. The helper archives selected paths from Git and uses the packaging templates alongside the script. It reads Cargo's default sparse cache and exports a [local registry](https://doc.rust-lang.org/cargo/reference/source-replacement.html) with the locked index records and SHA-256-verified source crates needed by the Linux build. The package builds and tests with `cargo --frozen` and an isolated Cargo home. No signing keys are needed at this step.

On macOS add `--stage-only` to prepare the tree and original tarball, then run `dpkg-buildpackage -S -sa -us -uc -nc` in the generated `zipci-VERSION` directory on Ubuntu. Check that the `.orig.tar.xz` SHA-256 matches across series. Increment `--revision` for packaging changes. Keep the same original tarball for a given upstream version.

## Rebuild and verify

Use a clean amd64 or arm64 environment matching the selected series with Ubuntu updates and universe enabled. Install build-essential, debhelper, git, python3 and the build tools listed above. Rebuild the actual source upload offline.

```sh
cd "$out"
dpkg-source -x zipci_*.dsc rebuild
(cd rebuild && dpkg-buildpackage -b -us -uc)
arch=$(dpkg --print-architecture)
dpkg-deb -f zipci_*_"$arch".deb Version Architecture Depends
dpkg-deb -x zipci_*_"$arch".deb smoke
smoke/usr/bin/zipci --version
smoke/usr/bin/zipci --help
```

## Sign and publish

Follow [Ubuntu’s PPA guide](https://ubuntu.com/docs/launchpad/user/how-to/packaging/build-deb-packages-in-launchpad/). Create the archive first and confirm that the uploading account has access, a verified maintainer email and the registered OpenPGP key. Review the upload files. Set `FINGERPRINT` and `LP_OWNER` to the verified signer and archive owner. From the output directory, use `debsign` from devscripts and `dput`.

```sh
debsign -k"$FINGERPRINT" zipci_*_source.changes
dput "ppa:$LP_OWNER/zipci" zipci_*_source.changes
```

Wait for the requested series to publish successfully. On a clean machine with that Ubuntu version, verify installation from the archive and check the package origin.

```sh
sudo add-apt-repository -y "ppa:$LP_OWNER/zipci"
sudo apt-get update
apt-cache policy zipci
sudo apt-get install -y zipci
zipci --version
zipci doctor --json
```
