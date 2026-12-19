"""Run a trusted command once per change of a branch tip or its runner inputs."""

import fcntl
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def read(path):
    try:
        return path.read_text().split()
    except FileNotFoundError:
        return None


def write(path, fields):
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as tmp:
        tmp.write(" ".join(fields) + "\n")
    os.replace(tmp.name, path)


def poll(status, key, command, lock):
    retry = status.with_name(status.name + ".retry")
    previous = read(status)
    if previous is not None and (
        len(previous) != 3 or previous[2] not in ("passed", "failed", "running")
    ):
        sys.exit("Invalid poll status")

    # With the lock held, a leftover running marker means an interrupted attempt.
    if previous == [*key, "running"]:
        previous = [*key, "failed"]
        write(status, previous)

    if command == ["--request-retry"]:
        if previous != [*key, "failed"]:
            sys.exit("No failed attempt for these inputs")
        write(retry, key)
        return 0

    requested = read(retry) == key
    retry.unlink(missing_ok=True)
    if previous == [*key, "passed"]:
        return 0
    if previous == [*key, "failed"] and not requested:
        sys.exit("Skipping unchanged failed build. Change inputs or use --request-retry.")

    write(status, [*key, "running"])
    passed = False
    try:
        # Keep the lock in the build process if this supervisor is killed.
        result = subprocess.run(command[1:], pass_fds=(lock.fileno(),))
        passed = result.returncode == 0
        return result.returncode if result.returncode >= 0 else 128 - result.returncode
    finally:
        write(status, [*key, "passed" if passed else "failed"])


if __name__ == "__main__":
    args = sys.argv[1:]
    key, command = args[1:3], args[3:]
    valid_key = len(key) == 2 and all(field.split() == [field] for field in key)
    run = len(command) >= 2 and command[0] == "--"
    if not valid_key or not (run or command == ["--request-retry"]):
        sys.exit("Usage: poll.py STATUS REVISION CONFIG (--request-retry | -- COMMAND [ARG ...])")

    status = Path(args[0])
    with status.with_name(status.name + ".lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit("Poll already in progress")
        sys.exit(poll(status, key, command, lock))
