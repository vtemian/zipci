#!/bin/bash
# Build the two BusyBox bundles that scripts/perf-lab.py expects.
# usage: lab-bundles.sh LAB ZIPCI FIRECRACKER KERNEL
# Writes only below LAB. Needs root, KVM, Firecracker v1.18.0, a static
# BusyBox at $BUSYBOX and mkfs.ext4.
set -euo pipefail
umask 077
[ $# -eq 4 ] || { sed -n 2,5p "$0" >&2; exit 2; }
LAB=$(realpath "$1"); ZIPCI=$(realpath "$2"); FC=$(realpath "$3"); KERNEL=$(realpath "$4")
SCRIPTS=$(dirname "$(realpath "$0")")
BUSYBOX=${BUSYBOX:-/usr/bin/busybox}
mkdir -p "$LAB/bundles" "$LAB/disks"

build() { # name vcpus memory_mib tmpfs_mib
  local name=$1 work
  # An existing bundle may hold another guest agent. Never reuse it silently.
  [ ! -e "$LAB/bundles/$name" ] || { echo "$LAB/bundles/$name exists, remove it first" >&2; exit 1; }
  work=$(mktemp -d "$LAB/build.XXXXXX")
  mkdir -p "$work/root/bin" "$work/root/dev" "$work/root/tmp" "$work/root/usr/bin"
  sed "s/size=80m/size=${4}m/" "$SCRIPTS/init" > "$work/root/init"
  chmod 755 "$work/root/init"
  install -m 755 "$BUSYBOX" "$work/root/bin/busybox"
  for applet in sh cat cp find head sha256sum wc; do
    ln -s busybox "$work/root/bin/$applet"
  done
  ln -s ../../bin/busybox "$work/root/usr/bin/env"
  install -m 755 "$ZIPCI" "$work/root/bin/zipci"
  mknod -m 600 "$work/root/dev/console" c 5 1
  truncate -s 64M "$LAB/disks/$name.ext4"
  mkfs.ext4 -q -F -d "$work/root" "$LAB/disks/$name.ext4"
  chmod 444 "$LAB/disks/$name.ext4"
  python3 - "$FC" "$KERNEL" "$LAB/disks/$name.ext4" > "$work/inputs.json" <<'PY'
import hashlib, json, sys
lock = {"firecracker_commit": "v1.18.0"}
for name, path in zip(("binary", "kernel", "rootfs"), sys.argv[1:]):
    with open(path, "rb") as source:
        lock[name] = hashlib.file_digest(source, "sha256").hexdigest()
print(json.dumps(lock))
PY
  python3 "$SCRIPTS/snapshot.py" --fixed-root --cpus "$2" --memory "$3" \
    "$FC" "$KERNEL" "$LAB/disks/$name.ext4" "$work/inputs.json" "$LAB/bundles/$name"
  rm -rf "$work"
}

build small 1 128 80 >&2
build big 2 1024 700 >&2
echo "$LAB/bundles/small/profile.toml,$LAB/bundles/big/profile.toml"
