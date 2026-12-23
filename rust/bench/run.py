#!/usr/bin/env python3
"""Runs the suites of rust/EXPERIMENT.md and reports them.

  run.py images             Build the images, the tools, and the load driver (not timed)
  run.py prepare            Only what 'images' leaves outside Docker, for images that were loaded
  run.py validate           Check the instruments against known values
  run.py trace              Compare the DevTools commands of the variants, with Chrome and the stub
  run.py e2e                Suite A: real Chrome, the four fixtures
  run.py overhead           Suite B: the server alone, behind the DevTools stub
  run.py footprint          Suite C: start-up, memory, and size
  run.py build              Suite D: compile times
  run.py pods               The follow-up on small containers: speed, start-up, and the memory they need
  run.py report             Markdown tables and a CSV of everything measured under --name
  run.py clean              Remove the containers and the network; images and volumes stay

Every suite takes --quick, resumes where it stopped, and refuses to run beside another one. Results are
one JSON file per measurement in rust/bench/work/<name>/<suite>/.
"""

import argparse
import contextlib
import csv
import datetime
import fcntl
import hashlib
import json
import os
import pathlib
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tarfile
import tempfile
import time
import zlib

import results

BENCH = pathlib.Path(__file__).resolve().parent
RUST = BENCH.parent
REPOSITORY = RUST.parent
WORK = BENCH / "work"
FIXTURES = REPOSITORY / "benchmarks" / "fixtures"
SECCOMP = REPOSITORY / "deploy" / "seccomp" / "chromium.json"
DRIVER = WORK / "driver" / "Atli.Reports.Benchmarks.Load.dll"

PREFIX = "rustexp-bench"
NETWORK = PREFIX
TOOLS = f"{PREFIX}:tools"
IMAGES = {
    "atli": f"{PREFIX}:atli",
    "atli-b": f"{PREFIX}:atli",
    "atli-jit": f"{PREFIX}:atli-jit",
    "rust": "rustexp-server:rust",
}
# Variants that only run when they are named: one image under a second name, and with a setting.
EXTRA_IMAGES = {"rust-b": IMAGES["rust"], "rust-pipe": IMAGES["rust"]}
SETTINGS = {"rust-pipe": {"ReportsEngine__Browser__Transport": "Pipe"}}
# Suites A to C keep at most eight of this machine's ten CPUs busy; suite D fills eight.
BUSY_LOAD = 12
LIMITS = ["--cpus", "2", "--memory", "2g", "--memory-swap", "2g"]

# Suite B. A star around the smallest request, one axis at a time, and one corner to see whether the
# axes add up. The HTML is the fixtures', so it has real markup to parse and escape.
HTML = {"8K": "invoice", "446K": "long-table", "1.6M": "assets"}
PDF = {"16K": 16 << 10, "1M": 1 << 20, "8M": 8 << 20}
# One client at a time shows latency and the cost of an idle server's wake-ups; the ends of each axis do.
SHAPES = [
    ("8K", "16K", (1, 16)),
    ("8K", "1M", (16,)),
    ("8K", "8M", (1, 16)),
    ("446K", "16K", (16,)),
    ("1.6M", "16K", (1, 16)),
    ("446K", "8M", (16,)),
]
# The seconds of load before a measurement. The JIT is still compiling after eight with one client in suite
# B, and after ten in suite A, where a conversion takes longer. NativeAOT and Rust need two.
WARMUP = {"e2e": {"atli-jit": 30}, "overhead": {"atli-jit": 10}}
OTHERS_WARMUP = 3
# Fewer samples than this make a 95th percentile one of the slowest few.
SAMPLES_FOR_P95 = 100
# A server that does nothing but answer: what suite C's start-up times consist of besides the server.
CONTROL_START = ["delay", "--port", "8080", "--delay-ms", "0", "--bytes", "2"]
# The stub reads and answers on one thread.
STUB_CPUS = 1
SATURATED = 0.7

OVERHEAD_SETTINGS = {
    # Twice the highest client concurrency: a conversion never waits for a turn.
    "ReportsEngine__Concurrency__MaxConcurrentConversions": "32",
    "ReportsServer__Limits__MaxConcurrentRequestsPerCaller": "128",
    # The default replaces the browser every 1,000 conversions, several times a second here.
    "ReportsEngine__Browser__MaxConversionsPerProcess": "0",
}

DOTNET_SDK = (
    "mcr.microsoft.com/dotnet/sdk:11.0-resolute-aot"
    "@sha256:b9ddcead074e2fc9338c3427f8f0e212e2cd4783ea26c8853ea412221518d1af"
)
# The toolchain image and features of rust/Dockerfile.
RUST_SDK = "rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819"
BUILD_CPUS = 8  # or as many as Docker has
BUILD_LIMITS = ["--memory", "10g", "--memory-swap", "10g"]
EDIT_TEXT = "Failed to open a browser page"


def dotnet_build(command, *options, artifact):
    project = "src/Atli.Reports.Server"
    # The audit asks the network about advisories, and one published after a package fails the restore.
    common = " ".join([*options, "-p:NuGetAudit=false"])
    return {
        "image": DOTNET_SDK,
        "source": "dotnet",
        "cache": "/root/.nuget/packages",
        "RESTORE": f"dotnet restore {project} {common}",
        "COMPILE": f"dotnet {command} {project} {common} --no-restore",
        "INCREMENTAL": f"dotnet {command} {project} {common}",
        "EDIT_DIRECTORY": "src/Atli.Reports.Engine",
        "ARTIFACT": f"find {artifact} -type f ! -name '*.dbg' ! -name '*.pdb' ! -name '*.xml'"
        " -printf '%s\\n' | awk '{ total += $1 } END { print total }'",
        "TREE": "artifacts",
        # NuGet packages arrive compiled, so a clean build is already the server's own code alone.
        "OWN": "",
    }


def rust_build(profile):
    release = " --release" if profile == "release" else ""
    compile_command = f"cargo build --offline -p reports-server --no-default-features --features system{release}"
    return {
        "image": RUST_SDK,
        "source": "rust",
        "cache": "/usr/local/cargo/registry",
        "RESTORE": "cargo fetch --target $(uname -m)-unknown-linux-gnu",
        "COMPILE": compile_command,
        "INCREMENTAL": compile_command,
        "EDIT_DIRECTORY": "crates/reports-engine/src",
        "ARTIFACT": f"stat -c %s target/{profile}/reports-server",
        "TREE": "target",
        "OWN": f"cargo clean --offline{release} $(for crate in crates/*; do echo -p ${{crate#*/}}; done) && {compile_command}",
    }


BUILDS = {
    "atli": dotnet_build("publish", "-c Release", "--use-current-runtime", artifact="artifacts/publish"),
    "atli-jit": dotnet_build(
        "publish", "-c Release", "--use-current-runtime", "-p:PublishAot=false",
        "-p:SelfContained=false", artifact="artifacts/publish",
    ),
    "dotnet-build": dotnet_build("build", artifact="artifacts/bin/Atli.Reports.Server"),
    # Without the analyzers and style rules, which cargo has in clippy, a command of its own.
    "dotnet-build-bare": dotnet_build(
        "build", "-p:RunAnalyzers=false", "-p:EnforceCodeStyleInBuild=false",
        artifact="artifacts/bin/Atli.Reports.Server",
    ),
    "rust-debug": rust_build("debug"),
    "rust-release": rust_build("release"),
}
# `dotnet restore` has no -c; the configuration changes nothing it does.
for build in BUILDS.values():
    build["RESTORE"] = build["RESTORE"].replace(" -c Release", "")


# --- Pure helpers ---------------------------------------------------------------------------------


def blocks(cells, variants, repeats):
    """Every (cell, repeat, order of variants), whole repeats first so that a suite can stop early."""
    for repeat in range(repeats):
        for index, cell in enumerate(cells):
            yield cell, repeat, results.rotate(variants, repeat + index)


def cpu_plan(count):
    """Disjoint CPU sets: two for the server, as in suite A, then the stub's and the generator's."""
    if count < 4:
        sys.exit(f"Suite B needs at least 4 CPUs in Docker, not {count}.")
    if count < 6:
        # The stub has one thread, and a generator that runs out of its CPU discards the run.
        return {"server": "0-1", "stub": "2", "generator": "3"}
    generator = min(count - 1, 7)
    return {"server": "0-1", "stub": "2-3", "generator": f"4-{generator}"}


def expand(cpus):
    first, _, last = cpus.partition("-")
    return set(range(int(first), int(last or first) + 1))


def pinned(entrypoint, cpus):
    """The entry point and command that run a server under tini on `cpus` alone."""
    if len(entrypoint) < 3 or not entrypoint[0].endswith("tini") or entrypoint[1] != "--":
        sys.exit(f"Expected an image that starts its server with tini --, not {entrypoint}")
    return entrypoint[0], ["--", "taskset", "-c", cpus, *entrypoint[2:]]


def image_urls(html):
    """The lengths of the data: image URLs that Chromium repeats in its network events."""
    return [len(url) for url in re.findall(r"""data:image/[^"')\s]+""", html)]


def unix_time(text):
    """Docker's timestamps have nanoseconds, which datetime does not take."""
    return datetime.datetime.fromisoformat(re.sub(r"(\.\d{6})\d*", r"\1", text)).timestamp()


def overhead_defect(record, concurrency, generator_cpus):
    """Why a run of suite B measured something other than the server, if it did."""
    measured, wall = record["measured"], record["measured"]["wall_s"]
    if record["problems"]:
        return f"stub: {record['problems'].splitlines()[0]}"
    if measured["errors"] or not measured["ok"]:
        return f"failed requests: {measured['errors']}"
    if record["browser"]["replaced"]:
        return "the browser was replaced"
    stub = record["browser"]["cpu_s"] / wall / STUB_CPUS
    if stub > SATURATED:
        return f"stub {stub:.0%} busy"
    generator = record["generator"]["cpu_s"] / wall / min(concurrency, generator_cpus)
    if generator > SATURATED:
        return f"generator {generator:.0%} busy"
    return None


def read_trace(text):
    """What a recorder log says each finished page was sent, and the events of the last page.

    Repeats of one command in a row count once: how many reads a PDF takes depends on its size.
    """
    pages, events, browser, finished = {}, {}, set(), []
    for line in text.splitlines():
        match = re.match(r"\s*[\d.]+ (->|<-)\s+\d+ (.*)", line)
        method = match and re.search(r'"method":"([^"]+)"', match[2])
        if not method:
            continue
        # A page's id is the last one in the message; the target events carry it in their params.
        session = re.findall(r'"sessionId":"([^"]+)"', match[2])
        if match[1] == "<-":
            if session:
                events.setdefault(session[-1], []).append(method[1])
        elif not session:
            browser.add(method[1])
        else:
            if method[1] == "IO.close":
                finished.append(session[-1])
            commands = pages.setdefault(session[-1], [])
            if commands[-1:] != [method[1]]:
                commands.append(method[1])
    # Sorted, because the page prepared in advance races the one in use.
    return {
        "pages": sorted(pages[name] for name in finished),
        "events": sorted(events.get(finished[-1], [])) if finished else [],
        "browser": sorted(browser),
    }


# --- Docker and the host --------------------------------------------------------------------------


def execute(command, timeout=600, **options):
    done = subprocess.run(command, capture_output=True, text=True, timeout=timeout, **options)
    if done.returncode:
        raise RuntimeError(
            f"{' '.join(map(str, command))[:300]}\nexit code {done.returncode}\n"
            f"{done.stdout[-1500:]}{done.stderr[-4000:]}"
        )
    return done.stdout


def docker(*arguments, **options):
    return execute(["docker", *map(str, arguments)], **options)


def docker_cpus():
    return int(docker("info", "--format", "{{.NCPU}}"))


def cpu_model():
    """Which processor this is. Cloud machines of one kind have different ones."""
    try:
        if sys.platform == "darwin":
            return execute(["sysctl", "-n", "machdep.cpu.brand_string"]).strip()
        fields = dict(re.findall(r"^(.+?)\s*:\s*(.+)$", execute(["lscpu"]), re.MULTILINE))
        return f"{fields.get('Vendor ID', '')} {fields.get('Model name', '?')}".strip()
    except (OSError, RuntimeError):
        return "unknown processor"


def remove(*names):
    subprocess.run(["docker", "rm", "--force", "--volumes", *names], capture_output=True, check=False)


def inspect(kind, name, template):
    return json.loads(docker(kind, "inspect", "--format", "{{json " + template + "}}", name))


def image_id(image):
    try:
        return inspect("image", image, ".Id")
    except RuntimeError:
        sys.exit(f"The image {image} does not exist. Build it, or leave its variant out with --variants.")


def settings(values):
    return [part for name, value in values.items() for part in ("--env", f"{name}={value}")]


def start_server(image, *options, entrypoint=(), command=()):
    docker(
        "run", "--detach", "--name", f"{PREFIX}-server", "--security-opt", f"seccomp={SECCOMP}",
        *settings({"ReportsServer__Authentication__Mode": "None"}), *options, *entrypoint, image, *command,
    )


def server_log(lines=40):
    logs = subprocess.run(
        ["docker", "logs", "--tail", str(lines), f"{PREFIX}-server"], capture_output=True, text=True, check=False
    )
    return logs.stdout + logs.stderr


def generate_load(url, body, concurrency, *options, cpus=None, ready=True, timeout=300):
    """Runs overhead-load inside the server's PID namespace and returns what it measured."""
    pin = ["--cpuset-cpus", cpus] if cpus else []
    try:
        output = docker(
            "run", "--rm", "--name", f"{PREFIX}-load", "--network", NETWORK, *pin,
            # Reading another user's smaps_rollup takes ptrace access.
            "--pid", f"container:{PREFIX}-server", "--cap-add", "SYS_PTRACE",
            "--volume", f"{body.parent}:/bodies:ro", TOOLS,
            "run", "--url", url, "--body", f"/bodies/{body.name}", "--concurrency", concurrency,
            *(["--ready", "/health/ready"] if ready else []), "--processes", 1, *options, timeout=timeout,
        )
    except RuntimeError as error:
        raise RuntimeError(f"{error}\n{server_log()}") from error
    return json.loads(output)


def request_body(fixture):
    """The request of benchmarks/Atli.Reports.Benchmarks.Load, escaped as most JSON writers do."""
    path = WORK / "bodies" / f"{fixture}.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    options = {
        "paperSize": "a4",
        "margins": {"top": 0.4, "bottom": 0.4, "left": 0.4, "right": 0.4},
        "printBackground": True,
    }
    if fixture == "chart":
        options |= {"waitForSignal": "reportReady", "waitTimeoutSeconds": 20}
    html = (FIXTURES / f"{fixture}.html").read_text()
    path.write_text(json.dumps({"html": html, "options": options}, ensure_ascii=False))
    return path


def environment(images):
    info = json.loads(docker("info", "--format", "{{json .}}"))
    head = execute(["git", "-C", REPOSITORY, "rev-parse", "--short", "HEAD"]).strip()
    # The Rust sources need not be committed, so they are identified by their contents.
    sources = sorted([*RUST.glob("crates/*/src/**/*.rs"), *RUST.glob("crates/*/Cargo.toml"), RUST / "Cargo.toml", RUST / "Cargo.lock"])
    rust = hashlib.sha256(b"".join(str(path.relative_to(RUST)).encode() + path.read_bytes() for path in sources))
    return {
        "started": datetime.datetime.now(datetime.UTC).isoformat(timespec="seconds"),
        "commit": head,
        "rust_sources": rust.hexdigest()[:12],
        "host": f"{cpu_model()}, {os.cpu_count()} CPUs, {platform.platform()}",
        "docker": f"{info['ServerVersion']}, {info['OperatingSystem']}, kernel {info['KernelVersion']}, "
        f"{info['NCPU']} CPUs, {info['MemTotal'] / 2**30:.1f} GiB",
        # Not their names: those say what else its owner works on.
        "other_containers": info["ContainersRunning"],
        "images": {name: image_id(image) for name, image in images.items()},
        "load_before": os.getloadavg(),
    }


@contextlib.contextmanager
def exclusive():
    """Two timed suites at once would measure each other."""
    WORK.mkdir(exist_ok=True)
    with (WORK / "lock").open("w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit("Another suite is running.")
        yield


class Store:
    """The results of one suite, one file each, so that an interrupted suite resumes."""

    def __init__(self, options, suite, images, planned):
        self.directory = WORK / options.name / suite
        if options.fresh:
            shutil.rmtree(self.directory, ignore_errors=True)
        self.directory.mkdir(parents=True, exist_ok=True)
        self.suite, self.planned, self.done = suite, planned, 0
        self.environment = environment(images)
        self.failures = 0
        self.started = time.monotonic()
        for record in self.records():
            now = self.environment["images"].get(record["variant"])
            if now and record["image"] != now:
                sys.exit(f"{self.directory} holds results of another {record['variant']} image. Use --fresh or --name.")
        self.session = self.directory / f"session-{int(time.time())}.json"
        self.session.write_text(json.dumps(self.environment, indent=1))
        print(f"{suite}: {planned} measurements into {self.directory}, load {os.getloadavg()[0]:.1f}", flush=True)

    def path(self, cell, variant, repeat):
        return self.directory / f"{cell}__{variant}__r{repeat}.json"

    def records(self):
        return [json.loads(path.read_text()) for path in sorted(self.directory.glob("*__r*.json"))]

    def missing(self, cell, variant, repeat):
        if self.path(cell, variant, repeat).exists():
            self.done += 1
            return False
        return True

    def measure(self, cell, variant, repeat, action, describe=lambda data: ""):
        """Runs `action` unless its result exists. A failure is reported and left for the next run."""
        if not self.missing(cell, variant, repeat):
            return
        load = os.getloadavg()
        try:
            data = action()
        except (RuntimeError, subprocess.TimeoutExpired, json.JSONDecodeError) as error:
            self.failures += 1
            print(f"FAILED {cell} {variant} r{repeat}: {error}", file=sys.stderr, flush=True)
            if self.failures == 3:
                sys.exit("Three measurements failed; stopping.")
            return
        self.save(cell, variant, repeat, data, load, describe(data))

    def save(self, cell, variant, repeat, data, load, text):
        record = {
            "suite": self.suite, "cell": cell, "variant": variant, "repeat": repeat,
            "image": self.environment["images"].get(variant),
            "load_before": load, "load_after": os.getloadavg(), "data": data,
        }
        path = self.path(cell, variant, repeat)
        partial = path.with_suffix(".partial")
        partial.write_text(json.dumps(record))
        partial.replace(path)
        if record["load_after"][0] > BUSY_LOAD:
            text += "  (busy machine)"
        self.done += 1
        elapsed = time.monotonic() - self.started
        print(f"[{self.done}/{self.planned}] {elapsed:5.0f}s {cell:<22} {variant:<12} r{repeat} {text}", flush=True)

    def finish(self):
        self.environment |= {
            "finished": datetime.datetime.now(datetime.UTC).isoformat(timespec="seconds"),
            "load_after": os.getloadavg(),
        }
        self.session.write_text(json.dumps(self.environment, indent=1))
        if self.failures:
            sys.exit(f"{self.failures} measurements failed; run the command again to repeat them.")


def choose(names, wanted):
    """The names that `wanted` lists, in full or, when no name is exactly that, in part."""
    if not wanted:
        return names
    chosen = set()
    for part in wanted.split(","):
        matches = {part} & set(names) or {name for name in names if part in name}
        if not matches:
            sys.exit(f"Nothing matches {part}. Known: {', '.join(names)}")
        chosen |= matches
    return [name for name in names if name in chosen]


def chosen_images(options):
    images = dict(IMAGES)
    images.update(pair.split("=", 1) for pair in options.image)
    if options.variants:
        names = options.variants.split(",")
        images = EXTRA_IMAGES | images
        if unknown := set(names) - set(images):
            sys.exit(f"Unknown variants {unknown}. Known: {', '.join(images)}")
        images = {name: images[name] for name in names}
    return images


def ensure_network():
    subprocess.run(["docker", "network", "create", NETWORK], capture_output=True, check=False)


# --- Suite A --------------------------------------------------------------------------------------


def e2e(options):
    images = chosen_images(options)
    if unknown := set(images) - set(IMAGES | EXTRA_IMAGES):
        sys.exit(f"The load driver has no target {unknown}.")
    repeats = 1 if options.quick else options.repeats
    # Two conversions run at once on two CPUs, so four clients would queue as sixteen do.
    fixtures, levels = ["invoice", "assets", "chart", "long-table"], [1, 16]
    cells = [f"{fixture}-c{level}" for fixture in fixtures for level in levels]
    cells = choose(cells, options.cells or ("assets-c16" if options.quick else None))
    store = Store(options, "e2e", images, len(cells) * len(images) * repeats)
    for cell, repeat, order in blocks(cells, list(images), repeats):
        order = [variant for variant in order if store.missing(cell, variant, repeat)]
        if not order:
            continue
        fixture, level = cell.rsplit("-c", 1)
        # The slower documents need longer for enough samples.
        duration = 2 if options.quick else {"long-table": 20, "assets": 12}.get(fixture, 8)
        for variant in order:
            warmup = 1 if options.quick else WARMUP["e2e"].get(variant, OTHERS_WARMUP)
            e2e_run(store, images, cell, variant, repeat, fixture, level, warmup, duration)
    store.finish()


def e2e_run(store, images, cell, variant, repeat, fixture, level, warmup, duration, cpus="2", memory="2g", keep_failures=False):
    raw = store.directory / "raw"
    load = os.getloadavg()
    name = f"{cell}-{variant}-r{repeat}"
    execute(
        ["dotnet", DRIVER, "run", "--mode", "rust-experiment", "--targets", variant,
         "--fixtures", fixture, "--concurrency", level, "--warmup", str(warmup),
         "--duration", str(duration), "--timeout", "60", "--cpus", cpus, "--memory", memory,
         "--atli-image", images.get("atli", IMAGES["atli"]), "--atli-jit-image", images.get("atli-jit", IMAGES["atli-jit"]),
         "--rust-image", images[variant] if variant.startswith("rust") else IMAGES["rust"], "--atli-port", "18444",
         "--project-name", f"{PREFIX}-e2e", "--out", raw, "--name", name],
        cwd=REPOSITORY, timeout=900,
    )
    for data in json.loads((raw / f"{name}.json").read_text())["cells"]:
        if data.get("failure") and not keep_failures:
            store.failures += 1
            print(f"FAILED {name} {data['target']}: {data['failure']}", file=sys.stderr)
            continue
        text = data.get("failure") or f"{data['docsPerSecond']:.1f} docs/s, {(data.get('cpuSeconds') or 0) / max(data['succeeded'], 1):.3f} CPU s/doc"
        store.save(cell, data["target"], repeat, data, load, text)


def e2e_row(record):
    data = record["data"]
    good = data["succeeded"]
    errors = data["requests"] - good
    if not good or errors:
        return {}, f"{errors} of {data['requests']} requests failed"
    server = data.get("serverCpuSeconds")
    return {
        "docs_s": data["docsPerSecond"],
        "p50_ms": data["latency"]["p50"],
        "p95_ms": data["latency"]["p95"] if good >= SAMPLES_FOR_P95 else None,
        "cpu_ms_doc": data["cpuSeconds"] / good * 1000,
        "server_cpu_ms_doc": None if server is None else server / good * 1000,
        "container_mb": data["memoryPeakSampledBytes"] / 1e6,
        "server_rss_mb": (data.get("serverPeakRssBytes") or 0) / 1e6 or None,
    }, None


# --- Suite B --------------------------------------------------------------------------------------


def overhead(options):
    images = chosen_images(options)
    duration, settle, repeats = (2, 1, 1) if options.quick else (5, 5, options.repeats)
    cells = [f"html{html}-pdf{pdf}-c{level}" for html, pdf, levels in SHAPES for level in levels]
    quick = "html8K-pdf16K-c16,html446K-pdf8M-c16"
    cells = choose(cells, options.cells or (quick if options.quick else None))
    plan = cpu_plan(docker_cpus())
    write_stub_launcher(plan["stub"])
    ensure_network()
    store = Store(options, "overhead", images, len(cells) * len(images) * repeats)
    for cell, repeat, order in blocks(cells, list(images), repeats):
        for variant in order:
            store.measure(
                cell, variant, repeat,
                lambda: overhead_run(
                    images[variant], SETTINGS.get(variant, {}), cell, plan,
                    1 if options.quick else WARMUP["overhead"].get(variant, OTHERS_WARMUP), duration, settle,
                ),
                lambda data: f"{data['measured']['per_second']:8.0f}/s "
                f"{data['server']['cpu_s'] / max(data['measured']['ok'], 1) * 1000:8.3f} server CPU ms/request "
                f"{data['defect'] or ''}",
            )
    store.finish()


def write_stub_launcher(cpus):
    launcher = WORK / "bin" / "fake-browser.sh"
    launcher.write_text(f'#!/bin/sh\n# Off the server\'s CPUs, which a child would inherit.\nexec taskset -c {cpus} /bench/fake-browser "$@"\n')
    launcher.chmod(0o755)


def stub_settings(pdf_bytes, html):
    variables = {
        "FAKE_BROWSER_PDF_BYTES": pdf_bytes,
        "FAKE_BROWSER_IMAGES": ",".join(map(str, image_urls(html))),
        "FAKE_BROWSER_LOG": "/tmp/fake-browser.log",
    }
    prefix = "ReportsEngine__Browser__EnvironmentVariables__"
    return {"ReportsEngine__Browser__ExecutablePath": "/bench/fake-browser.sh"} | {
        prefix + name: value for name, value in variables.items() if value != ""
    }


def overhead_run(image, extra, cell, plan, warmup, duration, settle):
    html, pdf, level = re.fullmatch(r"html(.+)-pdf(.+)-c(\d+)", cell).groups()
    fixture, pdf_bytes, level = HTML[html], PDF[pdf], int(level)
    settle = settle if level > 1 else 0
    body = request_body(fixture)
    entrypoint, command = pinned(inspect("image", image, ".Config.Entrypoint"), plan["server"])
    remove(f"{PREFIX}-server", f"{PREFIX}-load")
    try:
        start_server(
            image, "--network", NETWORK, "--memory", "2g", "--memory-swap", "2g",
            "--cpuset-cpus", f"{plan['server'][0]}-{plan['stub'][-1]}",
            "--volume", f"{WORK / 'bin'}:/bench:ro",
            *settings(OVERHEAD_SETTINGS | extra | stub_settings(pdf_bytes, (FIXTURES / f"{fixture}.html").read_text())),
            entrypoint=["--entrypoint", entrypoint], command=command,
        )
        record = generate_load(
            f"http://{PREFIX}-server:8080/convert", body, level, "--expect-bytes", pdf_bytes,
            "--warmup", warmup, "--duration", duration, "--settle", settle, cpus=plan["generator"],
        )
        record["problems"] = docker("exec", f"{PREFIX}-server", "sh", "-c", "cat /tmp/fake-browser.log 2>/dev/null || true")
    finally:
        remove(f"{PREFIX}-server")
    record["defect"] = overhead_defect(record, level, len(expand(plan["generator"])))
    return record


def overhead_row(record):
    data = record["data"]
    count, wall = max(data["measured"]["ok"], 1), data["measured"]["wall_s"]
    server, stub = data["server"]["cpu_s"], data["browser"]["cpu_s"]
    # Only the concurrent cells wait after the load.
    settled = not record["cell"].endswith("-c1")
    known = server + stub + data["generator"]["cpu_s"]
    return {
        "requests_s": data["measured"]["per_second"],
        "p50_ms": data["measured"]["latency_ms"]["p50"],
        "p99_ms": data["measured"]["latency_ms"]["p99"],
        "server_cpu_ms": server / count * 1000,
        "peak_rss_mb": data["loaded"]["server"]["memory"]["peak_rss"] / 1e6,
        "peak_pss_mb": data["server"]["peak_pss_sampled"] / 1e6,
        "settled_rss_mb": data["settled"]["server"]["memory"]["rss"] / 1e6 if settled else None,
        "settled_pss_mb": data["settled"]["server"]["memory"]["pss"] / 1e6 if settled else None,
        "stub_share": stub / (stub + server) * 100,
        "stub_busy": stub / wall / STUB_CPUS * 100,
        "foreign_cpus": max(data["machine"]["cpu_s"] - known, 0) / wall,
    }, data["defect"]


# --- Suite C --------------------------------------------------------------------------------------


# The .NET server launches the browser before it listens, so with its defaults even /health/live waits for
# Chrome. The second cell leaves the browser out and times the server's own start.
STARTS = {"startup": {}, "startup-no-warmup": {"ReportsEngine__Browser__WarmUpOnStartup": "false"}}


def footprint(options):
    images = chosen_images(options)
    starts, repeats, load, settle = (1, 1, 2, 1) if options.quick else (20, options.repeats, 10, 10)
    # Compressing the layers takes most of a minute by itself.
    parts = choose(["size", *STARTS, "memory"], options.cells or (",".join([*STARTS, "memory"]) if options.quick else None))
    launches = [part for part in parts if part in STARTS]
    control = "startup-no-warmup" in launches
    planned = len(images) * (len(launches) * starts + ("memory" in parts) * repeats + ("size" in parts)) + control * starts
    ensure_network()
    store = Store(options, "footprint", images | ({"control": TOOLS} if control else {}), planned)
    if "size" in parts:
        sizes = None
        for variant in images:
            if store.missing("size", variant, 0):
                sizes = sizes or image_sizes(images)
                data = sizes[variant]
                store.save("size", variant, 0, data, os.getloadavg(), f"{data['compressed_bytes'] / 1e6:.1f} MB compressed")
    if launches:
        # One start of each that is not recorded, so that every recorded one finds its files cached.
        for variant in images:
            if not all(store.path(cell, variant, repeat).exists() for cell in launches for repeat in range(starts)):
                startup_run(images[variant], SETTINGS.get(variant, {}))
        for cell, repeat, order in blocks(launches, [*images, "control"], starts):
            for variant in order:
                if variant == "control" and cell == "startup":
                    continue
                image, command = (TOOLS, CONTROL_START) if variant == "control" else (images[variant], ())
                store.measure(cell, variant, repeat, lambda: startup_run(image, STARTS[cell] | SETTINGS.get(variant, {}), command),
                              lambda data: f"live {data['run_to_live_s']:.3f} s, ready {data.get('run_to_ready_s', 0):.3f} s")
    if "memory" in parts:
        for cell, repeat, order in blocks(["memory"], list(images), repeats):
            for variant in order:
                store.measure(cell, variant, repeat, lambda: memory_run(images[variant], SETTINGS.get(variant, {}), load, settle),
                              lambda data: f"idle {data['idle']['server']['memory']['pss'] / 1e6:.1f} MB")
    store.finish()


def startup_run(image, extra, command=(), limits=LIMITS):
    """Times one start twice: on the host's clock from `docker run`, and on Docker's from the create call.

    The probe lends the server its network namespace, so it polls loopback: a refused connection
    answers at once, where one to an address that does not exist yet would wait for ARP.
    """
    paths = ["/health/live"] + (["/health/ready"] if "ReportsEngine__Browser__WarmUpOnStartup" not in extra else [])
    remove(f"{PREFIX}-server", f"{PREFIX}-probe")
    probe = subprocess.Popen(
        ["docker", "run", "--rm", "--name", f"{PREFIX}-probe", "--network", NETWORK, TOOLS,
         "probe", "--port", "8080", "--paths", ",".join(paths), "--timeout", "60"],
        stdout=subprocess.PIPE, text=True,
    )
    seen = {}
    try:
        with probe.stdout:
            json.loads(probe.stdout.readline())
            started = time.time()
            start_server(image, "--network", f"container:{PREFIX}-probe", *limits, *settings(extra), command=command)
            returned = time.time()
            for line in probe.stdout:
                event = json.loads(line)
                seen[event["event"]] = (time.time(), event["unix_s"])
        if probe.wait(10) or set(seen) != set(paths):
            raise RuntimeError(f"the server did not become ready\n{server_log()}")
        created = unix_time(inspect("container", f"{PREFIX}-server", ".Created"))
        running = unix_time(inspect("container", f"{PREFIX}-server", ".State.StartedAt"))
    finally:
        remove(f"{PREFIX}-server", f"{PREFIX}-probe")
        probe.wait(10)
    times = {"docker_run_s": returned - started}
    for path in paths:
        name, (here, there) = path.rpartition("/")[2], seen[path]
        times |= {
            f"run_to_{name}_s": here - started,
            f"create_to_{name}_s": there - created,
            f"process_to_{name}_s": there - running,
        }
    return times


def container_memory():
    """What `docker stats` shows: the container's memory without the page cache it could give back."""
    text = docker("exec", f"{PREFIX}-server", "sh", "-c",
                  "cat /sys/fs/cgroup/memory.current; grep '^inactive_file ' /sys/fs/cgroup/memory.stat")
    current, inactive = re.findall(r"\d+", text)
    return int(current) - int(inactive)


def memory_run(image, extra, load, settle):
    remove(f"{PREFIX}-server", f"{PREFIX}-load")
    url, body = f"http://{PREFIX}-server:8080/convert", request_body("assets")
    try:
        start_server(image, "--network", NETWORK, *LIMITS, *settings(extra))
        idle = generate_load(url, body, 1, "--settle", settle)
        idle_container = container_memory()
        loaded = generate_load(url, body, 4, "--duration", load, "--settle", settle)
        settled_container = container_memory()
    finally:
        remove(f"{PREFIX}-server")
    if loaded["measured"]["errors"]:
        raise RuntimeError(f"failed requests: {loaded['measured']['first_error']}")
    return {
        "idle": idle["settled"] | {"container": idle_container},
        "loaded": loaded["loaded"],
        "settled": loaded["settled"] | {"container": settled_container},
        "requests": loaded["measured"]["ok"],
    }


def image_sizes(images):
    layers = {image: inspect("image", image, ".RootFS.Layers") for image in set(images.values())}
    shared = set.intersection(*map(set, layers.values())) if len(layers) > 1 else set()
    sizes = {}
    for image, ids in layers.items():
        own = {layer.removeprefix("sha256:") for layer in ids if layer not in shared}
        known, found = {layer.removeprefix("sha256:") for layer in ids}, {}
        with subprocess.Popen(["docker", "save", image], stdout=subprocess.PIPE) as save:
            with tarfile.open(fileobj=save.stdout, mode="r|", bufsize=1 << 20) as archive:
                for member in archive:
                    digest = pathlib.PurePosixPath(member.name).name
                    if not member.isfile() or digest in known - own:
                        continue
                    stream = archive.extractfile(member)
                    if digest in own:
                        found[digest] = measure_layer(stream)
                        continue
                    # Docker with containerd's store saves layers as they were pulled, compressed and
                    # named after that; the image lists them by the digest of their contents.
                    with tempfile.TemporaryFile() as layer:
                        digest = unpack_layer(stream, layer)
                        if digest in own:
                            layer.seek(0)
                            found[digest] = measure_layer(layer)
        if own != set(found):
            raise RuntimeError(f"docker save {image} did not hold the layers {own - set(found)}")
        app = docker("run", "--rm", "--entrypoint", "sh", image, "-c", "cd /app && find . -type f -printf '%s %p\\n'")
        files = {line.split(" ", 1)[1]: int(line.split(" ", 1)[0]) for line in app.splitlines()}
        sizes[image] = {
            "shared_layers": len(shared),
            "own_layers": [{"bytes": size, "gzip_bytes": packed} for size, packed in found.values()],
            "uncompressed_bytes": sum(size for size, _ in found.values()),
            "compressed_bytes": sum(packed for _, packed in found.values()),
            "app_bytes": sum(files.values()),
            "largest_file": max(files, key=files.get),
            "largest_file_bytes": max(files.values()),
        }
    return {variant: sizes[image] for variant, image in images.items()}


def unpack_layer(stream, target):
    """Writes a possibly gzipped file to `target` uncompressed and returns the SHA-256 of that."""
    chunk = stream.read(1 << 20)
    unpacker = zlib.decompressobj(31) if chunk[:2] == b"\x1f\x8b" else None
    digest = hashlib.sha256()
    while chunk:
        data = unpacker.decompress(chunk) if unpacker else chunk
        digest.update(data)
        target.write(data)
        chunk = stream.read(1 << 20)
    return digest.hexdigest()


def measure_layer(stream):
    """The size of a layer's tar, and of the same tar as a registry would store it (gzip, level 6)."""
    packer = zlib.compressobj(6, zlib.DEFLATED, 31)
    size = packed = 0
    while chunk := stream.read(1 << 20):
        size += len(chunk)
        packed += len(packer.compress(chunk))
    return size, packed + len(packer.flush())


def footprint_row(record):
    data = record["data"]
    if record["cell"] in STARTS:
        return {name: data[name] * 1000 for name in data if name.endswith("_s")}, None
    if record["cell"] == "size":
        return {name: data[name] / 1e6 for name in data if name.endswith("_bytes")}, None
    values = {}
    for moment in ("idle", "loaded", "settled"):
        values[f"{moment}_server_mb"] = data[moment]["server"]["memory"]["pss"] / 1e6
        values[f"{moment}_browser_mb"] = data[moment]["browser"]["memory"]["pss"] / 1e6
        if "container" in data[moment]:
            values[f"{moment}_container_mb"] = data[moment]["container"] / 1e6
    return values, None


# --- Small containers -----------------------------------------------------------------------------


POD_CPUS = ("0.5", "1", "2")
# Seconds of load. A 49-page table takes three to seven of them on half a CPU.
POD_SECONDS = {"invoice": 10, "assets": 15, "long-table": 40}
# One CPU, and twice as many clients as conversions at once: the memory two of the document need together.
POD_MEMORY = {
    "invoice": (96, 128, 160, 192, 256),
    "assets": (128, 192, 256, 320, 384),
    "long-table": (512, 768, 1024, 1280, 1536),
}
POD_CLIENTS = "4"


def pods(options):
    images = chosen_images(options)
    if not options.variants:
        images = {name: images[name] for name in ("atli", "atli-b", "rust")}
    cells = [f"speed-{fixture}-cpu{cpus}" for fixture in POD_SECONDS for cpus in POD_CPUS]
    cells += [f"startup-cpu{cpus}" for cpus in POD_CPUS]
    cells += [f"fit-{fixture}-{memory}MB" for fixture, sizes in POD_MEMORY.items() for memory in sizes]
    quick = "speed-invoice-cpu0.5,startup-cpu0.5,fit-invoice-96MB"
    cells = choose(cells, options.cells or (quick if options.quick else None))
    # Whether a document fits needs no control and fewer repeats: it either fails or does not.
    plans = {
        "speed": (list(images), options.repeats),
        "startup": (list(images), 20),
        "fit": ([name for name in images if name not in results.CONTROL[1:]], 3),
    }
    if options.quick:
        plans = {kind: (variants, 1) for kind, (variants, _) in plans.items()}
    kinds = {kind: [cell for cell in cells if cell.startswith(kind)] for kind in plans}
    planned = sum(len(kinds[kind]) * len(variants) * repeats for kind, (variants, repeats) in plans.items())
    ensure_network()
    store = Store(options, "pods", images, planned)
    for kind, (variants, repeats) in plans.items():
        for cell, repeat, order in blocks(kinds[kind], variants, repeats):
            for variant in order:
                pod_run(options, store, images, kind, cell, variant, repeat)
    store.finish()


def pod_run(options, store, images, kind, cell, variant, repeat):
    if kind == "startup":
        limits = ["--cpus", cell.removeprefix("startup-cpu"), "--memory", "1g", "--memory-swap", "1g"]
        store.measure(cell, variant, repeat, lambda: startup_run(images[variant], {}, limits=limits),
                      lambda data: f"ready {data['process_to_ready_s']:.3f} s")
        return
    if not store.missing(cell, variant, repeat):
        return
    fixture, size = cell.removeprefix(f"{kind}-").rsplit("-", 1)
    if kind == "speed":
        cpus, memory = size.removeprefix("cpu"), "2g"
    else:
        cpus, memory = "1", size.removesuffix("MB") + "m"
    e2e_run(store, images, cell, variant, repeat, fixture, POD_CLIENTS, 1 if options.quick else OTHERS_WARMUP,
            3 if options.quick else POD_SECONDS[fixture], cpus, memory, keep_failures=True)


def pods_row(record):
    if record["cell"].startswith("startup"):
        return {name: record["data"][name] * 1000 for name in ("process_to_ready_s", "run_to_ready_s")}, None
    if record["data"].get("failure"):
        return {}, record["data"]["failure"]
    return e2e_row(record)


def fit_problem(data):
    """What went wrong in a container with little memory, or None."""
    if data.get("failure"):
        return data["failure"]
    if data.get("oomKills"):
        return f"{data['oomKills']} processes killed for memory"
    failed = data["requests"] - data["succeeded"] + data["warmupFailures"]
    return f"{failed} failed" if failed or not data["succeeded"] else None


def fit_table(records):
    lines = ["### The memory a document needs (one CPU, two conversions at once)", "",
             "Runs in which every request succeeded and the kernel killed nothing, and the median PDFs per second of those.", ""]
    runs = {}
    for record in records:
        runs.setdefault(record["cell"], {}).setdefault(record["variant"], []).append(record["data"])
    variants = list(dict.fromkeys(name for by_variant in runs.values() for name in by_variant))
    lines += ["| Limit | " + " | ".join(variants) + " |", "| --- |" + " --- |" * len(variants)]
    for fixture, sizes in POD_MEMORY.items():
        for size in sizes:
            by_variant = runs.get(f"fit-{fixture}-{size}MB")
            if not by_variant:
                continue
            columns = []
            for name in variants:
                data = by_variant.get(name, [])
                problems = [problem for problem in map(fit_problem, data) if problem]
                good = [one["docsPerSecond"] for one in data if not fit_problem(one)]
                text = f"{len(good)} of {len(data)}" + (f", {results.number(statistics.median(good))}/s" if good else "")
                columns.append(text + (f" ({'; '.join(dict.fromkeys(problems))})" if problems else ""))
            lines.append(f"| {fixture}, {size} MB | " + " | ".join(columns) + " |")
    return lines + [""]


# --- Suite D --------------------------------------------------------------------------------------


def build(options):
    variants = options.variants.split(",") if options.variants else list(BUILDS)
    if options.quick and not options.variants:
        variants = ["dotnet-build", "rust-debug"]
    if unknown := set(variants) - set(BUILDS):
        sys.exit(f"Unknown variants {unknown}. Known: {', '.join(BUILDS)}")
    parts = choose(["download", "build"], options.cells or ("build" if options.quick else None))
    repeats = ("build" in parts) * (1 if options.quick else options.repeats)
    # Three are enough to see the network's spread, and are all the package servers should have to bear.
    downloads = ("download" in parts) * min(3, options.repeats)
    images = {name: BUILDS[name]["image"] for name in variants}
    for image in set(images.values()):
        docker("pull", "--quiet", image)
    source = snapshot(options)
    store = Store(options, "build", images, len(variants) * (repeats + downloads))
    for cell, repeat, order in blocks(["download"], variants, downloads):
        for variant in order:
            store.measure(cell, variant, repeat, lambda: download_run(variant, source),
                          lambda data: f"{data['restore']['wall_us'] / 1e6:.1f} s")
    for variant in variants if repeats else ():
        # Restoring into the volume that the timed builds use offline fills it when it is new.
        build_container(variant, source, cache_volume(variant), network="bridge")
    for cell, repeat, order in blocks(["build"], variants, repeats):
        for variant in order:
            store.measure(
                cell, variant, repeat,
                lambda: build_container(variant, source, cache_volume(variant), network="none", compile=True),
                lambda data: f"{data['compile']['wall_us'] / 1e6:.1f} s, then {data['incremental']['wall_us'] / 1e6:.1f} s",
            )
    store.finish()


def cache_volume(variant):
    # Debug and release builds of the Rust server take the same crates.
    return f"{PREFIX}-cache-{'rust' if variant.startswith('rust') else variant}"


def snapshot(options):
    """Copies the sources once, so that every repeat builds the same code while the checkout changes."""
    target = WORK / options.name / "source"
    if target.exists() and not options.fresh:
        return target
    shutil.rmtree(target, ignore_errors=True)
    skip = shutil.ignore_patterns("bin", "obj", "target", "target-*", "Dockerfile*", "*.md")
    dotnet = target / "dotnet"
    dotnet.mkdir(parents=True)
    for name in ("global.json", "Directory.Build.props", "Directory.Packages.props"):
        shutil.copy2(REPOSITORY / name, dotnet)
    for project in ("Engine", "Client", "Hosting", "Server"):
        name = f"src/Atli.Reports.{project}"
        shutil.copytree(REPOSITORY / name, dotnet / name, ignore=skip)
    rust = target / "rust"
    # The benchmark's own crates are not part of the server.
    crates = shutil.ignore_patterns("target", "target-*", "fake-browser", "overhead-load")
    shutil.copytree(RUST / "crates", rust / "crates", ignore=crates)
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copy2(RUST / name, rust)
    return target


def download_run(variant, source):
    volume = f"{PREFIX}-download"
    docker("volume", "create", volume)
    try:
        return build_container(variant, source, volume, network="bridge")
    finally:
        docker("volume", "rm", "--force", volume)


def build_container(variant, source, volume, network, compile=False):
    spec = BUILDS[variant]
    variables = {
        "RESTORE": spec["RESTORE"],
        # The image has this toolchain; rustup would download the components of rust-toolchain.toml.
        "RUSTUP_TOOLCHAIN": "1.100.1",
        "DOTNET_CLI_TELEMETRY_OPTOUT": "1",
        "EDIT_TEXT": EDIT_TEXT,
    }
    if compile:
        variables |= {name: spec[name] for name in ("COMPILE", "INCREMENTAL", "EDIT_DIRECTORY", "ARTIFACT", "TREE", "OWN")}
    remove(f"{PREFIX}-build")
    try:
        output = docker(
            "run", "--rm", "--name", f"{PREFIX}-build", "--network", network, "--init", *BUILD_LIMITS,
            "--cpuset-cpus", f"0-{min(BUILD_CPUS, docker_cpus()) - 1}",
            "--volume", f"{source / spec['source']}:/source:ro", "--volume", f"{volume}:{spec['cache']}",
            "--volume", f"{BENCH / 'build.sh'}:/build.sh:ro", *settings(variables),
            "--entrypoint", "bash", spec["image"], "/build.sh", timeout=3600,
        )
    finally:
        remove(f"{PREFIX}-build")
    steps = [json.loads(line) for line in output.splitlines()]
    return {step.pop("step"): step for step in steps}


def build_row(record):
    data = record["data"]
    if record["cell"] == "download":
        return {"download_s": data["restore"]["wall_us"] / 1e6}, None
    restore, full, again = data["restore"], data["compile"], data["incremental"]
    return {
        "own_s": data.get("own", full)["wall_us"] / 1e6,
        "clean_s": (restore["wall_us"] + full["wall_us"]) / 1e6,
        "clean_cpu_s": (restore["cpu_us"] + full["cpu_us"]) / 1e6,
        "incremental_s": again["wall_us"] / 1e6,
        "peak_mb": max(step["peak_anon_bytes"] for step in data.values() if "peak_anon_bytes" in step) / 1e6,
        "artifact_mb": data["size"]["artifact_bytes"] / 1e6,
        "tree_mb": data["size"]["tree_bytes"] / 1e6,
    }, None


# --- Instruments ----------------------------------------------------------------------------------


def images(options):
    """Builds everything the suites run, and checks that the servers differ only where they should."""
    wanted = set(chosen_images(options).values())
    dockerfile = REPOSITORY / "src/Atli.Reports.Server/Dockerfile"
    if IMAGES["atli"] in wanted:
        docker("build", "--file", without_audit(dockerfile) if options.no_audit else dockerfile, "--tag", IMAGES["atli"], REPOSITORY, timeout=1800)
    if IMAGES["atli-jit"] in wanted:
        docker("build", "--file", BENCH / "Dockerfile.jit", "--tag", IMAGES["atli-jit"], REPOSITORY, timeout=1800)
    docker("build", "--file", RUST / "Dockerfile", "--tag", IMAGES["rust"], REPOSITORY, timeout=1800)
    docker("build", "--file", BENCH / "Dockerfile.tools", "--tag", TOOLS, RUST, timeout=1800)
    prepare(options)


def without_audit(dockerfile):
    """A copy of the .NET Dockerfile whose restore ignores advisories published after the packages.

    It changes no package and no compiler option, so the server is the same.
    """
    WORK.mkdir(exist_ok=True)
    copy = WORK / "Dockerfile.no-audit"
    before = "WORKDIR /src\n"
    text = dockerfile.read_text()
    if text.count(before) != 1:
        sys.exit(f"{dockerfile} has changed: expected one {before!r}")
    copy.write_text(text.replace(before, before + "ENV NuGetAudit=false\n"))
    shutil.copy2(f"{dockerfile}.dockerignore", f"{copy}.dockerignore")
    return copy


def prepare(options):
    """The stub outside its image, where the suites mount it from, and the load driver."""
    (WORK / "bin").mkdir(parents=True, exist_ok=True)
    container = docker("create", TOOLS).strip()
    try:
        docker("cp", "--quiet", f"{container}:/tools/.", WORK / "bin")
    finally:
        remove(container)
    execute(["dotnet", "build", REPOSITORY / "benchmarks/Atli.Reports.Benchmarks.Load", "--configuration", "Release",
             "--nologo", "--verbosity", "quiet", "-p:NuGetAudit=false", "--output", DRIVER.parent], cwd=REPOSITORY)
    layers = {name: inspect("image", image, ".RootFS.Layers") for name, image in chosen_images(options).items()}
    first = next(iter(layers))
    for name, own in layers.items():
        common = sum(one == other for one, other in zip(own, layers[first]))
        print(f"{name:<10} {len(own)} layers, the first {common} shared with {first}")
        # Ubuntu and .NET's dependencies, the browser's packages, the browser, and its library check.
        if common < 7:
            sys.exit(f"{name} does not share the browser and its packages with {first}; the suites would compare those too.")


def validate(options):
    """Checks the instruments: CPU accounting against a process that uses exactly one CPU, or half of one
    under a quota, and the generator's latency against a server with a known delay."""
    ensure_network()
    good = True
    for quota, expected in ((2, 1.0), (0.5, 0.5)):
        remove(f"{PREFIX}-server")
        # The first child of PID 1 counts as the server, and the other as its browser.
        script = ("/tools/overhead-load burn --seconds 60 & sleep 0.2; "
                  "/tools/overhead-load delay --port 8080 --delay-ms 25 --bytes 1000000")
        docker("run", "--detach", "--name", f"{PREFIX}-server", "--network", NETWORK, "--cpuset-cpus", "0-1",
               "--cpus", quota, "--entrypoint", "sh", TOOLS, "-c", script)
        try:
            time.sleep(1)
            data = generate_load(f"http://{PREFIX}-server:8080/", request_body("invoice"), 4,
                                 "--duration", 5, "--expect-bytes", 1_000_000, cpus=cpu_plan(docker_cpus())["generator"], ready=False)
        finally:
            remove(f"{PREFIX}-server")
        used = data["server"]["cpu_s"] + (data["browser"]["cpu_s"] if quota < 1 else 0)
        rate, latency = used / data["measured"]["wall_s"], data["measured"]["latency_ms"]
        checks = {f"CPU {rate:.3f} of {expected}": abs(rate / expected - 1) < 0.03}
        if quota > 1:
            checks[f"p50 {latency['p50']:.2f} ms, minimum {latency['min']:.2f}, for a delay of 25"] = (
                latency["min"] >= 25 and latency["p50"] < 27.5
            )
        for text, passed in checks.items():
            good &= passed
            print(f"{'ok    ' if passed else 'WRONG '} {text}")
    if not good:
        sys.exit("The instruments are off, or something else is using the machine.")


def trace(options):
    """Records what each variant sends its browser, with Chrome and with the stub, and compares."""
    images = chosen_images(options)
    fixtures = ("invoice", "chart", "long-table", "assets")
    chrome = inspect("image", IMAGES["atli"], ".Config.Env")
    chrome = next(value.split("=", 1)[1] for value in chrome if value.startswith("ReportsEngine__Browser__ExecutablePath="))
    logs = WORK / "traces"
    logs.mkdir(parents=True, exist_ok=True)
    logs.chmod(0o777)
    write_stub_launcher("0-1")
    ensure_network()
    traces = {}
    for variant in [name for name in images if name != "atli-b"]:
        for browser, path in (("chrome", chrome), ("stub", "/bench/fake-browser")):
            log = logs / f"{variant}-{browser}.txt"
            log.unlink(missing_ok=True)
            # The images of `assets`. The stub reports them for every document, Chrome for that one.
            urls = image_urls((FIXTURES / "assets.html").read_text())
            prefix = "ReportsEngine__Browser__EnvironmentVariables__"
            remove(f"{PREFIX}-server")
            try:
                start_server(
                    images[variant], "--network", NETWORK, *LIMITS, "--volume", f"{WORK / 'bin'}:/bench:ro",
                    "--volume", f"{logs}:/traces",
                    *settings({
                        "ReportsEngine__Browser__ExecutablePath": "/bench/devtools-recorder",
                        prefix + "RECORDER_BROWSER": path,
                        prefix + "RECORDER_LOG": f"/traces/{log.name}",
                        prefix + "FAKE_BROWSER_IMAGES": ",".join(map(str, urls)),
                    }),
                )
                for fixture in fixtures:
                    generate_load(f"http://{PREFIX}-server:8080/convert", request_body(fixture), 1, "--duration", "0.001")
            finally:
                remove(f"{PREFIX}-server")
            traces[variant, browser] = read_trace(log.read_text())
    reference = traces[next(iter(traces))[0], "chrome"]
    good = True
    for (variant, browser), found in traces.items():
        parts = {"commands": found["pages"] == reference["pages"], "browser commands": found["browser"] == reference["browser"]}
        parts["events"] = found["events"] == reference["events"]
        good &= all(parts.values())
        print(f"{variant:<10} {browser:<7} " + ", ".join(f"{name} {'same' if same else 'DIFFERENT'}" for name, same in parts.items()))
        if not all(parts.values()):
            print(f"  see {logs / f'{variant}-{browser}.txt'}")
    print("One page:", " ".join(reference["pages"][0]))
    if not good:
        sys.exit(1)


def clean(_):
    remove(*(f"{PREFIX}-{name}" for name in ("server", "load", "probe", "build")))
    subprocess.run(["docker", "network", "rm", NETWORK], capture_output=True, check=False)


# --- Report ---------------------------------------------------------------------------------------

REPORTS = {
    "e2e": ("Suite A: end to end", e2e_row, [
        ("docs_s", "Throughput", "docs/s"),
        ("p50_ms", "Median latency", "ms"),
        ("p95_ms", "95th percentile latency", "ms"),
        ("cpu_ms_doc", "Container CPU per document", "ms"),
        ("server_cpu_ms_doc", "Server process CPU per document", "ms"),
        ("container_mb", "Peak container memory, sampled", "MB"),
        ("server_rss_mb", "Peak server RSS", "MB"),
    ]),
    "overhead": ("Suite B: server overhead", overhead_row, [
        ("server_cpu_ms", "Server CPU per request", "ms"),
        ("requests_s", "Throughput", "requests/s"),
        ("p50_ms", "Median latency", "ms"),
        ("p99_ms", "99th percentile latency", "ms"),
        ("peak_rss_mb", "Peak server RSS", "MB"),
        ("peak_pss_mb", "Peak server PSS, sampled", "MB"),
        ("settled_rss_mb", "Settled server RSS", "MB"),
        ("settled_pss_mb", "Settled server PSS", "MB"),
        ("stub_share", "Stub's share of server and stub CPU", "%"),
        ("stub_busy", "Stub thread busy", "%"),
        ("foreign_cpus", "CPUs used by anything else", "CPUs"),
    ]),
    "footprint": ("Suite C: footprint", footprint_row, [
        ("run_to_live_s", "docker run to live", "ms"),
        ("run_to_ready_s", "docker run to ready", "ms"),
        ("process_to_live_s", "Container start to live", "ms"),
        ("process_to_ready_s", "Container start to ready", "ms"),
        ("idle_server_mb", "Idle server PSS", "MB"),
        ("loaded_server_mb", "Server PSS at the end of a load", "MB"),
        ("settled_server_mb", "Server PSS after the load settled", "MB"),
        ("idle_browser_mb", "Idle browser PSS", "MB"),
        ("idle_container_mb", "Idle container memory", "MB"),
        ("settled_container_mb", "Container memory after the load settled", "MB"),
    ]),
    "pods": ("Small containers", pods_row, [
        ("docs_s", "Throughput", "docs/s"),
        ("p50_ms", "Median latency", "ms"),
        ("cpu_ms_doc", "Container CPU per document", "ms"),
        ("server_cpu_ms_doc", "Server process CPU per document", "ms"),
        ("container_mb", "Peak container memory, sampled", "MB"),
        ("server_rss_mb", "Peak server RSS", "MB"),
        ("process_to_ready_s", "Container start to ready", "ms"),
        ("run_to_ready_s", "docker run to ready", "ms"),
    ]),
    "build": ("Suite D: build", build_row, [
        ("download_s", "Download of the dependencies", "s"),
        ("clean_s", "Clean build, dependencies downloaded (NuGet's are compiled, cargo's are source)", "s"),
        ("own_s", "Server's own code, dependencies compiled", "s"),
        ("clean_cpu_s", "CPU time of that build", "s"),
        ("incremental_s", "Build after a one-line engine change", "s"),
        ("peak_mb", "Peak anonymous memory", "MB"),
        ("artifact_mb", "Deployable output, without symbols", "MB"),
        ("tree_mb", "Build tree", "MB"),
    ]),
}


def report(options):
    results.CONTROL = tuple(options.control.split(","))
    base = WORK / options.name
    lines, rows = [f"# Measurements: {options.name}", ""], []
    lines += [
        "Each entry is the median and the full range. Below it"
        f" is the ratio to `{results.CONTROL[0]}`, or why there is none:"
        " by the protocol, a difference counts when an exact rank test gives p ≤ 0.01 and it exceeds the noise"
        f" floor (`{results.CONTROL[0]}` against itself).", "",
    ]
    for suite, (title, extract, metrics) in REPORTS.items():
        directory = base / suite
        records = [json.loads(path.read_text()) for path in sorted(directory.glob("*__r*.json"))]
        if not records:
            continue
        lines += [f"## {title}", ""] + describe_sessions(directory) + [describe_load(records), ""]
        fits = [record for record in records if record["cell"].startswith("fit-")]
        records = [record for record in records if record not in fits]
        table = []
        for record in records:
            values, invalid = extract(record)
            table.append({"cell": record["cell"], "variant": record["variant"], "values": values, "invalid": invalid})
        known = list(BUILDS) if suite == "build" else list(IMAGES)
        found = list(dict.fromkeys(record["variant"] for record in records))
        variants = [name for name in known if name in found] + [name for name in found if name not in known]
        if suite == "build":
            more, more_rows = build_table(table, metrics, variants)
        else:
            more, more_rows = results.tabulate(suite, metrics, table, variants)
        lines += more + (fit_table(fits) if fits else [])
        rows += more_rows
        sizes = [record for record in records if record["cell"] == "size"]
        if sizes:
            lines += size_table(sizes)
            rows += [
                {"suite": suite, "cell": "size", "metric": name, "unit": "MB", "variant": record["variant"], "n": 1, "median": value}
                for record in sizes for name, value in footprint_row(record)[0].items()
            ]
    if not rows:
        sys.exit(f"No results in {base}")
    (base / "report.md").write_text("\n".join(lines))
    with (base / "report.csv").open("w", newline="") as file:
        fields = ["suite", "cell", "metric", "unit", "variant", "n", "median", "min", "max", "share_below_baseline", "ratio_to_baseline", "noise_floor", "verdict"]
        writer = csv.DictWriter(file, fields)
        writer.writeheader()
        writer.writerows(rows)
    print(f"Wrote {base / 'report.md'} and report.csv")


def describe_sessions(directory):
    lines = []
    for path in sorted(directory.glob("session-*.json")):
        one = json.loads(path.read_text())
        after = one.get("load_after")
        lines.append(
            f"- {one['started']}, commit {one['commit']}, Rust sources {one.get('rust_sources')}, {one['host']}; Docker {one['docker']}, "
            f"{one['other_containers']} containers running before; load {one['load_before'][0]:.1f} before, "
            f"{f'{after[0]:.1f} after' if after else 'interrupted'}"
        )
        lines += [f"  - `{name}`: `{digest[:19]}`" for name, digest in one["images"].items()]
    return lines + [""]


def describe_load(records):
    """The machine's load while the suite ran: the one thing that can spoil every number at once."""
    loads = [max(record["load_before"][0], record["load_after"][0]) for record in records]
    text = f"Load average during the {len(loads)} measurements: median {statistics.median(loads):.1f}, highest {max(loads):.1f}."
    busy = sum(load > BUSY_LOAD for load in loads)
    if busy:
        text += f" **{busy} of them ran with more than {BUSY_LOAD}: something else was using the machine.**"
    return text


def build_table(rows, metrics, variants):
    """Builds have no second name for a control: they are compared by their ranges alone."""
    lines, csv_rows = ["| Metric | " + " | ".join(variants) + " |", "| --- |" + " ---: |" * len(variants)], []
    for key, title, unit in metrics:
        cells = []
        for variant in variants:
            values = [row["values"][key] for row in rows if row["variant"] == variant and key in row["values"]]
            cells.append(results.spread_text(values))
            if values:
                csv_rows.append({"suite": "build", "cell": "build", "metric": key, "unit": unit, "variant": variant, **results.summary(values)})
        lines.append(f"| {title} ({unit}) | " + " | ".join(cells) + " |")
    return lines + ["", "A clean build without the dependencies takes the download as well.", ""], csv_rows


def size_table(records):
    lines = [
        f"### Size (MB; {records[0]['data']['shared_layers']} layers are shared by every image and left out)", "",
        "| Variant | Own layers, compressed | Own layers, uncompressed | /app | Largest file in /app |",
        "| --- | ---: | ---: | ---: | ---: |",
    ]
    for record in records:
        data = record["data"]
        sizes = [data[name] / 1e6 for name in ("compressed_bytes", "uncompressed_bytes", "app_bytes", "largest_file_bytes")]
        lines.append(f"| {record['variant']} | " + " | ".join(map(results.number, sizes)) + f" (`{data['largest_file']}`) |")
    return lines + [""]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = {
        "images": images, "prepare": prepare, "validate": validate, "trace": trace, "e2e": e2e, "overhead": overhead,
        "footprint": footprint, "build": build, "pods": pods, "report": report, "clean": clean,
    }
    parser.add_argument("command", choices=commands)
    parser.add_argument("--quick", action="store_true", help="check the pipeline in under a minute; the numbers mean nothing")
    parser.add_argument("--name", help="directory of the results (default main, or quick)")
    parser.add_argument("--repeats", type=int, default=7)
    parser.add_argument("--variants", help="comma-separated, for example atli,atli-b,rust")
    parser.add_argument("--image", action="append", default=[], metavar="VARIANT=IMAGE",
                        help="add a variant or replace its image, for example rust-mimalloc=rustexp-server:mimalloc")
    parser.add_argument("--cells", help="comma-separated parts of cell names, for example c16,html8K-pdf16K-c1")
    parser.add_argument("--fresh", action="store_true", help="discard this suite's earlier results of the same name")
    parser.add_argument("--control", default="atli,atli-b", metavar="NAME,SAME",
                        help="with report: the variant to compare with, and the one that is the same under another name")
    parser.add_argument("--no-audit", action="store_true",
                        help="with images: build .NET although a package has a known vulnerability")
    options = parser.parse_args()
    options.name = options.name or ("quick" if options.quick else "main")
    timed = options.command in ("validate", "e2e", "overhead", "footprint", "build", "pods")
    with exclusive() if timed else contextlib.nullcontext():
        commands[options.command](options)


if __name__ == "__main__":
    main()
