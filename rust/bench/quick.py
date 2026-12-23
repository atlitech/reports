#!/usr/bin/env python3
"""A first answer in a minute or two: is the working tree better or worse than the last round?

  quick.py                          one-page invoice and scripted chart, 1 CPU
  quick.py short images long        other documents (short, images, scripted, long)
  quick.py --base REV --cpus 0.5    another version to compare with, another size of pod
  quick.py --same                   the base against itself: what the noise looks like now

Both servers run at the same time and take turns of a second under load, A B B A, so nothing is started or warmed up
again and the machine's drift hits both alike. Only the server's binary is built, without the slow optimizations that
matter little when Chrome does the work, and mounted into one image: the base's. So it cannot see changes of the
Dockerfile, of start-up, or of the server's own instructions; compare.py can, and has the last word on a round.
"""

import argparse
import contextlib
import json
import math
import statistics
import subprocess
import sys
import time

import compare
import verdicts
from containers import RUST, SECCOMP, WORK, docker, exclusive, remove, request_body

PREFIX = "rustexp-quick"
SERVERS, LOAD = (f"{PREFIX}-base", f"{PREFIX}-candidate"), f"{PREFIX}-load"
BINARIES = WORK / "quick"
# Seconds of a turn: enough for a few PDFs. Every turn finishes what it began, so a slow document gets one per client.
TURN = {"short": 1, "images": 1, "scripted": 1, "long": 0.1}
WARMUP = {"short": 2, "images": 2, "scripted": 2, "long": 0.1}
METRICS = ("cpu_ms", "pdfs_s", "p50_ms", "container_mb", "server_cpu_ms")


def builder():
    """The image that rust/Dockerfile builds with."""
    line = next(line for line in (RUST / "Dockerfile").read_text().splitlines() if line.startswith("FROM rust:"))
    return line.split()[1]


def build(tree, output, volume):
    """Compiles the server of `tree` for Linux. Its dependencies and what did not change are kept in a volume."""
    output.parent.mkdir(parents=True, exist_ok=True)
    started = time.monotonic()
    done = subprocess.run(
        ["docker", "run", "--rm", "--volume", f"{tree / 'rust'}:/src:ro", "--volume", f"{volume}:/target",
         "--volume", f"{PREFIX}-registry:/usr/local/cargo/registry", "--volume", f"{output.parent}:/out", "--workdir", "/src",
         "--env", "CARGO_TARGET_DIR=/target", "--env", "RUSTUP_TOOLCHAIN=1.100.1", builder(), "sh", "-c",
         # Not every version compared has the profile.
         "cargo build --locked --config 'profile.quick.inherits=\"release\"' --config 'profile.quick.lto=\"off\"' "
         "--config profile.quick.codegen-units=16 --config profile.quick.incremental=true --profile quick -p reports-server "
         f"&& cp /target/quick/reports-server /out/{output.name}"],
        capture_output=True, text=True, check=False,
    )
    if done.returncode:
        sys.exit("\n".join(line for line in done.stderr.splitlines() if not line.lstrip().startswith(("Compiling", "Downloaded")))[-6000:])
    print(f"built {output.name} in {time.monotonic() - started:.0f} s", file=sys.stderr)


def base_binary(commit):
    output = BINARIES / f"base-{commit[:12]}"
    if not output.exists():
        # In a volume of its own: cargo goes by modification times, which a checkout of another commit confuses.
        with compare.checkout(commit) as tree:
            subprocess.run(["find", tree / "rust" / "crates", "-name", "*.rs", "-exec", "touch", "{}", "+"], check=True)
            build(tree, output, f"{PREFIX}-target-base")
    return output


def fight(image, binaries, scenario, cpus, seconds):
    """The turns of one pair of containers."""
    plan, body = compare.SCENARIOS[scenario], request_body(compare.SCENARIOS[scenario]["fixture"])
    remove(*SERVERS, LOAD)
    load = subprocess.Popen(
        ["docker", "run", "--rm", "--name", LOAD, "--network", "none", "--pid", "host", "--cap-add", "SYS_PTRACE",
         "--volume", f"{body.parent}:/bodies:ro", compare.TOOLS, "duel", "--body", f"/bodies/{body.name}",
         "--concurrency", "4" if float(cpus) > 1 else "2", "--warmup", str(WARMUP[scenario]), "--turn", str(TURN[scenario]), "--duration", str(seconds)],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        for line in load.stdout:
            event = json.loads(line)
            if "turns" in event:
                return event["turns"]
            side = event["side"]
            docker("run", "--detach", "--name", SERVERS[side], "--network", f"container:{LOAD}", "--security-opt", f"seccomp={SECCOMP}",
                   "--cpus", cpus, "--memory", plan["memory"], "--memory-swap", plan["memory"], "--volume", f"{binaries[side]}:/app/reports-server:ro",
                   "--env", "ReportsServer__Authentication__Mode=None", "--env", f"ASPNETCORE_HTTP_PORTS={8080 + side}", image)
        logs = "".join(subprocess.run(["docker", "logs", "--tail", "8", name], capture_output=True, text=True, check=False).stdout for name in SERVERS)
        raise RuntimeError(f"{load.stderr.read()[-1000:]}\n{logs}")
    finally:
        remove(*SERVERS, LOAD)
        load.kill()
        load.communicate()


def numbers(turn):
    done = turn["ok"]
    return {
        "cpu_ms": turn["cpu_us"] / 1e3 / done, "pdfs_s": done / turn["wall_s"], "p50_ms": turn["p50_ms"],
        "container_mb": turn["memory_peak"] / 1e6, "server_cpu_ms": turn["server_cpu_ns"] / 1e6 / done,
    }


def pairs(turns):
    """One ratio, as a logarithm, per A B B A: both sides' geometric means over their two turns."""
    found = {metric: [] for metric in METRICS}
    for start in range(0, len(turns) - 3, 4):
        four = [numbers(turn) for turn in turns[start:start + 4]]
        for metric in METRICS:
            a, b, c, d = (math.log(one[metric]) for one in four)
            found[metric].append((b + c - a - d) / 2)
    return found


def problem(turns):
    """What makes the turns worthless, or None."""
    for turn in turns:
        if turn["errors"] or not turn["ok"]:
            return f"{SERVERS[turn['side']].removeprefix(PREFIX + '-')}: {turn['first_error'] or 'no PDF'}"[:300]
        if turn["oom_kills"]:
            return f"{SERVERS[turn['side']]}: processes killed for memory"
    return None


def verdict(metric, rounds):
    """(text, change, low, high) from the ratios of each pair of containers.

    A pair of containers has a character of its own that all its turns share, so a difference counts only when the
    turns together are clear about it and every pair of containers agrees on the direction.
    """
    middle, low, high = map(math.expm1, verdicts.interval([ratio for ratios in rounds for ratio in ratios], 0.99))
    signs = {statistics.median(ratios) > 0 for ratios in rounds}
    if low <= 0 <= high or len(signs) > 1:
        return "", middle, low, high
    better = (middle < 0) == (verdicts.METRICS[metric].better == "lower")
    return "better" if better else "WORSE", middle, low, high


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("documents", nargs="*", default=["short", "scripted"], metavar="document", help=", ".join(compare.SCENARIOS))
    parser.add_argument("--base", help="a revision (default: the newest rust-round-* tag)")
    parser.add_argument("--cpus", default="1")
    parser.add_argument("--seconds", type=float, default=14, help="of turns, for each pair of containers")
    parser.add_argument("--containers", type=int, default=3, help="pairs of containers for each document")
    parser.add_argument("--same", action="store_true", help="compare the base with itself")
    options = parser.parse_args()
    if unknown := set(options.documents) - set(compare.SCENARIOS):
        parser.error(f"no such document: {', '.join(unknown)}")
    started = time.monotonic()
    commit = compare.git("rev-parse", f"{options.base}^{{commit}}") if options.base else compare.default_base("HEAD")
    BINARIES.mkdir(parents=True, exist_ok=True)
    base = base_binary(commit)
    candidate = base
    if not options.same:
        candidate = BINARIES / "candidate"
        build(RUST.parent, candidate, f"{PREFIX}-target")
    # The base's image is the stage for both.
    image = f"{PREFIX}:{commit[:12]}"
    if not docker("images", "--quiet", image).strip():
        with compare.checkout(commit) as tree:
            compare.build(tree, image)
    compare.build_tools(counts=False)

    print(f"{'':10}{'':26}{'change':>8}   99% interval")
    failed = False
    with exclusive(), compare.steady_cores():
        for document in options.documents:
            rounds = []
            for number in range(options.containers):
                # Which one starts first and has the first turn alternates.
                order = (candidate, base) if number % 2 else (base, candidate)
                turns = fight(image, order, document, options.cpus, options.seconds)
                (BINARIES / f"turns-{document}-{number}.json").write_text(json.dumps(turns))
                if reason := problem(turns):
                    print(f"{document:10}FAILED    {reason}")
                    failed = True
                    break
                rounds.append({metric: [-ratio if number % 2 else ratio for ratio in ratios] for metric, ratios in pairs(turns).items()})
            else:
                for metric in METRICS:
                    text, change, low, high = verdict(metric, [one[metric] for one in rounds])
                    print(f"{document:10}{verdicts.METRICS[metric].title:26}{change:+8.1%}   {low:+.1%} to {high:+.1%}   {text}", flush=True)
    print(f"{time.monotonic() - started:.0f} s in all", file=sys.stderr)
    sys.exit(2 if failed else 0)


if __name__ == "__main__":
    with contextlib.suppress(KeyboardInterrupt):
        main()
