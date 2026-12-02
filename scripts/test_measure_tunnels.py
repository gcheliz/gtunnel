"""Tests for measure-tunnels.py. Local only: CI runs no Python.

    python3 -m unittest discover -s scripts -p 'test_*.py' -v
"""
import contextlib
import importlib.util
import os
import signal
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


def banner_server(banner, close=False):
    """A local listener that accepts every connection and writes `banner` (None: never writes).
    With close, it closes each connection straight away instead."""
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
            if close:
                conn.close()
                continue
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
        times, silent, closed, refused = m.first_byte_times(port, 3, wait=1.0)
        self.assertEqual((len(times), silent, closed, refused), (3, 0, 0, False))

    def test_a_far_end_that_waits_for_the_client_is_silent_not_slow(self):
        port = banner_server(None)
        times, silent, closed, refused = m.first_byte_times(port, 2, wait=0.2)
        self.assertEqual((times, silent, closed, refused), ([], 2, 0, False))

    def test_a_silent_row_reports_no_first_byte_and_counts_the_silences(self):
        port = banner_server(None)
        row = m.measure(port, 2, {}, first_byte=True, wait=0.2)
        self.assertIsNone(row["first_byte_ms"])
        self.assertEqual(row["silent"], 2)

    def test_a_far_end_that_closes_before_a_byte_is_closed_not_silent(self):
        port = banner_server(None, close=True)
        times, silent, closed, refused = m.first_byte_times(port, 3, wait=1.0)
        self.assertEqual((times, silent, closed, refused), ([], 0, 3, False))

    def test_a_row_keeps_closed_apart_from_silent(self):
        row = m.measure(banner_server(None, close=True), 2, {}, first_byte=True, wait=1.0)
        self.assertEqual((row["silent"], row["closed"]), (0, 2))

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

    def test_time_listening_sees_a_listening_line_a_python_child_left_in_its_stdout_buffer(self):
        # gcloud prints `Listening on port [N].` with log.out, to stdout, which Python
        # block-buffers when it is a pipe, and then keeps running.
        r = m.time_listening([sys.executable, "-c",
            "import time; print('Listening on port [1].'); time.sleep(30)"], 5)
        self.assertIn("seconds", r, r)
        self.assertLess(r["seconds"], 2)

    def test_time_listening_reports_a_command_that_dies_first(self):
        r = m.time_listening([sys.executable, "-c", "import sys; print('ERROR: 4003', file=sys.stderr); sys.exit(1)"], 5)
        self.assertEqual(r["exit"], 1)
        self.assertIn("4003", r["error"])

    def test_time_listening_gives_up_at_the_deadline(self):
        r = m.time_listening([sys.executable, "-c", "import time; time.sleep(30)"], 0.5)
        self.assertIsNone(r["exit"])
        self.assertIn("not listening", r["error"])


def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def gone_soon(pid, seconds=3.0):
    end = time.time() + seconds
    while time.time() < end:
        if not alive(pid):
            return True
        time.sleep(0.05)
    return False


SPAWNS_A_GRANDCHILD = (
    "import subprocess,sys,time;"
    "g=subprocess.Popen([sys.executable,'-c','import time; time.sleep(30)']);"
    "open(sys.argv[1],'w').write(str(g.pid));"
    "print('Listening on port [1].', file=sys.stderr, flush=True); time.sleep(30)"
)


class TimeListeningCleanup(unittest.TestCase):
    def test_listening_kills_the_whole_process_group(self):
        with tempfile.TemporaryDirectory() as d:
            pidfile = os.path.join(d, "pid")
            r = m.time_listening([sys.executable, "-c", SPAWNS_A_GRANDCHILD, pidfile], 10)
            grandchild = int(Path(pidfile).read_text())
        self.assertIn("seconds", r)
        self.assertTrue(gone_soon(grandchild), "the command's own child outlived the measurement")

    def test_an_interrupt_kills_the_command_and_returns_promptly(self):
        with tempfile.TemporaryDirectory() as d:
            pidfile = os.path.join(d, "pid")
            script = "import os,sys,time; open(sys.argv[1],'w').write(str(os.getpid())); time.sleep(60)"
            timer = threading.Timer(1.0, lambda: signal.raise_signal(signal.SIGINT)) if hasattr(signal, "raise_signal") else None
            timer = timer or threading.Timer(1.0, lambda: os.kill(os.getpid(), signal.SIGINT))
            began = time.perf_counter()
            timer.start()
            with self.assertRaises(KeyboardInterrupt):
                m.time_listening([sys.executable, "-c", script, pidfile], 30)
            elapsed = time.perf_counter() - began
            child = int(Path(pidfile).read_text())
        self.assertLess(elapsed, 8)
        self.assertTrue(gone_soon(child), "Ctrl-C left the measured command running")


class GcloudSitePackages(unittest.TestCase):
    def config_with_virtenv(self, d, enabled):
        os.makedirs(os.path.join(d, "virtenv", "bin"))
        open(os.path.join(d, "virtenv", "bin", "activate"), "w").close()
        if enabled:
            open(os.path.join(d, "virtenv", "enabled"), "w").close()

    def test_an_enabled_virtenv_loads_site_packages(self):
        with tempfile.TemporaryDirectory() as d:
            self.config_with_virtenv(d, enabled=True)
            self.assertTrue(m.gcloud_loads_site_packages({"CLOUDSDK_CONFIG": d}, "/x/virtenv/bin/python3"))

    def test_a_virtenv_that_is_not_enabled_runs_with_dash_s(self):
        with tempfile.TemporaryDirectory() as d:
            self.config_with_virtenv(d, enabled=False)
            self.assertFalse(m.gcloud_loads_site_packages({"CLOUDSDK_CONFIG": d}, "/usr/bin/python3"))

    def test_cloudsdk_python_skips_the_virtenv(self):
        with tempfile.TemporaryDirectory() as d:
            self.config_with_virtenv(d, enabled=True)
            env = {"CLOUDSDK_CONFIG": d, "CLOUDSDK_PYTHON": "/usr/bin/python3"}
            self.assertFalse(m.gcloud_loads_site_packages(env, "/usr/bin/python3"))

    def test_the_sitepackages_variable_loads_site_packages(self):
        with tempfile.TemporaryDirectory() as d:
            env = {"CLOUDSDK_CONFIG": d, "CLOUDSDK_PYTHON_SITEPACKAGES": "1"}
            self.assertTrue(m.gcloud_loads_site_packages(env, "/usr/bin/python3"))

    def test_bundled_python_loads_site_packages(self):
        with tempfile.TemporaryDirectory() as d:
            python = "/sdk/platform/bundledpythonunix/bin/python3"
            self.assertTrue(m.gcloud_loads_site_packages({"CLOUDSDK_CONFIG": d}, python))


class Versions(unittest.TestCase):
    def test_versions_survive_a_missing_gcloud(self):
        with path_without("gcloud"):
            v = m.versions()
        self.assertIsNone(v["gcloud"])
        self.assertIsNone(v["numpy"])
        self.assertEqual(v["python"], ".".join(map(str, sys.version_info[:3])))


class ProcessTree(unittest.TestCase):
    # pid -> (ppid, rss KiB, command): launchd 1, a supervisor, then a jump tunnel's chain:
    # gcloud compute ssh, the ssh that listens, and the gcloud proxy below it.
    TABLE = {
        10: (1, 8000, "/opt/homebrew/opt/gtunnel/bin/gtunnel __supervise --port 3380"),
        11: (10, 120000, "/usr/bin/python3 gcloud.py compute ssh bastion"),
        12: (11, 3500, "/usr/bin/ssh -N -L 3380:db.internal:5432"),
        13: (12, 80000, "/usr/bin/python3 gcloud.py compute start-iap-tunnel bastion 22"),
        20: (1, 9000, "/opt/homebrew/opt/gtunnel/bin/gtunnel __supervise --port 2221"),
        21: (20, 80000, "/usr/bin/python3 gcloud.py compute start-iap-tunnel bastion 22"),
    }

    def test_a_jump_tunnel_counts_the_gcloud_above_its_ssh(self):
        self.assertEqual(m.tunnel_pids([12], self.TABLE), {11, 12, 13})

    def test_a_direct_tunnel_stops_at_the_supervisor(self):
        self.assertEqual(m.tunnel_pids([21], self.TABLE), {21})

    def test_a_listener_without_a_supervisor_stops_below_launchd(self):
        table = {30: (1, 100, "nc -l 9000")}
        self.assertEqual(m.tunnel_pids([30], table), {30})


class GtunnelArgv(unittest.TestCase):
    def test_the_account_goes_to_gtunnel_when_given(self):
        self.assertEqual(m.gtunnel_argv("start", "db", "dev"), ["gtunnel", "--account", "dev", "start", "db"])

    def test_no_account_leaves_gtunnel_on_its_default(self):
        self.assertEqual(m.gtunnel_argv("stop", "db", None), ["gtunnel", "stop", "db"])


class Summary(unittest.TestCase):
    def test_p95_of_twenty_is_the_nineteenth_not_the_max(self):
        self.assertEqual(m.summary([float(n) for n in range(1, 21)])["p95"], 19.0)

    def test_summary_of_runs(self):
        self.assertEqual(m.summary([1.0, 2.0, 3.0]), {"median": 2.0, "p95": 3.0, "max": 3.0, "samples": 3})


if __name__ == "__main__":
    unittest.main()
