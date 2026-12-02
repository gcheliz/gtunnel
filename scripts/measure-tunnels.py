#!/usr/bin/env python3
"""Measure what running tunnels cost on this machine.

    scripts/measure-tunnels.py PORT [PORT ...]              every tunnel's processes and local accept time
    scripts/measure-tunnels.py --samples 50 PORT            more connections for the percentiles
    scripts/measure-tunnels.py --first-byte PORT [PORT ...] time to the far end's first byte, through IAP
    scripts/measure-tunnels.py --start NAME PORT            seconds from `gtunnel start` to a listening port
    scripts/measure-tunnels.py --start NAME PORT --repeat 5 stop, start and time it 5 times
                                                            (--account ACCOUNT for a tunnel
                                                            outside the default account)
    scripts/measure-tunnels.py --time-listening -- CMD ...  seconds until CMD prints gcloud's
                                                            `Listening on port [` (or ssh's
                                                            `Local forwarding listening on`)

For each local port it finds the processes holding it (one `lsof` listing), the processes
below them and the ones above them up to gtunnel's supervisor (one `ps` snapshot), and adds
up their resident memory. The supervisor is not counted. It then
connects `--samples` times. `connect_ms` is the local accept (loopback), not IAP: the
kernel completes that handshake from gcloud's listen backlog before gcloud opens its
WebSocket. Still, each connect to a direct tunnel costs one IAP connection to the instance
(and a pre-auth sshd line on port 22), so the default of 20 samples is 20 of them. A jump
tunnel's connect opens neither.

`--first-byte` times each connect up to the first byte the far end sends: on a direct
tunnel that is gcloud opening a new IAP WebSocket plus the far end's banner. Only a far
end that speaks first gives one (sshd on port 22 does); one that waits for the client
(Postgres, HTTP), or answers after `--wait` seconds, is counted under `silent`, never as
latency. A connection closed or reset before a byte (gcloud could not reach the far end)
is counted under `closed`.

Every output starts with a `versions` block (gtunnel, gcloud, Python, and whether
gcloud's Python imports NumPy the way gcloud would launch it), so a later run is only
compared against one from the same versions. Throughput is not measured.

It measures what this machine runs, not what IAP allows: Google publishes no limits
(docs/architecture.md, Limits). Run it against 1, 5 and 10 tunnels of each shape.
"""
import argparse
import json
import math
import os
import platform
import queue
import signal
import socket
import statistics
import subprocess
import sys
import threading
import time

LISTENING_MARKERS = ("Listening on port [", "Local forwarding listening on")


def run(argv):
    return subprocess.run(argv, capture_output=True, text=True, check=False).stdout


def output(argv, timeout=60):
    """Stdout of a command that succeeded, else None (missing, failed or hung)."""
    try:
        done = subprocess.run(argv, capture_output=True, text=True, check=False, timeout=timeout)
    except (OSError, subprocess.SubprocessError):
        return None
    return done.stdout if done.returncode == 0 else None


def versions():
    """The versions a run came from; any that cannot be read is None."""
    found = {"gtunnel": None, "gcloud": None, "python": platform.python_version(), "numpy": None}
    gtunnel = output(["gtunnel", "--version"])
    if gtunnel and gtunnel.strip():
        found["gtunnel"] = gtunnel.strip().splitlines()[0]
    gcloud = output(["gcloud", "version", "--format=json"])
    if gcloud:
        try:
            found["gcloud"] = json.loads(gcloud).get("Google Cloud SDK")
        except ValueError:
            pass
    python = output(["gcloud", "info", "--format=value(basic.python_location)"])
    if python and python.strip():
        python = python.strip()
        site = gcloud_loads_site_packages(os.environ, python)
        argv = [python] + ([] if site else ["-S"]) + ["-c", "import numpy"]
        try:
            found["numpy"] = subprocess.run(argv, capture_output=True, check=False, timeout=60).returncode == 0
        except (OSError, subprocess.SubprocessError):
            pass
    return found


def gcloud_loads_site_packages(env, python):
    """Whether gcloud's launcher (bin/gcloud) would run `python` with site-packages, from the
    environment it would start in. It drops -S when CLOUDSDK_PYTHON_SITEPACKAGES or VIRTUAL_ENV
    is set, and sets one of them itself for its bundled Python or, when CLOUDSDK_PYTHON is
    unset, by activating an enabled virtualenv under the gcloud config directory."""
    if env.get("CLOUDSDK_PYTHON_SITEPACKAGES") or env.get("VIRTUAL_ENV"):
        return True
    if env.get("CLOUDSDK_PYTHON"):
        return False
    if "/platform/bundledpython" in python:
        return True
    config = env.get("CLOUDSDK_CONFIG") or os.path.join(env.get("HOME", os.path.expanduser("~")), ".config", "gcloud")
    virtenv = os.path.join(config, "virtenv")
    return os.path.isfile(os.path.join(virtenv, "bin", "activate")) and os.path.isfile(os.path.join(virtenv, "enabled"))


def holders(port):
    """Pids listening on the port."""
    out = run(["lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t"])
    return sorted({int(p) for p in out.split()})


def snapshot():
    """pid -> (ppid, rss in KiB, command), from one ps."""
    table = {}
    for line in run(["ps", "-axo", "pid=,ppid=,rss=,command="]).splitlines():
        parts = line.split(None, 3)
        if len(parts) == 4 and parts[0].isdigit():
            table[int(parts[0])] = (int(parts[1]), int(parts[2]), parts[3])
    return table


def tree(roots, table):
    """The roots and everything below them."""
    seen = set(roots)
    grew = True
    while grew:
        grew = False
        for pid, (ppid, _, _) in table.items():
            if ppid in seen and pid not in seen:
                seen.add(pid)
                grew = True
    return seen


def is_supervisor(command):
    return "gtunnel" in command.split()[0].rsplit("/", 1)[-1]


def tunnel_pids(listeners, table):
    """The processes one tunnel runs: each listener, the processes below it, and the ones
    above it up to gtunnel's supervisor (a jump tunnel's `gcloud compute ssh` sits above the
    `ssh` that listens). The supervisor itself and launchd are not counted."""
    roots = set(listeners)
    for pid in listeners:
        parent = table.get(pid, (1, 0, ""))[0]
        while parent > 1 and parent in table and not is_supervisor(table[parent][2]):
            roots.add(parent)
            parent = table[parent][0]
    return tree(roots, table)


def connect_times(port, samples):
    """Milliseconds to the local accept (loopback, not IAP), and whether the port refused."""
    times = []
    for _ in range(samples):
        began = time.perf_counter()
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=3):
                times.append((time.perf_counter() - began) * 1000)
        except OSError:
            return times, True
    return times, False


def first_byte_times(port, samples, wait=5.0):
    """Milliseconds from connecting to the far end's first byte; how many connections stayed
    silent for `wait` seconds (a far end that waits for the client, or one slower than `wait`);
    how many were closed or reset before a byte (gcloud failing to reach the far end); and
    whether the port refused."""
    times, silent, closed = [], 0, 0
    for _ in range(samples):
        began = time.perf_counter()
        try:
            conn = socket.create_connection(("127.0.0.1", port), timeout=wait)
        except OSError:
            return times, silent, closed, True
        with conn:
            conn.settimeout(max(0.0, wait - (time.perf_counter() - began)))
            try:
                byte = conn.recv(1)
            except socket.timeout:
                silent += 1
                continue
            except OSError:
                byte = b""
            if byte:
                times.append((time.perf_counter() - began) * 1000)
            else:
                closed += 1
    return times, silent, closed, False


def percentile(values, q):
    """Nearest rank: the smallest value with at least q of the values at or below it."""
    ordered = sorted(values)
    return ordered[max(0, math.ceil(len(ordered) * q) - 1)]


def summary(values, count="samples"):
    return {
        "median": round(statistics.median(values), 2),
        "p95": round(percentile(values, 0.95), 2),
        "max": round(max(values), 2),
        count: len(values),
    }


def measure(port, samples, table, first_byte=False, wait=5.0):
    pids = tunnel_pids(holders(port), table)
    row = {
        "port": port,
        "processes": len(pids),
        "rss_mib": round(sum(table[p][1] for p in pids if p in table) / 1024, 1),
        "commands": sorted({table[p][2].split()[0].rsplit("/", 1)[-1] for p in pids if p in table}),
        "first_byte_ms": None,
        "silent": 0,
        "closed": 0,
    }
    if first_byte:
        # The first-byte connects replace the plain ones: each is an IAP connection on a
        # direct tunnel, so taking both would double the cost of a run.
        times, row["silent"], row["closed"], refused = first_byte_times(port, samples, wait)
        if times:
            row["first_byte_ms"] = summary(times)
    else:
        times, refused = connect_times(port, samples)
        if times:
            row["connect_ms"] = summary(times)
    row["refused"] = refused
    return row


def _pump(stream, lines):
    for line in iter(stream.readline, ""):
        lines.put(line)
    lines.put(None)


def _kill_group(child):
    try:
        os.killpg(child.pid, signal.SIGTERM)
    except OSError:
        pass
    try:
        child.wait(timeout=5)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except OSError:
            pass
        child.wait()


def time_listening(argv, deadline=90.0):
    """Seconds from launching argv to its listening line, then stop it and its own children.
    A command that exits first gives its exit code and last output line."""
    # gcloud prints its listening line to stdout, which Python holds in a buffer when
    # stdout is a pipe; unbuffered, the line arrives when it is printed.
    env = dict(os.environ, PYTHONUNBUFFERED="1")
    began = time.perf_counter()
    try:
        child = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                 stderr=subprocess.STDOUT, text=True, start_new_session=True, env=env)
    except OSError as err:
        return {"error": str(err), "exit": None}
    lines = queue.Queue()
    reader = threading.Thread(target=_pump, args=(child.stdout, lines), daemon=True)
    reader.start()
    try:
        return _await_listening(child, lines, began, deadline)
    finally:
        # Also on Ctrl-C: the child is in its own session, so the terminal's SIGINT missed it.
        if child.poll() is None:
            _kill_group(child)
        reader.join(timeout=5)
        if not reader.is_alive():
            child.stdout.close()


def _await_listening(child, lines, began, deadline):
    last = ""
    while True:
        left = deadline - (time.perf_counter() - began)
        if left <= 0:
            _kill_group(child)
            return {"error": f"not listening after {deadline:g}s; last line: {last}", "exit": None}
        try:
            # Short waits: a lock wait is not interrupted by Ctrl-C on macOS.
            line = lines.get(timeout=min(left, 0.2))
        except queue.Empty:
            continue
        if line is None:
            code = child.wait()
            return {"error": last or "exited without output", "exit": code}
        if any(marker in line for marker in LISTENING_MARKERS):
            seconds = round(time.perf_counter() - began, 2)
            _kill_group(child)
            return {"seconds": seconds}
        if line.strip():
            last = line.strip()


def refuses(port):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=1):
            return False
    except OSError:
        return True


def gtunnel_argv(verb, name, account=None):
    """A gtunnel command for one tunnel, in `account` when given, else gtunnel's default."""
    return ["gtunnel"] + (["--account", account] if account else []) + [verb, name]


def start_time(name, port, deadline=60.0, account=None):
    """Seconds from running `gtunnel start NAME` to the port accepting a connection."""
    began = time.perf_counter()
    started = subprocess.run(gtunnel_argv("start", name, account), capture_output=True, text=True, check=False)
    if started.returncode != 0:
        return {"name": name, "error": started.stderr.strip() or started.stdout.strip()}
    while time.perf_counter() - began < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=1):
                return {"name": name, "port": port, "seconds": round(time.perf_counter() - began, 2)}
        except OSError:
            time.sleep(0.1)
    return {"name": name, "port": port, "error": f"not listening after {deadline:.0f}s"}


def repeated_start(name, port, repeat, deadline=60.0, account=None):
    """Stop, wait for the port to refuse, and time `gtunnel start`, `repeat` times."""
    runs = []
    for _ in range(repeat):
        stopped = subprocess.run(gtunnel_argv("stop", name, account), capture_output=True, text=True, check=False)
        if stopped.returncode != 0:
            return {"name": name, "port": port, "error": stopped.stderr.strip() or stopped.stdout.strip(), "runs": runs}
        gone = time.perf_counter() + deadline
        while not refuses(port):
            if time.perf_counter() > gone:
                return {"name": name, "port": port, "error": f"still listening {deadline:.0f}s after stop", "runs": runs}
            time.sleep(0.1)
        one = start_time(name, port, deadline, account)
        if "error" in one:
            return {"name": name, "port": port, "error": one["error"], "runs": runs}
        runs.append(one["seconds"])
    return {"name": name, "port": port, "seconds": summary(runs, count="runs")}


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    command = None
    if "--" in argv:
        at = argv.index("--")
        argv, command = argv[:at], argv[at + 1:]
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("ports", nargs="*", type=int, metavar="PORT")
    parser.add_argument("--samples", type=int, default=20)
    parser.add_argument("--first-byte", action="store_true",
                        help="time each connect to the far end's first byte (an IAP round trip)")
    parser.add_argument("--wait", type=float, default=5.0,
                        help="seconds to wait for a first byte before counting the connect as silent")
    parser.add_argument("--start", metavar="NAME", help="start this tunnel and time it; give its PORT")
    parser.add_argument("--repeat", type=int, help="with --start: stop and start the tunnel this many times")
    parser.add_argument("--account", help="with --start: the gtunnel account that holds the tunnel")
    parser.add_argument("--time-listening", action="store_true",
                        help="time the command after `--` to its listening line")
    parser.add_argument("--deadline", type=float, default=90.0, help="with --time-listening: seconds to give up after")
    args = parser.parse_args(argv)
    found = versions()
    if args.time_listening:
        if not command:
            parser.error("--time-listening needs a command after --")
        print(json.dumps({"versions": found, "listening": time_listening(command, args.deadline)}, indent=2))
        return 0
    if command is not None:
        parser.error("a command after -- needs --time-listening")
    if not args.ports:
        parser.error("give at least one local PORT")
    if args.repeat is not None and not args.start:
        parser.error("--repeat needs --start")
    if args.start:
        if args.repeat is not None:
            if args.repeat < 1:
                parser.error("--repeat must be at least 1")
            result = repeated_start(args.start, args.ports[0], args.repeat, account=args.account)
        else:
            result = start_time(args.start, args.ports[0], account=args.account)
        print(json.dumps({"versions": found, "start": result}, indent=2))
        return 0
    table = snapshot()
    rows = [measure(port, args.samples, table, args.first_byte, args.wait) for port in args.ports]
    total = {
        "tunnels": len(rows),
        "processes": sum(r["processes"] for r in rows),
        "rss_mib": round(sum(r["rss_mib"] for r in rows), 1),
    }
    print(json.dumps({"versions": found, "tunnels": rows, "total": total}, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
