"""The arithmetic of run.py: ordering, statistics, verdicts, and tables. No I/O, no Docker."""

import functools
import math
import statistics

CONTROL = ("atli", "atli-b")
MIN_REPEATS = 5
# Five runs against five reach this only when every run of one side is above every run of the other.
SIGNIFICANT = 0.01
NO_DIFFERENCE = "not distinguished"
# Checks of the measurement itself. They do not count as comparisons.
DIAGNOSTICS = {"stub_share", "stub_busy", "foreign_cpus"}


def rotate(variants, position):
    """The order of the variants in block number `position` of a suite.

    Consecutive blocks mirror each other (A B C D, D C B A), so drift cancels between them, and each
    pair starts one further along, so no variant is always first or always next to the same other one.
    """
    start = (position // 2) % len(variants)
    order = variants[start:] + variants[:start]
    return order[::-1] if position % 2 else order


def summary(values):
    return {
        "n": len(values),
        "median": statistics.median(values),
        "min": min(values),
        "max": max(values),
    }


def control_spread(cells):
    """The relative difference between the medians of the two controls, by cell.

    `cells` maps a cell to its values by variant.
    """
    spread = {}
    for cell, by_variant in cells.items():
        first, second = (by_variant.get(name) for name in CONTROL)
        if first and second and statistics.median(first):
            middle = statistics.median(first)
            spread[cell] = abs(statistics.median(second) - middle) / abs(middle)
    return spread


def noise_floor(spread, cell):
    """The smallest relative difference that counts in `cell`.

    One pair of medians can agree by luck, so a cell's floor is never below what is typical of the
    metric across cells.
    """
    if not spread:
        return None
    typical = statistics.median(spread.values())
    return max(spread.get(cell, typical), typical)


@functools.cache
def rank_counts(n, m):
    """How many orders of n and m runs give each value of the Mann-Whitney U statistic."""
    if n == 0 or m == 0:
        return (1,)
    counts = [0] * (n * m + 1)
    # The highest run is either one of the n, which is above all m others, or one of the m.
    for u, count in enumerate(rank_counts(n - 1, m)):
        counts[u + m] += count
    for u, count in enumerate(rank_counts(n, m - 1)):
        counts[u] += count
    return tuple(counts)


def rank_probability(base, other):
    """The exact two-sided Mann-Whitney probability of an order this uneven if nothing differs.

    A tie counts as half, and half a step rounds towards no difference.
    """
    n, m = len(base), len(other)
    wins = sum((b > o) + (b == o) / 2 for b in base for o in other)
    extreme = math.ceil(min(wins, n * m - wins))
    return min(1.0, 2 * sum(rank_counts(n, m)[: extreme + 1]) / math.comb(n + m, n))


def compare(base, other, floor, min_repeats=MIN_REPEATS):
    """The verdict on `other` against `base`: (text, ratio of medians, whether it is a difference)."""
    ratio = None
    if not base:
        return "no baseline", None, False
    if base and other and statistics.median(base):
        ratio = statistics.median(other) / statistics.median(base)
    if min(len(base), len(other)) < min_repeats:
        return "too few runs", ratio, False
    if rank_probability(base, other) > SIGNIFICANT:
        return NO_DIFFERENCE, ratio, False
    if floor is None:
        return "no control", ratio, False
    if ratio is None or abs(ratio - 1) <= floor:
        return NO_DIFFERENCE, ratio, False
    return f"×{ratio:.2f}", ratio, True


def share_lower(base, other):
    """How often a run of `other` is below a run of `base`: 0.5 for no difference, 0 or 1 for a complete one.

    The rank test of `compare` judges the same count.
    """
    pairs = [(b > o) + (b == o) / 2 for b in base for o in other]
    return sum(pairs) / len(pairs)


def number(value):
    """Three significant digits, without an exponent."""
    if value == 0:
        return "0"
    if abs(value) >= 100:
        return f"{value:,.0f}"
    if abs(value) >= 10:
        return f"{value:.1f}"
    return f"{value:.2f}" if abs(value) >= 1 else f"{value:.3f}"


def spread_text(values):
    if not values:
        return "—"
    one = summary(values)
    if one["n"] == 1:
        return number(one["median"])
    return f"{number(one['median'])} ({number(one['min'])}–{number(one['max'])})"


def tabulate(suite, metrics, rows, variants, min_repeats=MIN_REPEATS):
    """Markdown tables and CSV rows for one suite.

    `metrics` is a list of (key, title, unit). `rows` is a list of dicts with `cell`, `variant`,
    `values` (by metric key), and `invalid` (a reason, or None).
    """
    lines, csv_rows = [], []
    order = list(dict.fromkeys(row["cell"] for row in rows))
    reasons = {}
    for row in rows:
        if row["invalid"]:
            reasons.setdefault((row["cell"], row["variant"]), row["invalid"])

    false_alarms = judged = 0
    for key, title, unit in metrics:
        cells = {}
        for row in rows:
            value = row["values"].get(key)
            if value is not None and not row["invalid"]:
                cells.setdefault(row["cell"], {}).setdefault(row["variant"], []).append(value)
        if not cells:
            continue
        # A cell in which every run failed is a result too.
        for cell, _ in reasons:
            cells.setdefault(cell, {})
        failed = {name for _, name in reasons}
        present = [name for name in variants if name in failed or any(name in cells[cell] for cell in cells)]
        # A variant with a discarded run gives no number for that cell, so it cannot be the noise either.
        clean = {
            cell: {name: v for name, v in values.items() if (cell, name) not in reasons}
            for cell, values in cells.items()
        }
        spread = control_spread(clean)
        lines += [f"### {title} ({unit})", ""]
        lines.append("| Cell | " + " | ".join(present) + " | Noise floor |")
        lines.append("| --- |" + " ---: |" * (len(present) + 1))
        for cell in order:
            if cell not in cells:
                continue
            floor = noise_floor(spread, cell)
            base = clean[cell].get(CONTROL[0], [])
            columns = []
            for name in present:
                values = cells[cell].get(name, [])
                reason = reasons.get((cell, name))
                verdict, ratio = "", None
                if reason:
                    verdict = f"discarded: {reason}"
                elif name != CONTROL[0]:
                    # The control is judged by the ranks alone: it is what the floor is made of.
                    own_floor = 0 if name == CONTROL[1] else floor
                    verdict, ratio, real = compare(base, values, own_floor, min_repeats)
                    if name == CONTROL[1] and verdict not in ("too few runs", "no baseline") and key not in DIAGNOSTICS:
                        judged += 1
                        false_alarms += real
                text = spread_text(values)
                columns.append(f"{text}<br>{verdict}" if verdict else text)
                lower = share_lower(base, values) if base and values and not reason else None
                if values:
                    one = summary(values)
                    csv_rows.append(
                        {
                            "suite": suite,
                            "cell": cell,
                            "metric": key,
                            "unit": unit,
                            "variant": name,
                            **one,
                            "share_below_baseline": "" if lower is None else round(lower, 3),
                            "ratio_to_baseline": "" if ratio is None else round(ratio, 4),
                            "noise_floor": "" if floor is None else round(floor, 4),
                            "verdict": verdict,
                        }
                    )
            floor_text = "—" if floor is None else f"{floor:.1%}"
            lines.append(f"| {cell} | " + " | ".join(columns) + f" | {floor_text} |")
        lines.append("")
    if judged:
        lines += [
            f"The two names of `{CONTROL[0]}` differ by the rank test alone in {false_alarms} of {judged}"
            " comparisons. The noise floor, which is made of the same two, is there to catch what the ranks let through.",
            "",
        ]
    return lines, csv_rows
