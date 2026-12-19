"""Exercise the polling CLI across independent timer invocations."""

from pathlib import Path
import select
import subprocess
import sys
import tempfile
import unittest

TOOL = Path(__file__).resolve().parents[1] / "scripts" / "poll.py"


class Poll(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.status = self.root / "status"
        self.calls = self.root / "calls"

    def invoke(self, *args, rev="a", config="v1"):
        return subprocess.run(
            [sys.executable, "-I", TOOL, self.status, rev, config, *args],
            cwd=self.root, capture_output=True, text=True, timeout=10,
        )

    def attempt(self, code=0, **kwargs):
        return self.invoke("--", "/bin/sh", "-c", f"cat status >> calls; exit {code}", **kwargs)

    def test_failure_without_report_stays_failed_until_inputs_change(self):
        self.assertEqual(self.attempt(7).returncode, 7)
        for _ in range(3):
            self.assertNotEqual(self.attempt().returncode, 0)
        self.assertEqual(self.status.read_text(), "a v1 failed\n")
        self.assertEqual(self.attempt(9, config="v2").returncode, 9)
        self.assertEqual(self.attempt(rev="b", config="v2").returncode, 0)
        self.assertEqual(self.attempt(1, rev="b", config="v2").returncode, 0)
        self.assertEqual(self.status.read_text(), "b v2 passed\n")
        self.assertEqual(self.calls.read_text(), "a v1 running\na v2 running\nb v2 running\n")

    def test_request_is_for_one_failed_attempt_only(self):
        self.assertNotEqual(self.invoke("--request-retry").returncode, 0)
        self.status.write_text("a v1 failed\n")
        self.assertNotEqual(self.invoke("--request-retry", rev="b").returncode, 0)
        self.assertEqual(self.invoke("--request-retry").returncode, 0)
        self.assertEqual(self.status.read_text(), "a v1 failed\n")
        self.assertEqual(self.attempt(7).returncode, 7)
        self.assertNotEqual(self.attempt().returncode, 0)
        self.assertEqual(self.invoke("--request-retry").returncode, 0)
        self.assertEqual(self.attempt().returncode, 0)
        self.assertNotEqual(self.invoke("--request-retry").returncode, 0)
        self.assertEqual(self.calls.read_text(), "a v1 running\n" * 2)

    def test_pending_retry_expires_on_change(self):
        self.status.write_text("a v1 failed\n")
        self.assertEqual(self.invoke("--request-retry").returncode, 0)
        self.assertEqual(self.attempt(8, rev="b").returncode, 8)
        self.assertNotEqual(self.attempt(rev="b").returncode, 0)
        self.assertFalse((self.root / "status.retry").exists())
        self.assertEqual(self.calls.read_text(), "b v1 running\n")

    def test_interrupt_does_not_release_a_live_build_lock(self):
        command = [sys.executable, "-I", TOOL, self.status, "a", "v1", "--",
                   "/bin/sh", "-c", "echo ready; read line"]
        with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as poll:
            try:
                self.assertTrue(select.select([poll.stdout], [], [], 5)[0])
                self.assertEqual(poll.stdout.readline(), b"ready\n")
                poll.kill()
                poll.wait(timeout=5)
                self.assertNotEqual(self.attempt().returncode, 0)
                self.assertNotEqual(self.invoke("--request-retry").returncode, 0)
                self.assertEqual(self.status.read_text(), "a v1 running\n")
            finally:
                poll.stdin.close()
            self.assertTrue(select.select([poll.stdout], [], [], 5)[0])
            self.assertEqual(poll.stdout.read(), b"")
        self.assertNotEqual(self.attempt().returncode, 0)
        self.assertEqual(self.status.read_text(), "a v1 failed\n")
        self.assertFalse(self.calls.exists())

    def test_malformed_status_is_preserved(self):
        for value in ("", "a v1", "a v1 unknown"):
            self.status.write_text(value)
            self.assertNotEqual(self.attempt().returncode, 0)
            self.assertEqual(self.status.read_text(), value)
        self.assertFalse(self.calls.exists())

    def test_command_start_failure(self):
        self.assertNotEqual(self.invoke("--", "./missing").returncode, 0)
        self.assertEqual(self.status.read_text(), "a v1 failed\n")
        self.assertNotEqual(self.attempt().returncode, 0)
        self.assertFalse(self.calls.exists())


if __name__ == "__main__":
    unittest.main()
