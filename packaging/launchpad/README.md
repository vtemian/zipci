# Ubuntu PPA releases

[Launchpad](https://ubuntu.com/docs/launchpad/user/PPA/) builds amd64 and arm64 binaries from signed source packages. It rejects prebuilt `.deb` uploads. The `zipci` package installs the client and worker at `/usr/bin/zipci`, plus example files and scripts under `/usr/share/zipci`. It starts no services.

| `--series` | Ubuntu | Build tools |
| --- | --- | --- |
| `jammy` | 22.04 | `cargo-1.91` and `rustc-1.91` |
| `noble` | 24.04 | `cargo-1.91` and `rustc-1.91` |
| `resolute` | 26.04 | Distribution Cargo and Rust |

Both architectures support the client. APT installs the CA certificates, curl, Git, the OpenSSH client and Python 3.10 or later. On an amd64 Linux server with KVM, `zipci server setup` installs missing server tools through APT and provisions the Firecracker snapshot. Use `zipci server doctor` to verify the server. Run trusted jobs only.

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

The source tree includes the three console assets that Rust embeds in the server. Linux CI checks the staged source and its tests with a fresh Cargo home and `cargo check --tests --frozen` to catch missing assets or crates.

On macOS add `--stage-only` to prepare the tree and original tarball, then run `dpkg-buildpackage -S -sa -us -uc -nc` in the generated `zipci-VERSION` directory on Ubuntu. Check that the `.orig.tar.xz` SHA-256 matches across series. Increment `--revision` for packaging changes. Keep the same original tarball for a given upstream version.

## Rebuild and verify

Use a clean amd64 or arm64 environment matching the selected series with Ubuntu updates and universe enabled. Install build-essential, debhelper, curl, git, python3 and the build tools listed above. Rebuild the actual source upload offline.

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

The [ZipCI builder](https://github.com/vtemian/zipci-builder) publishes official packages to [ppa:vladtemian/zipci](https://launchpad.net/~vladtemian/+archive/ubuntu/zipci). Keep the signing credentials in that repository only.

1. Pin the reviewed commit and the 13 unsigned source files in the builder’s `release.json`. Upload those same files to the matching ZipCI GitHub release. Follow the [builder instructions](https://github.com/vtemian/zipci-builder#pin-a-release) for Debian filenames.
2. Run **Build and submit ZipCI sources** with **publish** unchecked. Check all six native builds, the disposable signatures and the simulated uploads.
3. Run the same reviewed builder commit with **publish** checked. A fresh job verifies the downloads, signs with the dedicated ZipCI key and submits the three source packages. Check [Launchpad’s build and publication status](https://launchpad.net/~vladtemian/+archive/ubuntu/zipci/+packages).

Wait for the requested series to publish successfully. On a clean machine with that Ubuntu version, verify installation from the archive and check the package origin.

```sh
sudo add-apt-repository -y ppa:vladtemian/zipci
sudo apt-get update
apt-cache policy zipci
sudo apt-get install -y zipci
zipci --version
zipci client doctor --json
```
