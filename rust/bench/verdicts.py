"""Better, worse, or not distinguished: the arithmetic of compare.py. No I/O."""

import dataclasses
import functools
import math
import statistics

BETTER, WORSE, SAME, UNKNOWN = "better", "worse", "not distinguished", "too few blocks"
# Ten pairs reach this; nine are the least that can.
CONFIDENCE = 0.995
SIDES = ("base", "candidate")


@dataclasses.dataclass(frozen=True)
class Metric:
    title: str
    unit: str
    better: str = "lower"
    # Counts and sizes repeat within this fraction (six runs: instructions 0.15%, allocations 0.75%), so a change
    # beyond it is one of the code. None: a measurement.
    exact: float | None = None


METRICS = {
    "cpu_ms": Metric("CPU per PDF", "ms"),
    "pdfs_s": Metric("PDFs per second", "/s", better="higher"),
    "p50_ms": Metric("Latency, median", "ms"),
    "p95_ms": Metric("Latency, 95th percentile", "ms"),
    "container_mb": Metric("Container memory, peak", "MB"),
    "server_mb": Metric("Server memory, peak", "MB"),
    "server_cpu_ms": Metric("Server CPU per PDF", "ms"),
    "ready_ms": Metric("Start to ready", "ms"),
    "first_ms": Metric("Start to first PDF", "ms"),
    "instructions": Metric("Server instructions per PDF", "M", exact=0.005),
    "allocated_kb": Metric("Server allocated per PDF", "KB", exact=0.01),
    "allocations": Metric("Server allocations per PDF", "", exact=0.01),
    "binary_mb": Metric("Server binary", "MB", exact=0.0005),
    "image_mb": Metric("Image", "MB", exact=0.0005),
    "image_gzip_mb": Metric("Image, compressed", "MB", exact=0.0005),
}


@functools.cache
def signed_rank_counts(n):
    """How many of the 2^n sign patterns give each value of the Wilcoxon signed-rank statistic."""
    counts = [1]
    for rank in range(1, n + 1):
        longer = counts + [0] * rank
        for value, count in enumerate(counts):
            longer[value + rank] += count
        counts = longer
    return tuple(counts)


def interval(differences, confidence=CONFIDENCE):
    """The Hodges-Lehmann estimate of the differences' centre and its exact confidence interval.

    It assumes only that the noise of a pair is symmetric, and one wild pair moves it little. Returns
    (estimate, low, high); the ends are infinite when there are too few pairs for that confidence.
    """
    n = len(differences)
    walsh = sorted((differences[i] + differences[j]) / 2 for i in range(n) for j in range(i, n))
    middle = statistics.median(walsh)
    counts, allowed = signed_rank_counts(n), (1 - confidence) / 2 * 2**n
    # The largest k with P(W < k) within half of the error allowed on each side.
    k = total = 0
    for count in counts:
        if total + count > allowed:
            break
        total += count
        k += 1
    if k == 0:
        return middle, -math.inf, math.inf
    return middle, walsh[k - 1], walsh[-k]


@dataclasses.dataclass(frozen=True)
class Row:
    metric: str
    cell: str | None  # None: all of them together
    base: float
    candidate: float
    change: float  # with its interval, as fractions of the base
    low: float
    high: float
    verdict: str
    pairs: int
    allowed: float
    over: bool

    @property
    def about(self):
        return METRICS[self.metric]


def judge(metric, cell, pairs, budget):
    """The verdict on (base, candidate) pairs, each measured one right after the other.

    It works on ratios, so that a drift of the machine that hits both of a pair cancels.
    """
    about = METRICS[metric]
    if about.exact is None:
        middle, low, high = interval([math.log(new / old) for old, new in pairs])
        change, low, high = (math.expm1(end) if math.isfinite(end) else end for end in (middle, low, high))
        base, candidate = (statistics.median(side) for side in zip(*pairs))
        differs = not low <= 0 <= high
    else:
        base, candidate = (statistics.median(side) for side in zip(*pairs))
        change = low = high = candidate / base - 1
        differs = abs(change) > about.exact
    if not math.isfinite(low):
        verdict = UNKNOWN
    elif not differs:
        verdict = SAME
    else:
        verdict = BETTER if (change < 0) == (about.better == "lower") else WORSE
    allowed = budget["allowed"][metric]
    worse_by = low if about.better == "lower" else -high
    over = verdict == WORSE and worse_by > allowed or candidate > budget.get("limit", {}).get(metric, math.inf)
    return Row(metric, cell, base, candidate, change, low, high, verdict, len(pairs), allowed, over)


def together(cells):
    """One pair per block from the pairs of several cells: the geometric mean of each side.

    `cells` maps a cell to its pairs by block. A block counts when every cell has it.
    """
    blocks = sorted(set.intersection(*(set(pairs) for pairs in cells.values())))
    return [
        tuple(math.exp(statistics.fmean(math.log(pairs[block][side]) for pairs in cells.values())) for side in (0, 1))
        for block in blocks
    ]


def rows(values, budget):
    """Per metric one row for all cells together, and then one for each when there are several.

    `values` maps metric, cell, side, and block to a number.
    """
    found = []
    for metric in METRICS:
        cells = {}
        for cell, sides in values.get(metric, {}).items():
            old, new = (sides.get(side, {}) for side in SIDES)
            pairs = {block: (old[block], new[block]) for block in sorted(old.keys() & new.keys())}
            if pairs:
                cells[cell] = pairs
        if not cells:
            continue
        if common := together(cells):
            found.append(judge(metric, None, common, budget))
        if len(cells) > 1:
            found += [judge(metric, cell, list(pairs.values()), budget) for cell, pairs in cells.items()]
    return found
