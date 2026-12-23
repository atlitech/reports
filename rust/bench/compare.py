#!/usr/bin/env python3
"""Compares two versions of the Rust server in small containers: better, worse, or not distinguished.

  compare.py                                 the working tree against the previous round (about 15 minutes)
  compare.py --base REV --candidate REV      any two Git revisions, or names of images
  compare.py --base dotnet                   against the .NET server of the working tree
  compare.py --only counts,size              what needs no quiet machine (about 2 minutes)
  compare.py --cells short@1 --only load     one scenario (about 4 minutes)
  compare.py --set full                      every scenario at every size (over an hour)
  compare.py --show NAME                     the summary of an earlier run

Raw results and the summary are in rust/bench/work/compare/<name>/. The same --name resumes, or adds to it.
Exit code 2: a number that users notice is over budget.toml, any number is beyond its stop, or the candidate failed.
README.md says how to read it.
"""

import argparse
import concurrent.futures
import contextlib
import csv
import datetime
import hashlib
import json
import os
import pathlib
import platform
import statistics
import subprocess
import sys
import tempfile
import time
import tomllib

import summary
import verdicts
from containers import (
    BENCH, FIXTURES, REPOSITORY, RUST, SECCOMP, WORK, cpu_model, docker, docker_cpus, exclusive, execute, image_urls,
    inspect, layer_sizes, layers, remove, request_body, unix_time,
)
from verdicts import SIDES

PREFIX = "rustexp-compare"
SERVER, LOAD, SPINNERS = f"{PREFIX}-server", f"{PREFIX}-load", f"{PREFIX}-spinners"
TOOLS, COUNTER = f"{PREFIX}:tools", f"{PREFIX}:counts"
HOME = WORK / "compare"
HISTORY = BENCH / "history.csv"
HISTORY_FIELDS = ["date", "revision", "architecture", "tools", "metric", "scenario", "value", "unit"]

# A document of each kind: its fixture, the pod's memory, seconds of warm-up and of load, and for the counts the size
# of its PDF and the requests to count. The first PDF is all the warm-up that a document of seconds needs.
SCENARIOS = {
    "short": {"fixture": "invoice", "memory": "1g", "warmup": 1.5, "seconds": 6, "pdf": 69_600, "requests": 200},
    "images": {"fixture": "assets", "memory": "1g", "warmup": 2, "seconds": 8, "pdf": 694_733, "requests": 50},
    "scripted": {"fixture": "chart", "memory": "1g", "warmup": 2, "seconds": 7, "pdf": 62_334, "requests": 200},
    "long": {"fixture": "long-table", "memory": "2g", "warmup": 0, "seconds": 5, "pdf": 7_186_708, "requests": 40},
}
CPUS = ("0.5", "1", "2")
SETS = {
    # Each kind that is quick to measure, at the sizes small pods have.
    "quick": ["short@0.5", "images@1", "scripted@1"],
    # What the workflow measures of every change, side by side: 1 GB of Chrome in "long" shows what no other does.
    "change": ["short@0.5", "short@1", "images@1", "scripted@1", "long@2"],
    "full": [f"{scenario}@{cpus}" for scenario in SCENARIOS for cpus in CPUS],
}
PARTS = ("size", "counts", "load")
# Fewer samples make a 95th percentile one of the two slowest.
SAMPLES_FOR_P95 = 30
FAILURES_TO_STOP = 3
# A CPU that takes this much longer for the same work when it is mostly idle makes times of small pods doubtful.
SLOWDOWN = 1.2
# So does this much CPU used by other containers and programs in Docker's machine.
FOREIGN_CPUS = 0.5


# --- Versions -------------------------------------------------------------------------------------


def git(*arguments, check=True, repository=REPOSITORY):
    done = subprocess.run(["git", "-C", repository, *arguments], capture_output=True, text=True, check=False)
    if check and done.returncode:
        sys.exit(f"git {' '.join(arguments)}: {done.stderr.strip()}")
    return done.stdout.strip() if done.returncode == 0 else ""


def changed(repository=REPOSITORY):
    """Whether the server's sources differ from the commit that is checked out."""
    tools = [":!rust/crates/fake-browser", ":!rust/crates/overhead-load"]
    server = ["rust/crates", "rust/Cargo.toml", "rust/Cargo.lock", "rust/Dockerfile"]
    return bool(git("status", "--porcelain", "--", *server, *tools, repository=repository))


def default_base(candidate, repository=REPOSITORY):
    """The newest finished round that `candidate` contains, or where it left main when main has the Rust server."""
    revision = "HEAD" if candidate == "worktree" else candidate
    commit = git("rev-parse", "--verify", f"{revision}^{{commit}}", check=False, repository=repository)
    if not commit:
        sys.exit(f"{candidate} is not a Git revision, so name the --base to compare it with.")
    tags = git("tag", "--list", "rust-round-*", "--merged", commit, "--sort=-version:refname", repository=repository).splitlines()
    for tag in tags:
        # A round is compared with the one before, but changes on top of it with the round itself.
        same = git("rev-parse", f"{tag}^{{commit}}", repository=repository) == commit
        if not same or candidate == "worktree" and changed(repository):
            return tag
    for main in ("origin/main", "main"):
        fork = git("merge-base", commit, main, check=False, repository=repository)
        if fork and git("cat-file", "-t", f"{fork}:rust/Dockerfile", check=False, repository=repository):
            return fork
    if tags:
        return tags[0]  # The first round has only itself: a control.
    sys.exit(f"{candidate} contains no rust-round-* tag, and main has no Rust server. Name a --base.")


def describe(commit):
    """The commit by its distance from the last round; empty for one that this checkout does not have."""
    return git("describe", "--tags", "--always", "--match", "rust-round-*", commit, check=False)


class Version:
    """What is measured: an image, and the revision it was built from when that is known and clean."""

    def __init__(self, name):
        self.name, self.revision = name, None
        if name == "dotnet":
            self.image = build(REPOSITORY, f"{PREFIX}:dotnet", REPOSITORY / "src" / "Atli.Reports.Server" / "Dockerfile")
            self.title = "the .NET server"
        elif name == "worktree":
            self.image = build(REPOSITORY, f"{PREFIX}:worktree")
            head = git("rev-parse", "HEAD")
            self.revision = None if changed() else head
            self.title = describe(head) + (" with changes" if changed() else "")
        elif commit := git("rev-parse", "--verify", "--quiet", f"{name}^{{commit}}", check=False):
            self.revision, self.title = commit, describe(commit)
            with checkout(commit) as tree:
                self.image = build(tree, f"{PREFIX}:{commit[:12]}")
        else:
            found = subprocess.run(["docker", "image", "inspect", name], capture_output=True, text=True, check=False)
            if found.returncode:
                sys.exit(f"{name} is neither a Git revision nor an image.")
            image = json.loads(found.stdout)[0]
            self.image = image["Id"]
            # The workflow builds the images by itself and says from what.
            self.revision = (image["Config"].get("Labels") or {}).get("org.opencontainers.image.revision")
            self.title = self.revision and describe(self.revision) or name


@contextlib.contextmanager
def checkout(commit):
    """The files of a commit, in a directory of their own."""
    with tempfile.TemporaryDirectory(prefix=f"{PREFIX}-") as directory:
        tree = pathlib.Path(directory)
        with subprocess.Popen(["git", "-C", REPOSITORY, "archive", commit], stdout=subprocess.PIPE) as archive:
            subprocess.run(["tar", "-x", "-C", tree], stdin=archive.stdout, check=True)
        if archive.returncode or not (tree / "rust" / "Dockerfile").exists():
            sys.exit(f"{commit[:12]} has no Rust server.")
        yield tree


def build(tree, tag, file=None, context=None, target=None):
    """Builds always: Docker knows better than any hash of ours whether something it copies has changed."""
    started = time.monotonic()
    # Attestations would make the same sources a new image each time.
    docker("build", "--quiet", "--provenance=false", "--file", file or tree / "rust" / "Dockerfile", "--tag", tag, *(["--target", target] if target else []), context or tree, timeout=3600)
    if (seconds := time.monotonic() - started) > 20:
        print(f"Built {tag} in {seconds:.0f} s", file=sys.stderr)
    return inspect("image", tag, ".Id")


def build_tools(counts):
    build(None, TOOLS, BENCH / "Dockerfile.tools", RUST)
    if counts:
        build(None, COUNTER, BENCH / "counts" / "Dockerfile", BENCH / "counts", target="counts")


# --- The machine ----------------------------------------------------------------------------------


@contextlib.contextmanager
def steady_cores():
    """Keeps a Mac's cores at one speed while something is timed.

    macOS puts a virtual CPU that is mostly idle on a slow core at a low clock, so a pod with half a CPU seems to
    need up to four times the CPU for a PDF, and not each time. Six loops keep the virtual CPUs busy. They have the
    lowest weight and priority there are, so they get only time that nothing else wants.
    """
    if sys.platform != "darwin":
        yield
        return
    remove(SPINNERS)
    loops = max(1, min(6, docker_cpus() - 4))
    # They end by themselves should this process be killed.
    script = f"for loop in $(seq {loops}); do nice -n 19 /tools/overhead-load burn --seconds 7200 & done; wait"
    docker("run", "--detach", "--rm", "--name", SPINNERS, "--network", "none", "--cpu-shares", "2", "--entrypoint", "sh", TOOLS, "-c", script)
    try:
        yield
    finally:
        remove(SPINNERS)


def slowdown():
    """How much longer a CPU takes for the same work when it is mostly idle."""
    return json.loads(docker("run", "--rm", "--network", "none", "--cpus", "0.5", TOOLS, "speed", "--seconds", "3"))["slowdown"]


# --- Measurements ---------------------------------------------------------------------------------


def live(image, cell, seconds=None):
    """One pod's life: its start, its first PDF, and PDFs under load, with twice the clients it can serve at once."""
    scenario, _, cpus = cell.partition("@")
    plan = SCENARIOS[scenario]
    warmup = plan["warmup"] if seconds is None else min(plan["warmup"], 1)
    seconds = seconds or plan["seconds"] * (1.5 if float(cpus) < 1 else 1)
    body = request_body(plan["fixture"])
    remove(SERVER, LOAD)
    load = subprocess.Popen(
        ["docker", "run", "--rm", "--name", LOAD, "--network", "none", "--pid", "host", "--cap-add", "SYS_PTRACE",
         "--volume", f"{body.parent}:/bodies:ro", TOOLS, "pod", "--body", f"/bodies/{body.name}",
         "--concurrency", "4" if float(cpus) > 1 else "2", "--warmup", str(warmup), "--duration", str(seconds)],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        if not load.stdout.readline():
            raise RuntimeError(load.communicate()[1][-2000:])
        docker("run", "--detach", "--name", SERVER, "--network", f"container:{LOAD}", "--security-opt", f"seccomp={SECCOMP}",
               "--cpus", cpus, "--memory", plan["memory"], "--memory-swap", plan["memory"],
               "--env", "ReportsServer__Authentication__Mode=None", image)
        output, errors = load.communicate(timeout=300)
        if load.returncode:
            log = subprocess.run(["docker", "logs", "--tail", "20", SERVER], capture_output=True, text=True, check=False)
            raise RuntimeError(f"{errors[-1000:]}\n{log.stdout}{log.stderr}")
        return json.loads(output) | {"started_unix_s": unix_time(inspect("container", SERVER, ".State.StartedAt"))}
    finally:
        remove(SERVER, LOAD)
        load.kill()
        load.communicate()


def count(image, scenario, side):
    """What the server alone does for a PDF, from valgrind behind the DevTools stub. No clock is involved."""
    plan = SCENARIOS[scenario]
    body = request_body(plan["fixture"])
    urls = image_urls((FIXTURES / f"{plan['fixture']}.html").read_text())
    name = f"{PREFIX}-count-{scenario}-{side}-{os.getpid()}"
    with tempfile.TemporaryDirectory(prefix=f"{PREFIX}-") as directory:
        source = docker("create", image).strip()
        try:
            docker("cp", "--quiet", f"{source}:/app/.", directory)
        finally:
            remove(source)
        try:
            output = docker(
                "run", "--rm", "--name", name, "--network", "none", "--cpus", "1", "--volume", f"{directory}:/app:ro",
                "--volume", f"{body.parent}:/bodies:ro", "--env", f"FAKE_IMAGES={','.join(map(str, urls))}", COUNTER,
                "/counts.sh", "/app/reports-server", f"/bodies/{body.name}", plan["pdf"], plan["requests"], timeout=600,
            )
        finally:
            remove(name)
    return json.loads(output.splitlines()[-1])


def size(image):
    """Compressed as a registry stores it. Layers are remembered: most are the same in every version."""
    memory = WORK / "layers.json"
    known = json.loads(memory.read_text()) if memory.exists() else {}
    own = layers(image)
    if missing := set(own) - set(known):
        known |= layer_sizes(image, missing)
        memory.write_text(json.dumps(known))
    files = docker("run", "--rm", "--network", "none", "--entrypoint", "find", image, "/app", "-type", "f", "-printf", "%s\\n")
    return {"binary": max(map(int, files.split())), "image": sum(known[layer][0] for layer in own), "image_gzip": sum(known[layer][1] for layer in own)}


def measure(options, images, directory):
    """Fills `directory` with one file per measurement, <part>__<cell>__<side>__<block>.json."""

    def keep(part, cell, side, block, action):
        path = directory / f"{part}__{cell}__{side}__{block}.json"
        if path.exists():
            return
        try:
            data = action()
        except (RuntimeError, subprocess.TimeoutExpired, json.JSONDecodeError) as error:
            data = {"failed": str(error)}
        partial = path.with_suffix(".partial")
        partial.write_text(json.dumps(data))
        partial.replace(path)
        print(f"  {time.strftime('%H:%M:%S')} {part} {cell} {side} {block}{'  FAILED' if failure(part, data) else ''}", file=sys.stderr, flush=True)

    if "size" in options.parts:
        for side in SIDES:
            keep("size", "image", side, 0, lambda: size(images[side]))
    if "counts" in options.parts:
        jobs = [(scenario, side) for scenario in SCENARIOS for side in SIDES]
        # They run side by side: nothing else that runs changes a count.
        with concurrent.futures.ThreadPoolExecutor(max(2, docker_cpus() - 2)) as pool:
            list(pool.map(lambda job: keep("counts", *job, 0, lambda: count(images[job[1]], *job)), jobs))
    if "load" in options.parts:
        with exclusive(), steady_cores():
            speeds = [slowdown()]
            for image in dict.fromkeys(images.values()):
                live(image, f"short@{CPUS[-1]}", 1)  # So that every recorded start finds its files cached.
            for block in range(options.blocks):
                for position, cell in enumerate(options.cells):
                    # Who goes first alternates, so that what the order does cancels.
                    for side in SIDES[:: -1 if (block + position) % 2 else 1]:
                        failed = [path for path in directory.glob(f"load__{cell}__{side}__*.json") if failure("load", json.loads(path.read_text()))]
                        if len(failed) < FAILURES_TO_STOP:
                            keep("load", cell, side, block, lambda: live(images[side], cell, options.seconds))
            return {"slowdown": [*speeds, slowdown()]}
    return {}


# --- Results --------------------------------------------------------------------------------------


def failure(part, data):
    """What went wrong, in one line, or None."""
    if reason := data.get("failed"):
        # The command comes first and what it said last.
        return reason.strip().splitlines()[-1][:200]
    if part != "load":
        return None
    for phase in ("first", "warmup", "measured"):
        if (data[phase] or {}).get("errors"):
            return f"{sum(data[phase]['errors'].values())} requests failed: {data[phase]['first_error'][:200]}"
    if data["container"]["oom_kills"]:
        return f"{data['container']['oom_kills']} processes killed for memory"
    return None if data["first"]["ok"] and data["measured"]["ok"] else "no PDF in time"


def numbers(part, data):
    """The metrics of verdicts.METRICS in one raw result."""
    if part == "size":
        return {f"{name}_mb": data[name] / 1e6 for name in ("binary", "image", "image_gzip")}
    if part == "counts":
        return {"instructions": data["instructions"] / 1e6, "allocated_kb": data["allocated_bytes"] / 1e3, "allocations": data["allocations"]}
    measured, done = data["measured"], data["measured"]["ok"]
    found = {
        "cpu_ms": data["container"]["cpu_us"] / 1e3 / done,
        "pdfs_s": measured["per_second"],
        "p50_ms": measured["latency_ms"]["p50"],
        "container_mb": data["container"]["memory_peak"] / 1e6,
        "server_mb": data["server"]["peak_rss"] / 1e6,
        "server_cpu_ms": data["server"]["cpu_ns"] / 1e6 / done,
        "ready_ms": (data["ready_unix_s"] - data["started_unix_s"]) * 1e3,
        "first_ms": (data["first_unix_s"] - data["started_unix_s"]) * 1e3,
    }
    return found | ({"p95_ms": measured["latency_ms"]["p95"]} if done >= SAMPLES_FOR_P95 else {})


def collect(directory):
    """The numbers by metric, cell, side, and block; and the failures by side, with the last reason."""
    values, failures, reasons = {}, {}, {}
    for path in sorted(directory.glob("*__*__*__*.json")):
        part, cell, side, block = path.stem.split("__")
        data = json.loads(path.read_text())
        if reason := failure(part, data):
            failures[side], reasons[side] = failures.get(side, 0) + 1, f"{part} {cell}: {reason}"
            continue
        for metric, value in numbers(part, data).items():
            values.setdefault(metric, {}).setdefault(cell, {}).setdefault(side, {})[int(block)] = value
    return values, failures, reasons


def contains(base, commit, repository=REPOSITORY):
    """Whether the base has a commit. One that is not in this history any more is as old as all that."""
    if not base:
        return False
    done = subprocess.run(["git", "-C", repository, "merge-base", "--is-ancestor", commit, base], capture_output=True, check=False)
    return done.returncode != 1


def judged(directory):
    values, failures, reasons = collect(directory)
    session = json.loads(max(directory.glob("session-*.json")).read_text())
    budget = verdicts.Budget.read(tomllib.loads((BENCH / "budget.toml").read_text()), lambda commit: contains(session["revisions"]["base"], commit))
    return verdicts.rows(values, budget), values, failures, reasons


def disturbances(directory, sessions):
    """What makes the times doubtful, whatever they say."""
    found = []
    slowest = max((speed for one in sessions for speed in one.get("slowdown", [])), default=1)
    if slowest > SLOWDOWN:
        found.append(f"Mostly idle cores were {slowest:.1f} times slower than busy ones.")
    foreign = []
    for path in directory.glob("load__*.json"):
        data = json.loads(path.read_text())
        if not failure("load", data):
            own = data["container"]["cpu_us"] / 1e6 + data["generator_cpu_s"]
            foreign.append((data["machine_cpu_s"] - own) / data["measured"]["wall_s"])
    if foreign and (others := statistics.median(foreign)) > FOREIGN_CPUS:
        found.append(f"Something else used {others:.1f} CPUs while this was measured.")
    return found


def report(directory):
    """Writes and prints the summary of everything in `directory`. Returns the exit code."""
    sessions = [json.loads(path.read_text()) for path in sorted(directory.glob("session-*.json"))]
    if not sessions:
        sys.exit(f"No results in {directory}")
    found, values, failures, reasons = judged(directory)
    cells = sorted({cell for metric in values for cell in values[metric] if "@" in cell})
    machines = ", ".join(sorted({one["machine"] for one in sessions}))
    # A workflow's job that has no history knows a revision only by its image.
    names = {side: describe(sessions[-1]["revisions"][side] or "?") or sessions[-1][side] for side in SIDES}
    title = f"{names['candidate']} against {names['base']} on {machines}" + (f"; {', '.join(cells)} CPU" if cells else "")
    warnings = disturbances(directory, sessions)
    (directory / "summary.md").write_text(summary.markdown(title, found, failures, reasons, warnings))
    text = summary.text(title, found, failures, reasons, warnings)
    (directory / "summary.txt").write_text(text + "\n")
    print(text)
    return 2 if failures.get("candidate") or any(row.fails for row in found) else 0


def tools_hash():
    """Identifies what counts depend on besides the server: another stub or counter starts a new series."""
    crate = RUST / "crates" / "fake-browser"
    stub = sorted(path for path in crate.glob("src/**/*.rs") if "recorder" not in path.parts)
    paths = [*stub, BENCH / "counts" / "Dockerfile", BENCH / "counts" / "counts.sh"]
    return hashlib.sha256(b"".join(path.read_bytes() for path in paths)).hexdigest()[:8]


def record(directory, path=HISTORY):
    """Puts the counts and sizes of clean revisions into history.csv. Times and memory depend on the machine."""
    sessions = [json.loads(one.read_text()) for one in sorted(directory.glob("session-*.json"))]
    values, _, _ = collect(directory)
    known = {}
    if path.exists():
        with path.open(newline="") as file:
            known = {tuple(row[field] for field in HISTORY_FIELDS[:-2]): row for row in csv.DictReader(file)}
    for side, revision in sessions[-1]["revisions"].items():
        if not revision:
            print(f"Not recorded: the {side} is no commit, or has changes on top of it.", file=sys.stderr)
            continue
        for metric, about in verdicts.METRICS.items():
            for cell, sides in values.get(metric, {}).items() if about.exact is not None else ():
                if side in sides:
                    row = {
                        "date": git("show", "--no-patch", "--format=%cs", revision), "revision": revision[:12],
                        "architecture": sessions[-1]["architecture"], "tools": sessions[-1]["tools"], "metric": metric,
                        "scenario": cell, "value": f"{sides[side][0]:.5g}", "unit": about.unit,
                    }
                    known[tuple(row[field] for field in HISTORY_FIELDS[:-2])] = row
    with path.open("w", newline="") as file:
        writer = csv.DictWriter(file, HISTORY_FIELDS, lineterminator="\n")
        writer.writeheader()
        writer.writerows(known.values())


def choose_cells(options):
    if not options.cells:
        return SETS[options.set]
    cells = options.cells.split(",")
    if unknown := [cell for cell in cells if cell not in SETS["full"]]:
        sys.exit(f"Unknown cells {', '.join(unknown)}. Known: {', '.join(SETS['full'])}")
    return cells


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--base", help="a revision or an image (default: the newest rust-round-* tag the candidate contains)")
    parser.add_argument("--candidate", default="worktree", help="a revision or an image (default: the working tree)")
    parser.add_argument("--set", choices=SETS, default="quick")
    parser.add_argument("--cells", help="instead of a set, for example short@0.5,long@2")
    parser.add_argument("--only", metavar="PARTS", help=f"of {','.join(PARTS)}")
    parser.add_argument("--blocks", type=int, default=10, help="pairs of runs per cell; under 9 there is no verdict (default 10)")
    parser.add_argument("--seconds", type=float, help="of load in each run (default by scenario); short runs see less")
    parser.add_argument("--name", help="where the results go")
    parser.add_argument("--record", action="store_true", help="add the counts and sizes of clean revisions to history.csv")
    parser.add_argument("--no-build", action="store_true", help="use the tools' images as they are, as the workflow does")
    parser.add_argument("--no-summary", action="store_true", help="only measure; --show reports it later")
    parser.add_argument("--show", metavar="NAME")
    parser.add_argument("--print-base", action="store_true", help="print the default base's commit and stop")
    parser.add_argument("--print-cells", action="store_true", help="print the cells of the set as JSON and stop")
    parser.add_argument("--build-tools", action="store_true", help="build the tools' images and stop")
    options = parser.parse_args()
    if options.print_cells:
        print(json.dumps(choose_cells(options)))
        return 0
    if options.build_tools:
        build_tools(counts=True)
        return 0
    if options.print_base:
        print(git("rev-parse", f"{options.base or default_base(options.candidate)}^{{commit}}"))
        return 0
    if options.show:
        return finish(options, HOME / options.show)
    options.cells = choose_cells(options)
    options.parts = options.only.split(",") if options.only else list(PARTS)
    if unknown := set(options.parts) - set(PARTS):
        sys.exit(f"Unknown parts {', '.join(unknown)}. Known: {', '.join(PARTS)}")

    if "dotnet" in (options.base, options.candidate):
        options.parts = [part for part in options.parts if part != "counts"]  # valgrind does not run it
    versions = {"base": Version(options.base or default_base(options.candidate)), "candidate": Version(options.candidate)}
    if not options.no_build:
        build_tools("counts" in options.parts)
    images = {side: version.image for side, version in versions.items()}
    directory = HOME / (options.name or time.strftime("%Y%m%d-%H%M%S"))
    directory.mkdir(parents=True, exist_ok=True)
    for path in directory.glob("session-*.json"):
        if json.loads(path.read_text())["images"] != images:
            sys.exit(f"{directory} holds results of other images. Choose another --name.")
    session = {
        "started": datetime.datetime.now(datetime.UTC).isoformat(timespec="seconds"),
        **{side: version.title for side, version in versions.items()},
        "revisions": {side: version.revision for side, version in versions.items()},
        "images": images, "machine": cpu_model(), "architecture": platform.machine().replace("aarch64", "arm64").replace("x86_64", "amd64"),
        "docker_cpus": docker_cpus(), "tools": tools_hash(), "load": os.getloadavg(),
    }
    path = directory / f"session-{time.time_ns()}.json"
    path.write_text(json.dumps(session, indent=1))
    session |= measure(options, images, directory)
    path.write_text(json.dumps(session, indent=1))
    print(f"Raw results: {directory}", file=sys.stderr)
    return 0 if options.no_summary else finish(options, directory)


def finish(options, directory):
    code = report(directory)
    if options.record:
        record(directory)
    return code


if __name__ == "__main__":
    try:
        sys.exit(main())
    except RuntimeError as error:
        sys.exit(str(error))
    except KeyboardInterrupt:
        remove(SERVER, LOAD, SPINNERS)
        sys.exit(130)
