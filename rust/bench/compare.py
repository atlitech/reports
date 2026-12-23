#!/usr/bin/env python3
"""Compares a candidate with the previous version of the Rust server: better, worse, or not distinguished.

  compare.py [--base REF|IMAGE] [--candidate REF|IMAGE]     measure and print the summary (about 9 minutes)
  compare.py --only counts,size                             what needs no quiet machine (about 1 minute)
  compare.py --show NAME                                    print the summary of an earlier run again

The base is the merge base with origin/main unless named, and the candidate is the working tree. Each is built
once per state of the sources. Results are in rust/bench/work/compare/<name>/. Exit code 2: a number is over
budget.toml. PROTOTYPE: written for rust/ITERATIONS.md's rule 2, see run.py for the suites it borrows from.
"""

import argparse
import concurrent.futures
import csv
import datetime
import hashlib
import json
import math
import os
import pathlib
import re
import statistics
import subprocess
import sys
import tempfile
import time
import tomllib

import results
import run
import verdicts

DOCUMENTS = {"invoice": 64 << 10, "assets": 1 << 20}  # and the PDF size the stub answers with
COUNT_REQUESTS = {"invoice": 200, "assets": 50}
# Counts repeat within 0.1%; anything beyond this is a change of the code.
COUNT_NOISE = 0.005
COUNTER = f"{run.PREFIX}:counts"
SIDES = ("base", "candidate")


# --- Images ---------------------------------------------------------------------------------------


def sources_hash(tree):
    """Identifies the server's sources by content, so a state is built once and need not be committed."""
    rust = pathlib.Path(tree) / "rust"
    paths = sorted([*rust.glob("crates/*/src/**/*"), *rust.glob("crates/*/Cargo.toml"), *rust.glob("Cargo.*"), rust / "Dockerfile"])
    digest = hashlib.sha256()
    for path in paths:
        if path.is_file():
            digest.update(str(path.relative_to(rust)).encode() + b"\0" + path.read_bytes())
    return digest.hexdigest()[:12]


def image_of(version):
    """The image of a Git revision, of `worktree`, or of a name that already is an image."""
    if version == "worktree":
        return build(run.REPOSITORY)
    known = subprocess.run(["git", "-C", run.REPOSITORY, "rev-parse", "--verify", "--quiet", f"{version}^{{commit}}"], capture_output=True, text=True)
    if known.returncode:
        run.image_id(version)
        return version
    with tempfile.TemporaryDirectory() as tree:
        archive = subprocess.run(["git", "-C", run.REPOSITORY, "archive", known.stdout.strip()], capture_output=True, check=True)
        subprocess.run(["tar", "-x", "-C", tree], input=archive.stdout, check=True)
        return build(pathlib.Path(tree))


def build(tree):
    image = f"rustexp-server:src-{sources_hash(tree)}"
    if subprocess.run(["docker", "image", "inspect", image], capture_output=True).returncode:
        print(f"Building {image}", file=sys.stderr)
        run.docker("build", "--file", tree / "rust" / "Dockerfile", "--tag", image, tree, timeout=1800)
    return image


# --- Measurements ---------------------------------------------------------------------------------

READ = """
pid=$(pidof reports-server); cat /proc/$pid/task/*/schedstat | awk '{ns+=$1} END {print "server_ns", ns}'
grep usage_usec /sys/fs/cgroup/cpu.stat; grep '^inactive_file ' /sys/fs/cgroup/memory.stat
echo current $(cat /sys/fs/cgroup/memory.current); grep VmHWM /proc/$pid/status; grep '^oom_kill ' /sys/fs/cgroup/memory.events"""


def counters():
    text = run.docker("exec", f"{run.PREFIX}-server", "sh", "-c", READ)
    return {name.rstrip(":"): int(value) for name, value in re.findall(r"^(\w+:?)\s+(\d+)", text, re.MULTILINE)}


def load(image, document, seconds):
    """One container's life under load in a small pod: its first PDF, then PDFs from two clients."""
    run.remove(f"{run.PREFIX}-server", f"{run.PREFIX}-load")
    url, body = f"http://{run.PREFIX}-server:8080/convert", run.request_body(document)
    try:
        run.start_server(image, "--network", run.NETWORK, "--cpus", "1", "--memory", "1g", "--memory-swap", "1g")
        first = run.generate_load(url, body, 1, "--duration", "0.001")
        run.generate_load(url, body, 2, "--duration", min(2, seconds))
        before = counters()
        loaded = run.generate_load(url, body, 2, "--duration", seconds)["measured"]
        after = counters()
    finally:
        run.remove(f"{run.PREFIX}-server")
    if loaded["errors"] or after["oom_kill"]:
        raise RuntimeError(f"failed requests: {loaded['errors']}, killed: {after['oom_kill']}")
    done = loaded["ok"]
    return {
        "cpu_ms": (after["usage_usec"] - before["usage_usec"]) / 1e3 / done,
        "server_cpu_ms": (after["server_ns"] - before["server_ns"]) / 1e6 / done,
        "pdfs_s": loaded["per_second"],
        "p50_ms": loaded["latency_ms"]["p50"],
        "p95_ms": loaded["latency_ms"]["p95"] if done >= run.SAMPLES_FOR_P95 else None,
        "container_mb": (after["current"] - after["inactive_file"]) / 1e6,
        "server_mb": after["VmHWM"] / 1e3 * 1.024,
        "first_ms": first["measured"]["latency_ms"]["p50"],
    }


def start(image):
    times = run.startup_run(image, {}, limits=["--cpus", "1", "--memory", "1g", "--memory-swap", "1g"])
    return {"ready_ms": times["process_to_ready_s"] * 1e3}


def count(image, document, number):
    """Instructions and allocations per PDF of the server alone, from valgrind behind the DevTools stub."""
    with tempfile.TemporaryDirectory() as app:
        source = run.docker("create", image).strip()
        try:
            run.docker("cp", "--quiet", f"{source}:/app/.", app)
        finally:
            run.remove(source)
        name = f"{run.PREFIX}-count-{number}"
        output = run.docker(
            "run", "--rm", "--name", name, "--cpus", "1", "--volume", f"{app}:/app:ro",
            "--volume", f"{run.request_body(document).parent}:/bodies:ro", COUNTER,
            "/counts.sh", "/app/reports-server", f"/bodies/{document}.json", DOCUMENTS[document], COUNT_REQUESTS[document],
        )
    one = json.loads(output.splitlines()[-1])
    return {"instructions": one["per_request"] / 1e6, "allocated": one["allocated"] / 1e3}


def size(image):
    binary = run.docker("run", "--rm", "--entrypoint", "stat", image, "-c", "%s", "/app/reports-server")
    return {"binary_mb": int(binary) / 1e6, "image_mb": run.inspect("image", image, ".Size") / 1e6}


def measure(options, images, directory):
    """Fills `directory` with one file per part. The order within blocks mirrors, so drift cancels."""
    parts = options.only.split(",") if options.only else ["size", "counts", "start", "load"]
    run.ensure_network()

    def keep(name, action):
        path = directory / f"{name}.json"
        if not path.exists():
            path.write_text(json.dumps(action()))
            print(f"  {name}", file=sys.stderr, flush=True)

    if "size" in parts:
        for side in SIDES:
            keep(f"size__all__{side}__0", lambda: size(images[side]))
    if "counts" in parts:
        jobs = [(side, document, repeat) for repeat in range(2) for document in DOCUMENTS for side in SIDES]
        # Counts do not depend on what else runs, so these run side by side.
        with concurrent.futures.ThreadPoolExecutor(max(1, min(4, os.cpu_count() // 2))) as pool:
            list(pool.map(lambda job: keep(f"counts__{job[1][1]}__{job[1][0]}__{job[1][2]}",
                                           lambda: count(images[job[1][0]], job[1][1], job[0])), enumerate(jobs)))
    if "start" in parts:
        for block in range(-1, options.blocks * 2):
            for side in SIDES[:: 1 if block % 2 else -1]:
                if block < 0:
                    start(images[side])  # So that every recorded one finds its files cached.
                else:
                    keep(f"start__all__{side}__{block}", lambda: start(images[side]))
    if "load" in parts:
        for block in range(options.blocks):
            for position, document in enumerate(DOCUMENTS):
                for side in SIDES[:: 1 if (block + position) % 2 else -1]:
                    keep(f"load__{document}__{side}__{block}", lambda: load(images[side], document, options.seconds))


# --- Summary --------------------------------------------------------------------------------------


def collect(directory):
    """metric -> document -> side -> block -> value"""
    values = {}
    for path in directory.glob("*__*.json"):
        _, document, side, block = path.stem.split("__")
        for metric, value in json.loads(path.read_text()).items():
            if value is not None:
                values.setdefault(metric, {}).setdefault(document, {}).setdefault(side, {})[int(block)] = value
    return values


def rows(values, budget):
    """One row per metric over all its documents, and one per document for counts, which have no noise."""
    found = []
    for group in budget.values():
        for metric, rule in group.items():
            documents = {name: sides for name, sides in values.get(metric, {}).items() if set(sides) == set(SIDES)}
            if not documents:
                continue
            exact = metric in ("instructions", "allocated", "binary_mb", "image_mb")
            for names in [[name] for name in documents] if exact else [list(documents)]:
                chosen = {name: documents[name] for name in names}
                pairs = {
                    name: {block: (sides["base"][block], sides["candidate"][block]) for block in sides["base"].keys() & sides["candidate"].keys()}
                    for name, sides in chosen.items()
                }
                if exact:
                    base, new = (statistics.median(chosen[names[0]][side].values()) for side in SIDES)
                    change = new / base - 1
                    noise = COUNT_NOISE if metric in ("instructions", "allocated") else 0.0005
                    verdict = verdicts.SAME if abs(change) <= noise else verdicts.WORSE if change > 0 else verdicts.BETTER
                    result = {"change": change, "low": change, "high": change, "verdict": verdict, "pairs": len(chosen[names[0]]["base"])}
                else:
                    together = verdicts.across(pairs)
                    result = verdicts.judge(together, rule["better"])
                    base, new = (statistics.median(side) for side in zip(*together))
                over = verdicts.over_budget(result, rule["better"], rule["allowed"]) or new > rule.get("max", float("inf"))
                label = rule["title"] + (f", {names[0]}" if exact and names[0] != "all" else "")
                found.append({"metric": metric, "title": label, "unit": rule["unit"], "base": base, "candidate": new, "allowed": rule["allowed"], "over": over, **result})
    return found


def digits(value):
    """Four significant digits, so that a change of 1% shows."""
    return f"{value:,.{max(0, 3 - math.floor(math.log10(abs(value))))}f}" if value else "0"


def percent(value):
    return f"{value * 100:+.1f}%"


def summary(found):
    order = {verdicts.WORSE: 1, verdicts.BETTER: 2, verdicts.SAME: 3}
    lines = [f"{'':54} {'before':>8} {'now':>8}       change   99% interval"]
    for row in sorted(found, key=lambda row: (not row["over"], order[row["verdict"]])):
        label = "OVER BUDGET" if row["over"] else row["verdict"].upper() if row["verdict"] != verdicts.SAME else row["verdict"]
        span = "" if row["low"] == row["high"] else "too few blocks" if math.isinf(row["low"]) else f"{percent(row['low'])} to {percent(row['high'])}"
        limit = f"   (allowed {row['allowed']:.0%})" if row["over"] else ""
        lines.append(f"{label:18}{row['title']:36} {digits(row['base']):>8} {digits(row['candidate']):>8} {row['unit']:3} {percent(row['change']):>8}   {span}{limit}".rstrip())
    counted = {verdict: sum(row["verdict"] == verdict for row in found) for verdict in order}
    over = sum(row["over"] for row in found)
    head = f"{counted[verdicts.WORSE]} worse, {counted[verdicts.BETTER]} better, {counted[verdicts.SAME]} not distinguished"
    head += f"; {over} OVER BUDGET" if over else "; within budget"
    return [head, "", *lines, "", "Not distinguished is not proof of no change: the interval says how large one could be."]


def record(found, environment, path):
    """One line per number, to follow over time. Compare times and memory only by their change: machines differ."""
    fresh = not path.exists()
    with path.open("a", newline="") as file:
        writer = csv.writer(file)
        if fresh:
            writer.writerow(["date", "base", "candidate", "machine", "metric", "before", "now", "change", "low", "high", "verdict"])
        for row in found:
            writer.writerow([environment["started"], environment["base"], environment["candidate"], environment["machine"], row["title"],
                             *(f"{row[key]:.5g}" for key in ("base", "candidate", "change", "low", "high")), row["verdict"]])


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--base")
    parser.add_argument("--candidate", default="worktree")
    parser.add_argument("--only", help="of size,counts,start,load")
    parser.add_argument("--blocks", type=int, default=10)
    parser.add_argument("--seconds", type=float, default=6)
    parser.add_argument("--name", help="where the results go; the same name resumes")
    parser.add_argument("--show")
    options = parser.parse_args()
    home = run.WORK / "compare"
    directory = home / (options.show or options.name or time.strftime("%Y%m%d-%H%M%S"))
    if not options.show:
        base = options.base or run.execute(["git", "-C", run.REPOSITORY, "merge-base", "HEAD", "origin/main"]).strip()
        images = {"base": image_of(base), "candidate": image_of(options.candidate)}
        directory.mkdir(parents=True, exist_ok=True)
        environment = {"started": datetime.datetime.now(datetime.UTC).isoformat(timespec="seconds"), "base": base, "candidate": options.candidate,
                       "machine": run.cpu_model(), "images": images, "load": os.getloadavg()}
        (directory / "environment.json").write_text(json.dumps(environment))
        with run.exclusive():
            measure(options, images, directory)
    environment = json.loads((directory / "environment.json").read_text())
    found = rows(collect(directory), tomllib.loads((run.BENCH / "budget.toml").read_text()))
    text = "\n".join([f"{environment['candidate']} against {environment['base']}, one CPU and 1 GB, {environment['machine']}", *summary(found)])
    (directory / "summary.txt").write_text(text + "\n")
    print(text)
    if not options.show:
        record(found, environment, home / "history.csv")
    sys.exit(2 if any(row["over"] for row in found) else 0)


if __name__ == "__main__":
    main()
