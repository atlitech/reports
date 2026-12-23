#!/usr/bin/env python3
"""Tests compare.py against itself: it must find a handicap, and must not find a difference where there is none.

  selftest.py [--image REV|IMAGE] [--only same,cpu,memory] [--blocks N] [--seconds N]     about 1.5 minutes each

  same     the image under two names: at most one number better or worse, and none over budget
  cpu      a process beside the server that uses about a quarter of a CPU: more CPU per PDF
  memory   a process beside the server that holds 15 MB: more container memory, and nothing else over budget
"""

import argparse
import json
import subprocess
import sys

import compare
import verdicts
from containers import docker

# What each handicap must make worse, and what it must leave within budget.
CASES = {
    "same": (None, (), tuple(verdicts.METRICS)),
    "cpu": ("while :; do /overhead-load burn --seconds 0.03; sleep 0.1; done", ("cpu_ms",), ("server_mb",)),
    "memory": ("{ head -c 15000000 /dev/zero; sleep 1d; } | tail -n 1", ("container_mb",), ("cpu_ms", "pdfs_s", "server_mb", "ready_ms")),
}


def handicapped(image, name, script):
    tag = f"{compare.PREFIX}:selftest-{name}"
    start = json.dumps(["/usr/bin/tini", "--", "sh", "-c", f"({script}) & exec ./reports-server"])
    dockerfile = f"FROM {image}\nCOPY --from={compare.TOOLS} /tools/overhead-load /overhead-load\nENTRYPOINT {start}\n"
    subprocess.run(["docker", "build", "--quiet", "--provenance=false", "--tag", tag, "-"], input=dockerfile, text=True, check=True, stdout=subprocess.DEVNULL)
    return tag


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--image", default="worktree")
    parser.add_argument("--only", default=",".join(CASES))
    parser.add_argument("--blocks", default="10")
    parser.add_argument("--seconds", default="2")
    parser.add_argument("--cell", default="short@1")
    parser.add_argument("--no-build", action="store_true", help="use the tools' images as they are")
    options = parser.parse_args()
    if not options.no_build:
        compare.build_tools(counts=False)
    plain = f"{compare.PREFIX}:selftest-same"
    docker("tag", compare.Version(options.image).image, plain)
    good = True
    for case in options.only.split(","):
        script, worse, calm = CASES[case]
        name = f"selftest-{case}"
        directory = compare.HOME / name
        for path in directory.glob("*.*"):
            path.unlink()
        print(f"--- {case}", flush=True)
        code = subprocess.run([sys.executable, compare.__file__, "--base", plain, "--candidate", handicapped(plain, case, script) if script else plain, "--only", "load", "--no-build",
                               "--cells", options.cell, "--blocks", options.blocks, "--seconds", options.seconds, "--name", name], check=False).returncode
        rows = {row.metric: row for row in compare.judged(directory)[0] if not row.cell}
        wrong = [f"{metric} is not worse" for metric in worse if rows[metric].verdict != verdicts.WORSE]
        wrong += [f"{metric} is over budget" for metric in calm if metric in rows and rows[metric].over]
        # One small difference in the whole summary is luck in 1 of 30 comparisons, by the confidence chosen.
        if case == "same" and len(found := [f"{row.metric} is {row.verdict}" for row in rows.values() if row.verdict != verdicts.SAME]) > 1:
            wrong += found
        if bool(code) != bool(worse):
            wrong.append(f"exit code {code}")
        good &= not wrong
        print(f"\n=== {case}: {'; '.join(wrong) or 'as it should be'}\n", flush=True)
    return 0 if good else 1


if __name__ == "__main__":
    sys.exit(main())
