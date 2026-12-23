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
    return "OVER BUDGET" if row.over else row.verdict.upper() if row.verdict in (WORSE, BETTER) else row.verdict


def split(found):
    """The rows to lead with, worst first, and the scenarios that differ from what all of them together say."""
    whole = {row.metric: row for row in found if not row.cell}
    alone = [row for row in found if row.cell]
    # One scenario over budget matters even if the others make up for it.
    lead = list(whole.values()) + [row for row in alone if row.over and not (whole.get(row.metric) and whole[row.metric].over)]
    odd = [
        row for row in alone
        if row not in lead and row.verdict in (WORSE, BETTER) and (row.metric not in whole or whole[row.metric].verdict != row.verdict)
    ]
    order = {WORSE: 1, BETTER: 2, SAME: 3, UNKNOWN: 4}
    lead.sort(key=lambda row: (not row.over, order[row.verdict], list(METRICS).index(row.metric), -abs(row.change)))
    return lead, odd


def luck(odd):
    """Counts and sizes have none."""
    return " (one in 200 is luck)" if any(row.about.exact is None for row in odd) else ""


def headline(lead, failures):
    count = lambda verdict: sum(row.verdict == verdict for row in lead)
    over = sum(row.over for row in lead)
    parts = [f"{count(verdict)} {verdict}" for verdict in (WORSE, BETTER, SAME, UNKNOWN) if count(verdict) or verdict in (WORSE, BETTER)]
    broken = sum(failures[side] for side in failures)
    unclear = noise(lead) or any(row.verdict == UNKNOWN for row in lead) or not lead
    return ("FAIL: " if over or failures.get("candidate") else "UNCLEAR: " if unclear else "OK: ") + (f"{broken} runs FAILED; " if broken else "") + (f"{over} over budget; " if over else "") + ", ".join(parts)


def failure_lines(failures, reasons):
    return [f"{failures[side]} runs of the {side} failed: {reasons[side]}" for side in ("candidate", "base") if failures.get(side)]


def text(title, found, failures, reasons, warnings):
    lead, odd = split(found)
    lines = [headline(lead, failures), title, *failure_lines(failures, reasons), *warnings, *noise(found), ""]
    told = [row for row in lead if row.over or row.verdict in (WORSE, BETTER)]
    if told:
        lines.append(f"{'':14}{'':42}{'before':>9} {'now':>9} {'':3} {'change':>8}   {CONFIDENCE}")
    for row in told:
        allowed = f"   allowed {row.allowed:.0%}" if row.over else ""
        lines.append(
            f"{label(row):14}{name(row):42}{digits(row.base):>9} {digits(row.candidate):>9} {row.about.unit:3} {percent(row.change):>8}   {span(row)}{allowed}".rstrip()
        )
    quiet = [row for row in lead if row not in told]
    if quiet:
        lines += [""] * bool(told) + ["Not distinguished, and at most this much worse:"]
        lines += [f"  {name(row):40}{limit(row):>6}   {digits(row.candidate):>9} {row.about.unit:3} {span(row)}".rstrip() for row in quiet]
    if odd:
        lines += ["", f"In one scenario only{luck(odd)}:"]
        lines += [f"  {row.verdict:7}{name(row):42}{percent(row.change):>8}   {span(row)}".rstrip() for row in odd]
    return "\n".join([*lines, "", NOTE])


def markdown(title, found, failures, reasons, warnings):
    lead, odd = split(found)
    lines = [f"## {headline(lead, failures)}", "", title, ""]
    lines += [f"> {line}" for line in [*failure_lines(failures, reasons), *warnings, *noise(found)]] + [""]
    head = ["| | | Before | Now | Change | " + CONFIDENCE + " |", "| --- | --- | ---: | ---: | ---: | --- |"]
    if lead:
        lines += head
    for row in lead:
        strong = "**" if row.over or row.verdict == WORSE else ""
        allowed = f" (allowed {row.allowed:.0%})" if row.over else ""
        lines.append(
            f"| {strong}{label(row)}{strong} | {name(row)} | {digits(row.base)} | {digits(row.candidate)} {row.about.unit} "
            f"| {percent(row.change)} | {span(row)}{allowed} |"
        )
    alone = [row for row in found if row.cell]
    if alone:
        lines += ["", f"<details><summary>By scenario{luck(odd)}</summary>", "", *head]
        lines += [
            f"| {label(row)} | {name(row)} | {digits(row.base)} | {digits(row.candidate)} {row.about.unit} | {percent(row.change)} | {span(row)} |"
            for row in alone
        ]
        lines += ["", "</details>"]
    return "\n".join([*lines, "", NOTE, ""])
