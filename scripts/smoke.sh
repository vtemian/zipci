#!/bin/sh
set -eu
umask 077
profile=$(realpath "${1:?provide a sealed profile.toml}")
state=$(mktemp -d)
trap 'rm -rf "$state"' EXIT
zipci check
for pass in cold warm; do
    strace -ff -e trace=execve -o "$state/$pass.trace" zipci run --jobs 2 \
        --state "$state/cache" --profile "$profile" --artifacts "$state/$pass"
    cmp Cargo.toml "$state/$pass/first/manifest"
    test "$(cat "$state/$pass/second/status")" = ready
done
count_launches() {
    awk '/execve\(.*"--api-sock".* = 0$/ {count++} END {print count+0}' "$@"
}
test "$(count_launches "$state"/cold.trace.*)" = 2
test "$(count_launches "$state"/warm.trace.*)" = 0
echo "Two cold launches, zero warm launches; both artifact sets verified."
