"""Characterize Chromium after crashing a real Engine host. Run with --help for inputs."""

import argparse
from collections import defaultdict, deque
import http.client
import json
import os
from pathlib import Path
import platform
from queue import Empty, Queue
import signal
import subprocess
import tempfile
from threading import Thread
import time
from urllib.parse import urlsplit

import psutil

if os.name == "nt":
    from windows_job import WindowsJob, membership


POLL = 0.2
EXIT_BUDGET = 10
GONE = {"gone", psutil.STATUS_DEAD, psutil.STATUS_ZOMBIE}


def endpoint_reachable(endpoint):
    address = urlsplit(endpoint)
    if address.scheme != "ws" or address.hostname not in ("127.0.0.1", "localhost", "::1"):
        raise ValueError(f"Expected a loopback DevTools endpoint, got {endpoint}")
    connection = http.client.HTTPConnection(address.hostname, address.port, timeout=0.5)
    try:
        connection.request("GET", "/json/version")
        response = connection.getresponse()
        if response.status != 200:
            return False
        advertised = json.load(response)["webSocketDebuggerUrl"]
        return urlsplit(advertised).path == address.path
    except (OSError, http.client.HTTPException, ValueError, KeyError):
        return False
    finally:
        connection.close()


class Inventory:
    """Keep observed identities independently of their current parent and PID reuse."""

    def __init__(self, root, temp, job):
        self.root = root
        self.temp = temp
        self.job = job
        self.owned = {}
        self.add(root, "host")

    def add(self, proc, evidence):
        if proc in self.owned:
            return
        # Sandboxed processes can restrict queries. PID/start time is mandatory ownership evidence.
        details = {"pid": proc.pid, "started": proc.create_time(), "ownership": evidence}
        for field, query in (("name", proc.name), ("originalPpid", proc.ppid)):
            try:
                details[field] = query()
            except psutil.AccessDenied:
                details[field] = None
        if os.name == "nt":
            try:
                details["inJob"] = membership(proc.pid, self.job)
            except OSError:
                details["inJob"] = None
        self.owned[proc] = details

    def discover(self):
        # Start every traversal from all identities seen alive, including already reparented ones.
        children = defaultdict(list)
        todo = deque(proc for proc in self.owned if proc.is_running())
        session_valid = self.root.is_running() or not psutil.pid_exists(self.root.pid)
        for candidate in psutil.process_iter(["ppid", "create_time"]):
            children[candidate.info["ppid"]].append(candidate.pid)
            started = candidate.info["create_time"]
            if started is None or started < self.root.create_time() or candidate in self.owned:
                continue
            # Capture a helper that double-forked between samples. Only accept a private session,
            # an explicit fixture job, or a Crashpad database inside this fixture's directory.
            try:
                proc = psutil.Process(candidate.pid)
                if os.name != "nt" and session_valid and os.getsid(proc.pid) == self.root.pid:
                    self.add(proc, "host session")
                    todo.append(proc)
                elif self.job and membership(proc.pid, self.job):
                    self.add(proc, "fixture job")
                    todo.append(proc)
                elif "crashpad" in proc.name().lower():
                    for argument in proc.cmdline():
                        if argument.startswith("--database=") and Path(argument[11:]).is_relative_to(self.temp):
                            self.add(proc, "private Crashpad database")
                            todo.append(proc)
                            break
            except (psutil.NoSuchProcess, psutil.AccessDenied, OSError):
                continue

        visited = set()
        while todo:
            parent = todo.popleft()
            if parent in visited:
                continue
            visited.add(parent)
            for pid in children[parent.pid]:
                try:
                    child = psutil.Process(pid)
                    if (child.ppid() == parent.pid and child.create_time() >= parent.create_time()
                            and parent.is_running()):
                        self.add(child, "descendant")
                        todo.append(child)
                except (psutil.NoSuchProcess, psutil.AccessDenied):
                    continue

    def processes(self):
        records = []
        for proc, detail in self.owned.items():
            status, ppid = "gone", None
            try:
                if proc.is_running():
                    ppid = proc.ppid()
                    status = proc.status()
            except psutil.ZombieProcess:
                status = psutil.STATUS_ZOMBIE
            except psutil.NoSuchProcess:
                pass
            except psutil.AccessDenied:
                status = "unknown"
            records.append({**detail, "status": status, "ppid": ppid})
        return sorted(records, key=lambda p: (p["started"], p["pid"]))

    def kill_owned(self):
        self.discover()
        for proc in self.owned:
            try:
                if proc.is_running():
                    proc.kill()  # psutil checks identity again before signalling.
            except (psutil.NoSuchProcess, psutil.AccessDenied):
                pass


class Fixture:
    def __init__(self, executable, browser, scenario, temp, windows_job):
        self.command = [str(executable), scenario, str(browser)]
        self.temp = temp.resolve()
        self.temp.mkdir()
        self.windows_job = windows_job
        self.child = None
        self.inventory = None
        self.job = None
        self.browsers = []
        self.lines = Queue()

    def start(self):
        env = {**os.environ, **dict.fromkeys(("TMPDIR", "TEMP", "TMP"), str(self.temp))}
        self.child = subprocess.Popen(
            self.command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
            encoding="utf-8", env=env, start_new_session=os.name != "nt",
        )
        root = psutil.Process(self.child.pid)
        if self.windows_job:
            self.job = WindowsJob(root.pid)
        self.inventory = Inventory(root, self.temp, self.job)
        if self.job and not membership(root.pid, self.job):
            raise RuntimeError("Host was not inside the observer's Windows job before launch")

        def read_events():
            try:
                for line in self.child.stdout:
                    self.lines.put(line)
            finally:
                self.lines.put(None)

        Thread(target=read_events, daemon=True).start()
        self.send("start")
        self.expect("ready", timeout=120)

    def send(self, command):
        self.child.stdin.write(command + "\n")
        self.child.stdin.flush()

    def expect(self, event, timeout):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.inventory.discover()
            try:
                line = self.lines.get(timeout=POLL)
            except Empty:
                continue
            if line is None:
                raise RuntimeError(f"Host {self.child.pid} closed stdout while waiting for {event}")
            message = json.loads(line)
            if message["event"] == event:
                return
            if message["event"] != "browser":
                raise ValueError(f"Unexpected host event {message!r}")
            profile = Path(message["profile"]).resolve()
            self.inventory.discover()  # It might have launched while queue.get was waiting.
            proc = psutil.Process(message["pid"])
            if (profile.parent != self.temp or not profile.name.startswith("atli-reports-")
                    or proc not in self.inventory.owned):
                raise ValueError(f"Unverified browser process or private profile: {message!r}")
            self.browsers.append({
                "pid": proc.pid, "started": proc.create_time(), "profile": str(profile),
                "endpoint": message["endpoint"],
            })
        raise TimeoutError(f"Host {self.child.pid} did not signal {event}")

    def snapshot(self):
        self.inventory.discover()
        state = {
            "processes": self.inventory.processes(),
            "browsers": [
                {**b, "profileExists": Path(b["profile"]).is_dir(),
                 "endpointReachable": endpoint_reachable(b["endpoint"])}
                for b in self.browsers
            ],
        }
        if self.job:
            state["outsideFixtureJob"] = [
                {"pid": p["pid"], "started": p["started"]}
                for p in state["processes"] if p["inJob"] is False
            ]
        return state

    def ready_snapshot(self, expected):
        state = self.snapshot()
        browsers = state["browsers"]
        live = {(p["pid"], p["started"]) for p in state["processes"] if p["status"] not in GONE | {"unknown"}}
        root = self.inventory.root
        if self.child.poll() is not None or (root.pid, root.create_time()) not in live:
            raise RuntimeError("Host exited before the observer could verify readiness")
        if (len(browsers) != expected or len({b["pid"] for b in browsers}) != expected
                or any((b["pid"], b["started"]) not in live or not b["endpointReachable"]
                       or not b["profileExists"] for b in browsers)):
            raise RuntimeError("Expected live browser generations with reachable endpoints and private profiles")
        return state

    def stop(self):
        self.send("stop")
        if self.child.wait(timeout=45) != 0:
            raise RuntimeError("Control host failed graceful shutdown")
        roots = {(b["pid"], b["started"]) for b in self.browsers}
        deadline = time.monotonic() + EXIT_BUDGET
        while True:
            state = self.snapshot()
            if (all((p["pid"], p["started"]) not in roots or p["status"] in GONE for p in state["processes"])
                    and all(not b["profileExists"] and not b["endpointReachable"] for b in state["browsers"])):
                return state
            if time.monotonic() >= deadline:
                raise RuntimeError("Graceful shutdown retained a browser root, endpoint or profile")
            time.sleep(POLL)

    def cleanup(self):
        if not self.child:
            return
        try:
            if self.inventory:
                self.inventory.discover()
            if self.child.poll() is None:
                self.child.kill()
            self.child.wait(timeout=10)
            if self.inventory:
                deadline = time.monotonic() + EXIT_BUDGET
                while True:
                    self.inventory.kill_owned()
                    live = [p for p in self.inventory.processes() if p["status"] not in GONE]
                    if not live:
                        break
                    if time.monotonic() > deadline:
                        raise RuntimeError(f"Fixture processes survived observer cleanup: {live}")
                    time.sleep(POLL)
        finally:
            if self.job:
                self.job.close()
            self.child.stdin.close()
            self.child.stdout.close()


def run_scenario(args, scenario, result):
    with tempfile.TemporaryDirectory(prefix="atli-crash-") as work:
        victim = Fixture(args.host, args.browser, scenario, Path(work) / "victim", args.windows_job)
        control = Fixture(args.host, args.browser, "idle", Path(work) / "control", args.windows_job)
        try:
            control.start()
            result["controlBefore"] = control.ready_snapshot(1)
            victim.start()
            result["before"] = victim.ready_snapshot(2 if scenario == "recycle" else 1)
            start = time.monotonic()
            if victim.child.poll() is not None:
                raise RuntimeError("Host exited before the crash signal")
            victim.child.kill()  # The host alone. The observer, its job and the PID namespace stay up.
            result["hostExitCode"] = victim.child.wait(timeout=EXIT_BUDGET)
            expected_code = 1 if os.name == "nt" else -signal.SIGKILL
            if result["hostExitCode"] != expected_code:
                raise RuntimeError(f"Unexpected exit code {result['hostExitCode']} for a killed host")
            result["after"] = []
            for target in (0, 2, EXIT_BUDGET):
                while time.monotonic() - start < target:
                    victim.inventory.discover()
                    time.sleep(min(POLL, max(0, target - (time.monotonic() - start))))
                result["after"].append({"seconds": round(time.monotonic() - start, 3), **victim.snapshot()})
            control.send("render")
            control.expect("rendered", timeout=60)
            control.ready_snapshot(1)  # The successful conversion still used the original control browser.
            result["controlRendered"] = True
            result["controlStopped"] = control.stop()
        finally:
            # Attempt cleanup of both hosts even if observation, startup or the other cleanup failed.
            errors = []
            for name, fixture in (("victim", victim), ("control", control)):
                try:
                    if fixture.inventory:
                        result[f"{name}BeforeCleanup"] = fixture.snapshot()
                except Exception as exc:
                    errors.append(f"{name} snapshot: {exc}")
                try:
                    fixture.cleanup()
                except Exception as exc:
                    errors.append(f"{name} cleanup: {exc}")
            if errors:
                raise RuntimeError("; ".join(errors))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--browser", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--windows-job", action="store_true", help="Assign each host to its own enclosing job")
    parser.add_argument("--require-browser-exit", action="store_true",
                        help="Require all tracked processes to exit and all DevTools endpoints to close within ten seconds")
    args = parser.parse_args()
    for path in (args.host, args.browser):
        if not path.is_absolute() or not path.is_file():
            parser.error(f"Expected an absolute executable path: {path}")
    if args.windows_job and os.name != "nt":
        parser.error("--windows-job requires Windows")
    report = {
        "platform": platform.platform(), "architecture": platform.machine(),
        "host": str(args.host), "browser": str(args.browser),
        "explicitWindowsJob": args.windows_job, "requireBrowserExit": args.require_browser_exit,
        "psutil": psutil.__version__, "scenarios": {},
    }
    try:
        for scenario in ("idle", "active", "recycle"):
            print(f"Observing {scenario}", flush=True)
            result = report["scenarios"][scenario] = {}
            try:
                run_scenario(args, scenario, result)
                last = result["after"][-1]
                live = sum(p["status"] not in GONE | {"unknown"} for p in last["processes"])
                unknown = sum(p["status"] == "unknown" for p in last["processes"])
                reachable = sum(b["endpointReachable"] for b in last["browsers"])
                summary = (f"{scenario} at {last['seconds']}s: {live} live, {unknown} unknown, "
                           f"{reachable} reachable DevTools endpoints")
                print(summary, flush=True)
                if args.require_browser_exit and (live or unknown or reachable):
                    raise RuntimeError(f"Browser exit check failed: {summary}")
            except Exception as exc:
                result["error"] = str(exc)
                raise
    finally:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
