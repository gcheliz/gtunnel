"""Tests for measure-tunnels.py. Local only: CI runs no Python.

    python3 -m unittest discover -s scripts -p 'test_*.py' -v
"""
import contextlib
import importlib.util
import os
import socket
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

_spec = importlib.util.spec_from_file_location("measure_tunnels", Path(__file__).with_name("measure-tunnels.py"))
m = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(m)


def banner_server(banner):
    """A local listener that accepts every connection and writes `banner` (None: never writes)."""
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(16)
    held = []

    def serve():
        while True:
            try:
                conn, _ = listener.accept()
            except OSError:
                return
            held.append(conn)
            if banner is not None:
                conn.sendall(banner)

    threading.Thread(target=serve, daemon=True).start()
    return listener.getsockname()[1]


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@contextlib.contextmanager
def path_without(command):
    """PATH holding only a directory where `command` cannot be found."""
    saved = os.environ.get("PATH")
    with tempfile.TemporaryDirectory() as empty:
        os.environ["PATH"] = empty
        try:
            yield
        finally:
            if saved is None:
                del os.environ["PATH"]
            else:
                os.environ["PATH"] = saved


class FirstByte(unittest.TestCase):
    def test_first_byte_is_timed_when_the_far_end_speaks_first(self):
        port = banner_server(b"SSH-2.0-test\r\n")
        times, silent, refused = m.first_byte_times(port, 3, wait=1.0)
        self.assertEqual((len(times), silent, refused), (3, 0, False))

    def test_a_far_end_that_waits_for_the_client_is_silent_not_slow(self):
        port = banner_server(None)
        times, silent, refused = m.first_byte_times(port, 2, wait=0.2)
        self.assertEqual((times, silent, refused), ([], 2, False))

    def test_a_silent_row_reports_no_first_byte_and_counts_the_silences(self):
        port = banner_server(None)
        row = m.measure(port, 2, {}, first_byte=True, wait=0.2)
        self.assertIsNone(row["first_byte_ms"])
        self.assertEqual(row["silent"], 2)

    def test_a_port_with_no_listener_is_refused_and_the_row_still_prints(self):
        row = m.measure(free_port(), 2, {}, first_byte=True)
        self.assertIs(row["refused"], True)
        self.assertIsNone(row["first_byte_ms"])


class TimeListening(unittest.TestCase):
    def test_time_listening_stops_at_the_listening_line(self):
        began = time.perf_counter()
        r = m.time_listening([sys.executable, "-c",
            "import sys,time; time.sleep(0.2); print('Listening on port [1].', file=sys.stderr, flush=True); time.sleep(30)"], 5)
        self.assertGreaterEqual(r["seconds"], 0.2)
        self.assertLess(r["seconds"], 2)
        self.assertLess(time.perf_counter() - began, 5, "the child was not killed after listening")

    def test_time_listening_reports_a_command_that_dies_first(self):
        r = m.time_listening([sys.executable, "-c", "import sys; print('ERROR: 4003', file=sys.stderr); sys.exit(1)"], 5)
        self.assertEqual(r["exit"], 1)
        self.assertIn("4003", r["error"])

    def test_time_listening_gives_up_at_the_deadline(self):
        r = m.time_listening([sys.executable, "-c", "import time; time.sleep(30)"], 0.5)
        self.assertIsNone(r["exit"])
        self.assertIn("not listening", r["error"])


class Versions(unittest.TestCase):
    def test_versions_survive_a_missing_gcloud(self):
        with path_without("gcloud"):
            v = m.versions()
        self.assertIsNone(v["gcloud"])
        self.assertIsNone(v["numpy"])
        self.assertEqual(v["python"], ".".join(map(str, sys.version_info[:3])))


class Summary(unittest.TestCase):
    def test_summary_of_runs(self):
        self.assertEqual(m.summary([1.0, 2.0, 3.0]), {"median": 2.0, "p95": 3.0, "max": 3.0, "samples": 3})


if __name__ == "__main__":
    unittest.main()
