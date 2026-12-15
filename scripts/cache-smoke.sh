#!/usr/bin/env bash
# Requires Bash, Git, Python 3 and a Linux KVM worker with a sealed guest profile.
# ZIPCI=/path/to/zipci bash scripts/cache-smoke.sh --profile /path/to/profile.toml
set -euo pipefail
umask 077

if [[ ${1:-} == --profile ]]; then shift; fi
if (( $# != 1 )); then
    echo "Usage: $0 [--profile] PROFILE" >&2
    exit 2
fi
profile=$1
zipci=${ZIPCI:-zipci}
work=$(mktemp -d "${TMPDIR:-/tmp}/zipci-cache-smoke.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
repo=$work/repo
mkdir -p "$repo/inputs" "$repo/mutable" "$work/shared"

# Keep fixture objects, identity, configuration and hooks isolated from the caller.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_COMMON_DIR
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_COUNT=0
export GIT_AUTHOR_NAME=ZipCI GIT_COMMITTER_NAME=ZipCI
export GIT_AUTHOR_EMAIL=smoke@example.invalid GIT_COMMITTER_EMAIL=smoke@example.invalid
git init -q "$repo"
commit_fixture() {
    git -C "$repo" add -- inputs mutable zipci.toml
    git -C "$repo" -c core.hooksPath=/dev/null -c commit.gpgSign=false commit -qm "$1"
}

printf 'one\n' > "$repo/inputs/selected"
printf 'abc\n' > "$repo/inputs/unread"
printf 'clean\n' > "$repo/mutable/source"
printf 'xyz\n' > "$repo/mutable/unread"
cat > "$repo/zipci.toml" <<'TOML'
[jobs.produce]
command = 'cat inputs/selected > "$ZIPCI_OUT/value"'
inputs = ["inputs"]
cache = true
auto_inputs = true

[jobs.consume]
command = 'cat "$ZIPCI_DEPS/produce/value" > "$ZIPCI_OUT/value"'
inputs = []
needs = ["produce"]
cache = true

[jobs.mutate]
command = 'echo dirty > mutable/source; cat mutable/source > "$ZIPCI_OUT/value"'
inputs = ["mutable"]
cache = true
auto_inputs = true
TOML

# Expected values are either "executed" or the reported source for a cache hit.
check_run() {
    local label=$1 state=$work/$2 plan=$work/$1.plan report=$work/$1.report
    local dest=$work/$1.outputs rev fresh=false
    rev=$(git -C "$repo" rev-parse HEAD)
    local args=(--repo "$repo" --rev "$rev" --state "$state" --profile "$profile"
                --shared-cache "$work/shared")
    if [[ ! -e $state ]]; then fresh=true; fi
    "$zipci" plan "${args[@]}" > "$plan"
    if [[ $fresh == true && -e $state ]]; then
        echo "plan created worker state during $label" >&2
        exit 1
    fi
    "$zipci" run "${args[@]}" --jobs 2 --report "$report" --artifacts "$dest"
    cmp "$repo/inputs/selected" "$dest/produce/value"
    cmp "$repo/inputs/selected" "$dest/consume/value"
    printf 'dirty\n' | cmp - "$dest/mutate/value"
    python3 - "$label" "$rev" "$plan" "$report" "$dest" "$3" "$4" "$5" <<'PY'
import json
from pathlib import Path
import sys

label, rev, plan_path, report_path, dest, producer, consumer, writer = sys.argv[1:]
plan = json.loads(Path(plan_path).read_text())
report = json.loads(Path(report_path).read_text())
expected = {"produce": producer, "consume": consumer, "mutate": writer}

def check(ok, message):
    if not ok:
        raise SystemExit(f"{label}: {message}")

check(plan["commit"] == report["commit"] == rev, "wrong revision")
check(report["passed"] is True, "run failed")
check(plan["jobs"].keys() == report["jobs"].keys() == expected.keys(), "wrong job set")
starts = sum(value == "executed" for value in expected.values())
check(report["executed"] == starts and report["hits"] == len(expected) - starts, "wrong totals")
observed = {"observed", "observed-content"}
check(report["shared_hits"] == list(expected.values()).count("shared"), "wrong shared total")
check(report["observed_hits"] == sum(x in observed for x in expected.values()), "wrong observed total")
check(report["waited_hits"] == 0, "unexpected wait in single runner")
for name, want in expected.items():
    before, after = plan["jobs"][name], report["jobs"][name]
    pending = name == "consume" and producer == "executed"
    planned = "pending" if pending else "miss" if want == "executed" else "hit"
    check(before["status"] == planned, f"{name} expected plan {planned}, got {before}")
    if planned == "hit":
        check(before["source"] == want, f"{name} expected {want} plan hit, got {before}")
    if want in observed:
        check(before["observed_files"] == 1 and before["inputs"] == 2, "wrong observed inputs")
    outcome = after["source"] if after["status"] == "hit" else after["status"]
    check(outcome == want, f"{name} expected {want}, got {after}")
    check({p.name for p in (Path(dest) / name).iterdir()} == {"value"}, "metadata leaked")
print(f"{label}: {starts} executed, {len(expected)-starts} cached in {report['elapsed_ms']} ms")
PY
}

commit_fixture initial
"$zipci" check --repo "$repo"
check_run cold worker-a executed executed executed
check_run exact worker-a local local local
check_run restore worker-b shared shared shared
check_run restored-local worker-b local local local

# Observation indexes are worker-local. Exercise the original observer's state.
printf 'def\n' > "$repo/inputs/unread"
commit_fixture unread
check_run same-size-unread worker-a observed local local

printf 'two\n' > "$repo/inputs/selected"
commit_fixture selected
check_run selected-content worker-a executed executed local

# A size change invalidates observation even when contents were never opened.
# The resulting identical producer artifact keeps the consumer reusable.
printf 'longer\n' > "$repo/inputs/unread"
commit_fixture shape
check_run changed-size worker-a executed local local

# Writing to a tracked source disables guessed reuse across different full keys.
printf 'uvw\n' > "$repo/mutable/unread"
commit_fixture mutation
check_run tracked-write worker-a local local executed
check_run final worker-a local local local

# Promote the strict trace for the exact result already verified on worker-a.
# Neither the recipe nor its inputs change when enabling this policy.
sed '/^\[jobs\.produce\]$/a\
content_only = ["inputs"]
' "$repo/zipci.toml" > "$work/content.toml"
mv "$work/content.toml" "$repo/zipci.toml"
commit_fixture content-policy
check_run content-promote worker-a local local local

# The default changed-size run above had to execute. The opted-in directory
# now permits a resize of an unopened file, even across a different full key.
printf 'longer again\n' > "$repo/inputs/unread"
commit_fixture content-unread
check_run content-unread worker-a observed-content local local

# The selected file is also covered by the policy. Its actual content must
# still invalidate both results. check_run compares both restored artifacts.
printf 'three\n' > "$repo/inputs/selected"
commit_fixture content-selected
check_run content-selected worker-a executed executed local
check_run content-repeat worker-a local local local
