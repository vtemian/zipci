# Build and publish ZipCI

Run the Rust and Python tests from a clean checkout at the intended commit. Keep the Cargo version, release tag, package versions and client/worker versions aligned. Review all release inputs, including the files in the release script's allowlist.

The server embeds the HTML, JavaScript and CSS from `web/` at compile time. Rebuild binaries after changing the console. The release archives and static Debian packages include the console, client API, results and deployment guides under `docs/`.

## Build binaries

The following Bash example uses a macOS build host, Xcode command line tools, rustup, Zig and cargo-zigbuild. Install the four targets with rustup. Seed Cargo's cache with `cargo fetch --locked` before building offline. Use the same toolchain for both roles. The release script packages existing executables deterministically. Compiler and linker versions can affect the binaries.

```bash
set -euo pipefail
targets=(aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl)
rustup target add "${targets[@]}"
export MACOSX_DEPLOYMENT_TARGET=13.0
export CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP=none
export RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$PWD=/src"
args=()
for t in "${targets[@]}"; do
  case "$t" in
    *linux*) cargo zigbuild --target "$t" --release --frozen ;;
    *) cargo build --target "$t" --release --frozen ;;
  esac
  args+=(--binary "$t=target/$t/release/zipci")
done
```

Generate notices from the same commit using the [offline Ubuntu packaging helper](../packaging/launchpad/README.md). Check that its dependency set covers all four targets whenever dependencies change. Include any extra notices before packaging.

```bash
work=$(mktemp -d)
python3 packaging/launchpad/prepare.py --stage-only --ref "$(git rev-parse HEAD)" --series noble --revision 1 "$work/src"
python3 scripts/package-release.py --out "$work/dist" --notices "$work"/src/zipci-*/debian/copyright "${args[@]}"
(cd "$work/dist" && shasum -a 256 -c SHA256SUMS)
```

## Publish

Inspect archive contents and verify the actual executables with `--version`, `doctor` and the [onboarding smoke test](install.md). Create a GitHub release for the exact reviewed commit and upload the archives, static Debian packages and checksums. If publishing additional source artifacts, include their uploaded filenames in the checksums. GitHub may normalize Debian version tildes to dots. Restore the original filenames before checking the source metadata or signing.

Update the four URLs and SHA-256 values in the [Homebrew formula](https://github.com/vtemian/homebrew-tap/blob/main/Formula/zipci.rb) after verifying the published bytes. Test `brew install vtemian/tap/zipci` and `brew test vtemian/tap/zipci`. Use the dedicated [ZipCI Builder](https://github.com/vtemian/zipci-builder) to verify the pinned source uploads, rebuild all six Ubuntu packages and simulate publication before signing. Follow the [PPA release procedure](../packaging/launchpad/README.md) to sign source packages, check builds on both architectures and verify the apt indexes. Keep signing keys out of the source tree, build and release assets.
