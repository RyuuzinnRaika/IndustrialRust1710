"""Linux process-level regression tests for the Rust maintenance supervisor.

Set MAINTENANCE_SUPERVISOR_TEST_BIN to a locally built supervisor executable.
These tests create only synthetic child processes and a temporary fixture; they
do not start a Minecraft server or operate on an existing world.  pidfd is
required so signals and cleanup address the same observed process, not a
potentially reused numeric PID.  Other platforms skip these Linux-only tests.
"""
from __future__ import annotations

import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import time
import unittest


SERVER = '''#!/usr/bin/env python3
import os
from pathlib import Path
import sys
import time
root = Path(os.environ["MAINTENANCE_SIGNAL_FIXTURE"])
with (root / "started").open("x", encoding="ascii") as output:
    output.write(f"{os.getpid()} {os.getppid()}\\n")
    output.flush()
    os.fsync(output.fileno())
eof_deadline = None
while True:
    line = sys.stdin.readline()
    if line == "/stop\\n":
        (root / "stop_received").write_text("stop\\n", encoding="ascii")
        raise SystemExit(0)
    if not line:
        if eof_deadline is None:
            eof_deadline = time.monotonic() + 5
        if time.monotonic() >= eof_deadline:
            raise SystemExit(0)
        time.sleep(0.05)
'''


@unittest.skipUnless(
    sys.platform.startswith("linux")
    and hasattr(os, "pidfd_open")
    and hasattr(signal, "pidfd_send_signal")
    and os.environ.get("MAINTENANCE_SUPERVISOR_TEST_BIN"),
    "requires Linux pidfd APIs and MAINTENANCE_SUPERVISOR_TEST_BIN",
)
class SupervisorSignals(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="ir1710-supervisor-signal-")
        self.root = Path(self.temp.name)
        (self.root / "world").mkdir()
        self.server = self.root / "synthetic_server.py"
        self.server.write_text(SERVER, encoding="utf-8")
        self.server.chmod(0o700)
        binary = Path(os.environ["MAINTENANCE_SUPERVISOR_TEST_BIN"]).resolve(strict=True)
        env = os.environ.copy()
        env["MAINTENANCE_SIGNAL_FIXTURE"] = str(self.root)
        self.child_fd = None
        self.supervisor_fd = None
        self.supervisor = subprocess.Popen(
            [str(binary), "--server", str(self.server),
             "--world", str(self.root / "world" / "flat.irw"),
             "--backups", str(self.root / "backups"), "--stop-timeout", "5"],
            stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
            env=env,
        )
        self.addCleanup(self._cleanup)
        self.supervisor_fd = os.pidfd_open(self.supervisor.pid)
        deadline = time.monotonic() + 10
        details = None
        while details is None:
            if self.supervisor.poll() is not None:
                self.fail("supervisor exited before synthetic server startup")
            if time.monotonic() >= deadline:
                self.fail("synthetic server startup timed out")
            try:
                parts = (self.root / "started").read_text(encoding="ascii").split()
                if len(parts) == 2:
                    details = tuple(map(int, parts))
            except (FileNotFoundError, ValueError):
                pass
            time.sleep(0.02)
        pid, ppid = details
        self.assertEqual(ppid, self.supervisor.pid)
        candidate_fd = os.pidfd_open(pid)
        try:
            stat = Path(f"/proc/{pid}/stat").read_text(encoding="ascii")
            self.assertEqual(int(stat[stat.rfind(")") + 2:].split()[1]), self.supervisor.pid)
            self.assertIn(str(self.server).encode(), Path(f"/proc/{pid}/cmdline").read_bytes())
            self.assertFalse(self._exited(candidate_fd))
        except BaseException:
            os.close(candidate_fd)
            raise
        self.child_fd = candidate_fd

    @staticmethod
    def _exited(fd):
        poll = select.poll()
        poll.register(fd, select.POLLIN)
        return bool(poll.poll(0))

    def _cleanup(self):
        if self.child_fd is not None:
            if not self._exited(self.child_fd):
                signal.pidfd_send_signal(self.child_fd, signal.SIGTERM)
                poll = select.poll()
                poll.register(self.child_fd, select.POLLIN)
                if not poll.poll(5000):
                    signal.pidfd_send_signal(self.child_fd, signal.SIGKILL)
                    if not poll.poll(5000):
                        raise RuntimeError("owned synthetic server did not exit")
            os.close(self.child_fd)
        if self.supervisor.poll() is None:
            self.supervisor.kill()
            self.supervisor.wait(timeout=5)
        if self.supervisor_fd is not None:
            os.close(self.supervisor_fd)
        if self.supervisor.stdin:
            self.supervisor.stdin.close()
        if self.supervisor.stderr:
            self.supervisor.stderr.close()
        self.temp.cleanup()

    def _expect_graceful_parent_signal(self, signum):
        signal.pidfd_send_signal(self.supervisor_fd, signum)
        self.assertEqual(self.supervisor.wait(timeout=10), 0)
        self.assertTrue((self.root / "stop_received").is_file())
        self.assertTrue(self._exited(self.child_fd))

    def test_sigint_requests_graceful_server_stop(self):
        self._expect_graceful_parent_signal(signal.SIGINT)

    def test_sigterm_requests_graceful_server_stop(self):
        self._expect_graceful_parent_signal(signal.SIGTERM)

    def test_sighup_requests_graceful_server_stop(self):
        self._expect_graceful_parent_signal(signal.SIGHUP)

    def test_child_signal_exit_is_not_reported_as_success(self):
        signal.pidfd_send_signal(self.child_fd, signal.SIGTERM)
        self.assertNotEqual(self.supervisor.wait(timeout=10), 0)
        self.assertTrue(self._exited(self.child_fd))


if __name__ == "__main__":
    unittest.main()
