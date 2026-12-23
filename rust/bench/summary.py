"""How compare.py says what it found, as text and as Markdown. No I/O."""

import math

import verdicts
from verdicts import BETTER, METRICS, SAME, UNKNOWN, WORSE

NOTE = "Not distinguished is not proof of no change: the interval says how large one could be."
CONFIDENCE = f"{verdicts.CONFIDENCE:.1%} interval"
# When a loss this large could hide, the comparison says too little.
NOISY = 0.1


def digits(value):
    """Four significant digits, so that a change of 1% shows."""
    return f"{value:,.{max(0, 3 - math.floor(math.log10(abs(value))))}f}" if value else "0"


def percent(value):
    return f"{value * 100:+.1f}%"


def span(row):
    """The interval of a measurement. Counts and sizes have none."""
    if row.about.exact is not None:
        return ""
    return f"{percent(row.low)} to {percent(row.high)}" if math.isfinite(row.low) else UNKNOWN


def at_most(row):
    """How much worse the candidate could still be, as a fraction."""
    return max(0.0, row.high if row.about.better == "lower" else -row.low)


def noise(found):
    """What the comparison was too noisy to say, for the numbers that a whole machine's noise shows in."""
    hidden = [row for row in found if not row.cell and row.metric in ("cpu_ms", "pdfs_s") and row.verdict == SAME and at_most(row) > NOISY]
    return [f"Too noisy: {row.about.title} could be {at_most(row):.0%} worse. Use a quieter machine or more --blocks." for row in hidden]


def name(row):
    return row.about.title + (f", {row.cell}" if row.cell else "")


def limit(row):
    return "?" if row.verdict == UNKNOWN else f"{at_most(row):.1%}" if row.about.exact is None else "same"


def label(row):
    if row.stopped:
        return "BEYOND STOP"
    if row.over:
        return "OVER BUDGET" if row.about.decides else "OVER, WARNS"
    return row.verdict.upper() if row.verdict in (WORSE, BETTER) else row.verdict


def note(row):
    """Why a number is where it is in the list, when that is not clear from it."""
    if row.stopped:
        return f"no version may pass {digits(row.stop)}"
    if row.over:
        return f"allowed {row.allowed:.0%}"
    if row.verdict in (SAME, UNKNOWN):
        return f"at most {limit(row)} worse" if row.about.exact is None and row.verdict == SAME else ""
    return f"accepted: {row.accepted}" if row.accepted and row.verdict == WORSE else ""


def split(found, decides):
    """The rows of one group to lead with, worst first, and the scenarios that differ from all of them together."""
    found = [row for row in found if row.about.decides == decides]
    whole = {row.metric: row for row in found if not row.cell}
    alone = [row for row in found if row.cell]
    # One scenario over budget matters even if the others make up for it.
    lead = list(whole.values()) + [row for row in alone if row.stopped or row.over and not (whole.get(row.metric) and whole[row.metric].over)]
    odd = [
        row for row in alone
        if row not in lead and row.verdict in (WORSE, BETTER) and (row.metric not in whole or whole[row.metric].verdict != row.verdict)
    ]
    order = {WORSE: 1, BETTER: 2, SAME: 3, UNKNOWN: 4}
    lead.sort(key=lambda row: (not row.fails, not row.over, order[row.verdict], list(METRICS).index(row.metric), -abs(row.change)))
    return lead, odd


def luck(odd):
    """Counts and sizes have none."""
    return " (one in 200 is luck)" if any(row.about.exact is None for row in odd) else ""


def headline(found, failures):
    (users, _), (causes, _) = split(found, True), split(found, False)
    parts = [f"{sum(failures.values())} runs FAILED"] if any(failures.values()) else []
    if stopped := sum(row.stopped for row in users + causes):
        parts.append(f"{stopped} beyond the stop")
    if users:
        over, count = sum(row.over for row in users), lambda verdict: sum(row.verdict == verdict for row in users)
        counts = [f"{count(verdict)} {verdict}" for verdict in (WORSE, BETTER, SAME, UNKNOWN) if count(verdict) or verdict in (WORSE, BETTER)]
        parts.append("for users " + ", ".join(([f"{over} over budget"] if over else []) + counts))
    else:
        parts.append("nothing that users notice was measured")
    if warned := sum(row.over for row in causes):
        parts.append(f"{warned} warning{'s' * (warned > 1)} from inside the server")
    unclear = not users or noise(users) or any(row.verdict == UNKNOWN for row in users)
    fails = failures.get("candidate") or any(row.fails for row in users + causes)
    return ("FAIL: " if fails else "UNCLEAR: " if unclear else "OK: ") + "; ".join(parts)


def failure_lines(failures, reasons):
    return [f"{failures[side]} runs of the {side} failed: {reasons[side]}" for side in ("candidate", "base") if failures.get(side)]


GROUPS = ((True, "What users notice, which decides:"), (False, "What explains it, which only warns:"))


def text(title, found, failures, reasons, warnings):
    lines = [headline(found, failures), title, *failure_lines(failures, reasons), *warnings, *noise(found)]
    for decides, heading in GROUPS:
        lead, odd = split(found, decides)
        if not lead:
            continue
        lines += ["", f"{heading:62}{'before':>9} {'now':>9} {'':3} {'change':>8}   {CONFIDENCE}"]
        for row in lead:
            about = "   ".join(filter(None, (span(row), note(row))))
            lines.append(f"  {label(row):18}{name(row):42}{digits(row.base):>9} {digits(row.candidate):>9} {row.about.unit:3} {percent(row.change):>8}   {about}".rstrip())
        if odd:
            lines.append(f"  In one scenario only{luck(odd)}:")
        for row in odd:
            about = "   ".join(filter(None, (span(row), note(row))))
            lines.append(f"  {row.verdict:18}{name(row):66}{percent(row.change):>8}   {about}".rstrip())
    return "\n".join([*lines, "", NOTE])


def table(rows):
    lines = ["| | | Before | Now | Change | " + CONFIDENCE + " |", "| --- | --- | ---: | ---: | ---: | --- |"]
    for row in rows:
        strong = "**" if row.over or row.stopped or row.verdict == WORSE else ""
        about = "; ".join(filter(None, (span(row), note(row))))
        lines.append(
            f"| {strong}{label(row)}{strong} | {name(row)} | {digits(row.base)} | {digits(row.candidate)} {row.about.unit} | {percent(row.change)} | {about} |"
        )
    return lines


def markdown(title, found, failures, reasons, warnings):
    lines = [f"## {headline(found, failures)}", "", title, ""]
    lines += [f"> {line}" for line in [*failure_lines(failures, reasons), *warnings, *noise(found)]]
    for decides, heading in GROUPS:
        lead, _ = split(found, decides)
        if lead:
            lines += ["", f"### {heading.rstrip(':')}", "", *table(lead)]
    if alone := [row for row in found if row.cell]:
        lines += ["", f"<details><summary>By scenario{luck(alone)}</summary>", "", *table(alone), "", "</details>"]
    return "\n".join([*lines, "", NOTE, ""])
