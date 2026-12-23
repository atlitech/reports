"""Starts the server under test, as a container or as a local binary, and cleans it up."""

import atexit
import collections
import itertools
import json
import os
import pathlib
import re
import secrets
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

from . import http, pdf

ROOT = pathlib.Path(__file__).resolve().parents[3]
SECCOMP = ROOT / "deploy" / "seccomp" / "chromium.json"
# Another prefix tells apart the containers of people who share a machine.
RUN = os.environ.get("CONFORMANCE_PREFIX", "rustexp-conformance-") + secrets.token_hex(3)
LABEL = "rustexp-conformance-run"
READY_TIMEOUT = 90

_numbers = itertools.count(1)
_live = set()
_live_lock = threading.Lock()


class Target:
    """What to run; set once by run.py."""

    server = "rust"  # which of the two servers this is, "rust" or "dotnet"
    image = None
    command = None
    extra_env = {}
    fault = None  # a function from faults.py that wraps the server's address
    keep_logs = False

    @classmethod
    def in_docker(cls):
        return cls.image is not None

    @classmethod
    def host(cls):
        """The name under which the server under test reaches this machine."""
        return "host.docker.internal" if cls.in_docker() else "127.0.0.1"


def bind_address():
    """Where fixtures listen so that the server under test can reach them."""
    return "0.0.0.0" if Target.in_docker() and sys.platform.startswith("linux") else "127.0.0.1"


def docker(*arguments, check=True, timeout=60, data=None):
    result = subprocess.run(
        ["docker", *map(str, arguments)], capture_output=True, timeout=timeout, input=data
    )
    if check and result.returncode:
        raise RuntimeError(f"docker {arguments[0]} failed: {result.stderr.decode(errors='replace')}")
    return result.stdout.decode(errors="replace")


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def wait_for(condition, timeout=30, interval=0.05, message="the condition"):
    """Polls until `condition()` is truthy and returns its value."""
    deadline = time.monotonic() + timeout
    while True:
        value = condition()
        if value:
            return value
        if time.monotonic() >= deadline:
            raise AssertionError(f"{message} was not met within {timeout} s")
        time.sleep(interval)


Process = collections.namedtuple("Process", "pid parent state command")


class Server:
    """One running server. Use it as a context manager, or call `stop()`."""

    def __init__(self, env=None, *, ready=True, wait=True, mounts=(), network=None, hosts=None, memory=None, tmpfs=None, volume=None, stack=None, regardless=None):
        """`regardless` holds settings that a test is about, which run.py --env does not change.

        `volume` names a Docker volume for the temporary directory, which other servers can share. `stack` is
        the most a thread's stack may take, in bytes.
        """
        self.name = f"{RUN}-{next(_numbers)}"
        self.env = {
            "ReportsServer__Authentication__Mode": "None",
            **(env or {}),
            **Target.extra_env,
            **(regardless or {}),
        }
        self.env = {key: str(value) for key, value in self.env.items() if value is not None}
        self._stopped = False
        self._proxy = None
        with _live_lock:
            _live.add(self)
        try:
            if Target.in_docker():
                self._start_container(mounts, network, hosts or {}, memory, tmpfs, volume, stack)
            else:
                self._start_process(mounts)
            if Target.fault is not None and wait:
                self._proxy = Target.fault(self.address)
                self.address = self._proxy.address
            if wait:
                self._wait_until_up(ready)
        except BaseException:
            self.stop()
            raise

    # Starting

    def _start_container(self, mounts, network, hosts, memory, tmpfs, volume, stack):
        arguments = [
            "run", "--detach", "--name", self.name, "--label", f"{LABEL}={RUN}",
            "--publish", "127.0.0.1::8080", "--security-opt", f"seccomp={SECCOMP}",
        ]
        if sys.platform.startswith("linux"):
            arguments += ["--add-host", "host.docker.internal:host-gateway"]
        for host, address in hosts.items():
            arguments += ["--add-host", f"{host}:{address}"]
        if network:
            arguments += ["--network", network]
        if memory:  # without swap, as in Kubernetes
            arguments += ["--memory", memory, "--memory-swap", memory]
        if tmpfs:
            arguments += ["--tmpfs", tmpfs]
        if stack:
            arguments += ["--ulimit", f"stack={stack}:-1"]
        if volume:
            arguments += ["--mount", f"type=volume,source={volume},target=/tmp"]
        for source, target in mounts:
            arguments += ["--mount", f"type=bind,source={source},target={target}"]
        for key, value in self.env.items():
            arguments += ["--env", f"{key}={value}"]
        docker(*arguments, Target.image)
        self.temporary = None
        self.address = None
        # The container may already have exited: then it has no port, and _wait_until_up says why.
        published = docker("port", self.name, "8080/tcp", check=False).split()
        if published:
            host, port = published[0].rsplit(":", 1)
            self.address = (host, int(port))

    def _start_process(self, mounts):
        if mounts:
            raise RuntimeError("mounts need --image")
        port = free_port()
        self.address = ("127.0.0.1", port)
        self.temporary = tempfile.mkdtemp(prefix=RUN + "-")
        self._log_path = pathlib.Path(self.temporary + ".log")
        inherited = {key: os.environ[key] for key in ("PATH", "HOME", "LANG") if key in os.environ}
        environment = {
            **inherited, "ASPNETCORE_HTTP_PORTS": str(port),
            "ASPNETCORE_URLS": f"http://127.0.0.1:{port}", "TMPDIR": self.temporary, **self.env,
        }
        command = shlex.split(Target.command)
        # Its own directory, where a .NET server finds its appsettings.json.
        program = [path for path in map(shutil.which, command[:1]) if path] + [p for p in command if os.path.isfile(p)]
        with open(self._log_path, "wb") as log:
            self.process = subprocess.Popen(
                command, env=environment, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                cwd=str(pathlib.Path(program[-1]).resolve().parent) if program else None,
                start_new_session=True,
            )

    def _wait_until_up(self, ready):
        path = "/health/ready" if ready else "/health/live"
        deadline = time.monotonic() + READY_TIMEOUT
        last = "no answer"
        while time.monotonic() < deadline:
            if self.exit_code() is not None or self.address is None:
                raise RuntimeError(f"the server exited during startup:\n{self.logs()[-3000:]}")
            try:
                last = self.get(path, timeout=5)
                if last.status == 200:
                    return
            except (OSError, http.NoResponse) as error:
                last = error
            time.sleep(0.05)
        raise RuntimeError(f"{path} never answered 200 ({last}):\n{self.logs()[-3000:]}")

    # Requests

    def connect(self, timeout=60.0):
        return http.Connection(self.address, timeout)

    def request(self, method, path, body=None, headers=(), timeout=60.0):
        with self.connect(timeout) as connection:
            connection.send_request(method, path, headers, body)
            return connection.read_response(head=method == "HEAD")

    def get(self, path, headers=(), timeout=60.0):
        return self.request("GET", path, headers=headers, timeout=timeout)

    def post(self, body, headers=(), content_type="application/json", path="/convert", timeout=60.0):
        """POST /convert with a body given as bytes, text, or an object to encode as JSON."""
        return self.request("POST", path, encode(body), json_headers(content_type, headers), timeout)

    def convert(self, html, headers=(), **options):
        return self.post({"html": html, "options": options} if options else {"html": html}, headers)

    def pdf(self, html, headers=(), **options):
        response = self.convert(html, headers, **options)
        if response.status != 200 or not response.complete:
            raise AssertionError(f"the conversion failed: {response}")
        return pdf.Pdf(response.body)

    def start(self, html, headers=(), timeout=60.0, **options):
        """Sends a conversion and returns its connection without waiting for the answer."""
        connection = self.connect(timeout)
        body = encode({"html": html, "options": options} if options else {"html": html})
        connection.send_request("POST", "/convert", json_headers("application/json", headers), body)
        return connection

    # Looking inside

    def logs(self):
        if Target.in_docker():
            result = subprocess.run(["docker", "logs", self.name], capture_output=True, timeout=30)
            return (result.stdout + result.stderr).decode(errors="replace")
        return self._log_path.read_text(errors="replace") if self._log_path.exists() else ""

    def exit_code(self):
        """The exit code, or None while the server runs."""
        if Target.in_docker():
            state = json.loads(docker("inspect", "--format", "{{json .State}}", self.name))
            return state["ExitCode"] if state["Status"] == "exited" else None
        return self.process.poll()

    def wait_for_exit(self, timeout=60):
        if Target.in_docker():
            try:
                return int(docker("wait", self.name, timeout=timeout))
            except subprocess.TimeoutExpired:
                processes = docker("top", self.name, "-eo", "pid,ppid,stat,wchan:20,etime,args", check=False)
                raise AssertionError(
                    f"still running after {timeout} s\n{processes[:4000]}\n{self.logs()[-4000:]}"
                ) from None
        return self.process.wait(timeout)

    def shell(self, script, check=True, data=None, root=False):
        """Runs a script as the server's user, where the server runs; `data` is its input.

        `root` may look into every process of a container, also one that forbids its own user to.
        """
        data = None if data is None else data.encode()
        if Target.in_docker():
            more = ([] if data is None else ["--interactive"]) + (["--privileged", "--user", "0"] if root else [])
            return docker("exec", *more, self.name, "sh", "-c", script, check=check, data=data)
        return subprocess.run(["sh", "-c", script], capture_output=True, check=check, input=data).stdout.decode()

    def processes(self):
        """The server's process and everything below it, zombies included."""
        if Target.in_docker():
            script = (
                "for d in /proc/[0-9]*; do s=$(cat $d/stat 2>/dev/null) || continue; "
                "printf '%s\\001' \"$s\"; tr '\\000\\n' '  ' < $d/cmdline 2>/dev/null; "
                "printf '\\002'; done"
            )
            found = {}
            for entry in self.shell(script).split("\x02"):
                if "\x01" not in entry:
                    continue
                stat, command = entry.split("\x01", 1)
                match = re.match(r"(\d+) \((.*)\) (\S) (\d+)", stat, re.S)
                pid, name, state, parent = match.groups()
                found[int(pid)] = Process(int(pid), int(parent), state, command.strip() or f"[{name}]")
            root = 1
        else:
            listing = subprocess.run(
                ["ps", "-axo", "pid=,ppid=,stat=,command="], capture_output=True, check=True
            ).stdout.decode(errors="replace")
            found = {}
            for line in listing.splitlines():
                pid, parent, state, *command = line.split(None, 3)
                found[int(pid)] = Process(int(pid), int(parent), state[0], "".join(command))
            root = self.process.pid

        def below(pid):
            if pid not in found:
                return []
            children = [p.pid for p in found.values() if p.parent == pid and p.pid != pid]
            return [found[pid]] + [q for child in children for q in below(child)]

        return below(root)

    def process(self):
        """The server itself; in a container, an init process starts it."""
        root, *below = self.processes()
        return below[0] if Target.in_docker() else root

    def peak_memory(self):
        """The most memory the server's process has had, without its browser, in megabytes; needs /proc."""
        status = self.shell(f"cat /proc/{self.process().pid}/status")
        return int(re.search(r"VmHWM:\s+(\d+) kB", status)[1]) * 1024 / 1e6

    def browser(self):
        """The browser's main process, or None."""
        # It has a debugging port or a debugging pipe.
        candidates = [
            p for p in self.processes()
            if "--remote-debugging-p" in p.command and "--type=" not in p.command and p.state != "Z"
        ]
        # Some builds fork before they exec; the outermost process is the browser.
        ids = {p.pid for p in candidates}
        return next((p for p in candidates if p.parent not in ids), None)

    def renderers(self):
        return [p for p in self.processes() if "--type=renderer" in p.command and p.state != "Z"]

    def kill(self, pid, name="KILL"):
        self.shell(f"kill -{name} {pid}")

    def temporary_entries(self):
        """What is in the server's temporary directory; also works once it has stopped."""
        if not Target.in_docker():
            return sorted(os.listdir(self.temporary))
        if self.exit_code() is None:
            return self.shell("ls -A /tmp").split()
        changed = [line[2:] for line in docker("diff", self.name).splitlines() if line[0] in "AC"]
        return sorted({path.split("/")[2] for path in changed if path.startswith("/tmp/")})

    # Stopping

    def terminate(self):
        """Sends SIGTERM without waiting."""
        if Target.in_docker():
            docker("kill", "--signal", "TERM", self.name)
        else:
            self.process.send_signal(signal.SIGTERM)

    def stop(self):
        """Removes the server at once; shutdown tests use terminate() first."""
        if self._stopped:
            return
        self._stopped = True
        if self._proxy is not None:
            self._proxy.close()
        if Target.in_docker():
            docker("rm", "--force", "--volumes", self.name, check=False)
        elif hasattr(self, "process"):
            if self.process.poll() is None:
                self.process.terminate()
                try:
                    self.process.wait(10)
                except subprocess.TimeoutExpired:
                    pass
            try:
                os.killpg(self.process.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
            self.process.wait()
            shutil.rmtree(self.temporary, ignore_errors=True)
            self._log_path.unlink(missing_ok=True)
        with _live_lock:
            _live.discard(self)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.stop()


def encode(body):
    if isinstance(body, bytes):
        return body
    if isinstance(body, str):
        return body.encode("utf-8")
    return json.dumps(body, ensure_ascii=False).encode("utf-8")


def json_headers(content_type, headers):
    pairs = list(headers.items()) if isinstance(headers, dict) else list(headers)
    return ([("Content-Type", content_type)] if content_type is not None else []) + pairs


class StartAttempts:
    """Runs the server with configurations it must refuse, many of them in one idle container."""

    TIMEOUT = 20

    def __init__(self):
        self.name = f"{RUN}-{next(_numbers)}"
        if Target.in_docker():
            config = json.loads(docker("inspect", "--format", "{{json .Config}}", Target.image))
            command = (config.get("Entrypoint") or []) + (config.get("Cmd") or [])
            self._command = [part for part in command if part not in ("/usr/bin/tini", "--")]
            docker("run", "--detach", "--name", self.name, "--label", f"{LABEL}={RUN}", "--init",
                   "--entrypoint", "sleep", Target.image, "3600")

    def run(self, env):
        """The exit code and the output; fails if the server keeps running."""
        if not Target.in_docker():
            server = Server(env, wait=False)
            try:
                return server.wait_for_exit(self.TIMEOUT), server.logs()
            except subprocess.TimeoutExpired:
                raise AssertionError("the server started") from None
            finally:
                server.stop()
        env = {"ReportsServer__Authentication__Mode": "None", **env, **Target.extra_env}
        env = {key: str(value) for key, value in env.items() if value is not None}
        variables = [part for key, value in env.items() for part in ("--env", f"{key}={value}")]
        result = subprocess.run(
            ["docker", "exec", *variables, self.name, "timeout", str(self.TIMEOUT), *self._command],
            capture_output=True, timeout=self.TIMEOUT + 60,
        )
        if result.returncode == 124:  # timeout's own
            raise AssertionError("the server started")
        return result.returncode, (result.stdout + result.stderr).decode(errors="replace")

    def close(self):
        if Target.in_docker():
            docker("rm", "--force", self.name, check=False)


def clean_up():
    """Removes whatever a failed or interrupted run left behind."""
    for server in list(_live):
        server.stop()
    for path in pathlib.Path(tempfile.gettempdir()).glob(RUN + "-*"):
        shutil.rmtree(path) if path.is_dir() else path.unlink()
    if Target.in_docker():
        leftovers = docker("ps", "-aq", "--filter", f"label={LABEL}={RUN}", check=False).split()
        if leftovers:
            docker("rm", "--force", "--volumes", *leftovers, check=False)
        for network in docker("network", "ls", "-q", "--filter", f"label={LABEL}={RUN}", check=False).split():
            docker("network", "rm", network, check=False)


atexit.register(clean_up)
