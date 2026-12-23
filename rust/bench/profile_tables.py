#!/usr/bin/env python3
"""The parts of profile.sh that are easier in Python: what to profile, and its tables.

  profile_tables.py prepare REVISION DOCUMENT symbols|plain   build what is needed, and print it as shell variables
  profile_tables.py instructions FEW MANY REQUESTS            from callgrind_annotate, for two lengths REQUESTS apart
  profile_tables.py allocations FEW MANY REQUESTS             from dhat's files, likewise
  profile_tables.py devtools LOG                              from the log of devtools-recorder
"""

import collections
import contextlib
import json
import pathlib
import re
import shlex
import statistics
import sys

import compare
from containers import BENCH, FIXTURES, REPOSITORY, RUST, SECCOMP, extract_tools, image_urls, request_body

ROWS = 25
# Names that both the server's crates and libraries give their files.
COMMON_FILES = {"mod.rs", "lib.rs", "main.rs", "error.rs", "message.rs", "connection.rs", "stream.rs", "client.rs", "request.rs"}


def prepare(revision, document, wanted):
    plan = compare.SCENARIOS[document]
    compare.build_tools(counts=False)
    version = compare.Version(revision)
    builder = ""
    if wanted == "symbols":
        compare.build(None, f"{compare.PREFIX}:profile", BENCH / "counts" / "Dockerfile", BENCH / "counts", target="profile")
        commit = compare.git("rev-parse", "--verify", "--quiet", f"{revision}^{{commit}}", check=False)
        if revision != "worktree" and not commit:
            sys.exit(f"{revision} is an image, whose server has no symbols. Name a revision.")
        with contextlib.nullcontext(REPOSITORY) if revision == "worktree" else compare.checkout(commit) as tree:
            builder = compare.build(tree, f"{compare.PREFIX}:build", target="build")
    else:
        extract_tools(compare.TOOLS)
    urls = image_urls((FIXTURES / f"{plan['fixture']}.html").read_text())
    values = {
        "IMAGE": version.image, "BUILDER": builder, "BODY": request_body(plan["fixture"]), "PDF": plan["pdf"],
        "REQUESTS": plan["requests"], "IMAGES": ",".join(map(str, urls)), "SECCOMP": SECCOMP,
    }
    return [f"{name}={shlex.quote(str(value))}" for name, value in values.items()]


def short(function):
    """A Rust symbol without its hash and crate disambiguators."""
    return re.sub(r"::h[0-9a-f]{16}\b|\[[0-9a-f]{8,16}\]", "", function)


def by_function(text):
    """Instructions by function, and in total. callgrind has a line for each file whose code was inlined into a
    function, and for each level of recursion."""
    total, functions = 0, collections.Counter()
    for line in text.splitlines():
        match = re.match(r"\s*([\d,]+) \(\s*[\d.]+%\)\s+(.*)", line)
        if not match:
            continue
        count = int(match[1].replace(",", ""))
        if not total:  # the first line
            total = count
            continue
        # file:function'level [binary]
        functions[short(re.sub(r"^\S*?[^:\s]:(?=[^:\s])|'\d+(?= |$)| \[[^\]]*\]$", "", match[2]))] += count
    return total, functions


def instructions(few, many, requests):
    (start, before), (end, functions) = by_function(few), by_function(many)
    functions.subtract(before)
    total = (end - start) / requests
    return [f"{total:,.0f} instructions per PDF", f"{'per PDF':>12} {'share':>6}  function"] + [
        f"{count / requests:12,.0f} {100 * count / requests / total:5.1f}%  {name[:120]}" for name, count in functions.most_common(ROWS) if count > 0
    ]


def own_files():
    return {path.name for path in (RUST / "crates").glob("reports-*/src/**/*.rs")} - COMMON_FILES


def by_caller(data, own):
    """Bytes and blocks by the first line of the server's own code on the stack, and what that called."""
    found = collections.defaultdict(lambda: [0, 0])
    frames = [re.fullmatch(r"(?:0x[0-9A-F]+: )?(.*?)(?: \((?:in )?([^()]*)\))?", frame) for frame in data["ftbl"]]
    for point in data["pps"]:
        stack = [(short(frames[index][1]), frames[index][2] or "") for index in point["fs"]]
        # Libraries' generic code is compiled for the server's types, so its name can hold ours, but its file cannot.
        ours = next((at for at, (name, file) in enumerate(stack)
                     if file.split(":")[0] in own or name.lstrip("<").startswith("reports_") and file.split(":")[0] in COMMON_FILES), None)
        if ours is None:
            name = f"(a library) {stack[-1][0]}"
        else:
            name = f"{stack[ours][1]} {stack[ours][0][:70]}" + (f" > {stack[ours - 1][0][:50]}" if ours else "")
        found[name][0] += point["tb"]
        found[name][1] += point["tbk"]
    return found


def allocations(few, many, requests):
    own = own_files()
    before, after = by_caller(few, own), by_caller(many, own)
    rows = sorted(((value[0] - before[name][0], value[1] - before[name][1], name) for name, value in after.items()), reverse=True)
    total = sum(row[0] for row in rows), sum(row[1] for row in rows)
    return [f"{total[0] / requests:,.0f} bytes in {total[1] / requests:,.1f} allocations per PDF",
            f"{'bytes/PDF':>12} {'share':>6} {'blocks':>7}  the server's code > what it called"] + [
        f"{size / requests:12,.0f} {100 * size / total[0]:5.1f}% {blocks / requests:7.1f}  {name[:150]}" for size, blocks, name in rows[:ROWS] if size > 0
    ]


def devtools(lines):
    """Calls, milliseconds, and bytes per PDF of each command.

    The time is from a command to its reply: what the server waits for, not CPU. Commands that are under way
    together, as those of the page that is prepared for the next document, count in full, so the sum can exceed the
    time of a PDF.
    """
    line_format = re.compile(r"\s*([\d.]+) (->|<-)\s+(\d+) (.*)")
    sent, rows, pages = {}, collections.defaultdict(lambda: {"ms": [], "out": 0, "in": 0}), 0
    for line in lines:
        match = line_format.match(line)
        if not match:
            continue
        at, way, size, message = float(match[1]), match[2], int(match[3]), match[4]
        # A command has its id first. A long message is cut in the middle, but both ends are there.
        identity, method = re.match(r'\{"id":(\d+)', message), re.search(r'"method":"([^"]+)"', message)
        if way == "->" and identity and method:
            sent[identity[1]] = at, method[1]
            rows[method[1]]["out"] += size
            pages += method[1] == "Page.printToPDF"
        elif identity and identity[1] in sent:
            started, name = sent.pop(identity[1])
            rows[name]["ms"].append(at - started)
            rows[name]["in"] += size
        elif method:
            rows[f"(event) {method[1]}"]["in"] += size
            rows[f"(event) {method[1]}"]["ms"].append(0.0)
    if not pages:
        return ["No PDF in the log"]
    order = sorted(rows.items(), key=lambda item: (-sum(item[1]["ms"]), -item[1]["in"]))
    return [f"{pages} PDFs", f"{'command':44} {'calls':>6} {'ms':>8} {'median':>7} {'sent B':>10} {'received B':>11}   per PDF"] + [
        f"{name:44} {len(row['ms']) / pages:6.1f} "
        + (" " * 16 if name.startswith("(event)") else f"{sum(row['ms']) / pages:8.2f} {statistics.median(row['ms']):7.2f}")
        + f" {row['out'] / pages:10,.0f} {row['in'] / pages:11,.0f}"
        for name, row in order if row["ms"]
    ]


def main(command, *arguments):
    if command == "prepare":
        return prepare(*arguments)
    if command == "instructions":
        return instructions(*(pathlib.Path(path).read_text() for path in arguments[:2]), int(arguments[2]))
    if command == "allocations":
        return allocations(*(json.loads(pathlib.Path(path).read_text()) for path in arguments[:2]), int(arguments[2]))
    if command == "devtools":
        return devtools(pathlib.Path(arguments[0]).read_text(errors="replace").splitlines())
    sys.exit(__doc__)


if __name__ == "__main__":
    print("\n".join(main(*sys.argv[1:]) if len(sys.argv) > 2 else [__doc__]))
