#!/bin/sh
set -eu
umask 077
profile=$(realpath "${1:?provide a sealed profile.toml}")
state=$(mktemp -d)
trap 'rm -rf "$state"' EXIT
repo="$state/source"
git init -q "$repo"
cp Cargo.toml zipci.toml "$repo/"
cd "$repo"
commit_fixture() {
    git add .
    git -c user.name=ZipCI -c user.email=smoke@example.invalid \
        -c commit.gpgSign=false commit -qm "$1"
}
check_run() {
    pass=$1
    expected=$2
    zipci plan --state "$state/cache" --profile "$profile" > "$state/$pass.json"
    strace -ff -e trace=execve -o "$state/$pass.trace" zipci run --jobs 2 \
        --state "$state/cache" --profile "$profile" --artifacts "$state/$pass"
    cmp Cargo.toml "$state/$pass/first/manifest"
    test "$(cat "$state/$pass/second/status")" = ready
    if test -d "$state/$pass/consumer"; then
        cmp Cargo.toml "$state/$pass/consumer/result"
    fi
    actual=$(awk '/execve\(.*"--api-sock".* = 0$/ {count++} END {print count+0}' "$state/$pass.trace".*)
    printf '%s started %s VMs (expected %s)\n' "$pass" "$actual" "$expected"
    test "$actual" = "$expected"
}

commit_fixture initial
zipci check
check_run cold 2
check_run warm 0
echo unrelated > note
commit_fixture unrelated
check_run unrelated 0
echo '# selected change' >> Cargo.toml
commit_fixture partial
check_run partial 1

cat >> zipci.toml <<'TOML'

[jobs.consumer]
command = 'cat "$ZIPCI_DEPS/first/manifest" > "$ZIPCI_OUT/result"'
inputs = []
needs = ["first"]
cache = true
TOML
commit_fixture consumer
check_run consumer 1
# Rebuild the producer for a new input without changing its artifact.
sed -i 's/^inputs = \["Cargo.toml"\]$/inputs = ["Cargo.toml", "note"]/' zipci.toml
commit_fixture same-output
check_run same-output 1
echo '# new artifact' >> Cargo.toml
commit_fixture changed-output
check_run changed-output 2
check_run repeat 0
