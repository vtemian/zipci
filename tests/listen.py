"""Run with python3 tests/listen.py /path/to/zipci. Only uses IPv4 loopback."""
import hmac
import http.client
import json
from pathlib import Path
import re
import secrets
import select
import shlex
import subprocess
import sys
import tempfile
import time


def wait_for_lines(log, expected):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        lines = log.read_text().splitlines() if log.exists() else []
        if lines == expected:
            return
        time.sleep(0.02)
    raise AssertionError(f"expected {expected}, observed {lines}")


def check(port, key, log, release):
    def send(sha, want, *, event="push", changed=False, delivery=None, **edits):
        data = {"repository": {"full_name": "sample/app"}, "ref": "refs/heads/main",
                "deleted": False, "after": sha, "note": "utf-8 ✓"}
        data.update(edits)
        body = json.dumps(data, ensure_ascii=False).encode()
        headers = {
            "Content-Type": "application/json",
            "X-GitHub-Event": event,
            "X-GitHub-Delivery": delivery or secrets.token_hex(16),
            "X-Hub-Signature-256": "sha256=" + hmac.digest(key, body, "sha256").hex(),
        }
        client = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
        try:
            client.request("POST", "/github", body + (b"\n" if changed else b""), headers)
            reply = client.getresponse()
            reply.read()
            if reply.status != want:
                raise AssertionError(f"expected {want}, received {reply.status}")
        finally:
            client.close()

    first, obsolete, final = "a" * 40, "b" * 40, "c" * 64
    send(first, 401, changed=True)
    send(first, 204, event="ping")
    send(first, 204, ref="refs/heads/another")
    send(first, 204, repository={"full_name": "other/app"})
    send(first, 204, deleted=True)
    send("0" * 40, 400)
    send("invalid", 400)
    delivery = secrets.token_hex(16)
    send(first, 202, delivery=delivery)
    wait_for_lines(log, [first])
    send(first, 204)  # same signed body with a different delivery header
    send(obsolete, 204, delivery=delivery)
    send(obsolete, 202)
    send(final, 202)
    wait_for_lines(log, [first])
    release.touch()
    wait_for_lines(log, [first, final])


def main(binary):
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp).resolve()
        key = secrets.token_hex(32).encode()
        secret, handler = work / "key", work / "handler"
        log, release = work / "seen", work / "release"
        secret.write_bytes(key + b"\n")
        secret.chmod(0o600)
        # Keep the first invocation alive until every push has a response.
        handler.write_text(
            "#!/bin/sh\nset -eu\ntest \"$#\" -eq 1\n"
            f"printf '%s\\n' \"$1\" >> {shlex.quote(str(log))}\n"
            f"n=0\nwhile [ ! -f {shlex.quote(str(release))} ] && [ \"$n\" -lt 200 ]; do\n"
            "  sleep 0.05\n  n=$((n+1))\ndone\n"
        )
        handler.chmod(0o700)
        proc = subprocess.Popen(
            [binary, "listen", "--repo", "sample/app", "--ref", "refs/heads/main",
             "--secret-file", secret, "--listen", "127.0.0.1:0", "--handler", handler],
            stdin=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
        )
        try:
            if not select.select([proc.stderr], [], [], 5)[0]:
                raise RuntimeError("listener did not become ready")
            line = proc.stderr.readline().strip()
            match = re.fullmatch(r"Listening for signed pushes on 127\.0\.0\.1:(\d+)", line)
            if not match:
                raise RuntimeError(f"unexpected startup output {line!r}")
            check(int(match[1]), key, log, release)
            print("Signed loopback pushes verified, replays rejected, pending work coalesced.")
        finally:
            release.touch()
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            proc.stderr.close()


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "zipci")
