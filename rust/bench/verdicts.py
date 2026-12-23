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
    # Whether users notice it, so that a loss fails. The others say where a change comes from.
    decides: bool = False
    # Counts and sizes repeat within this fraction (six runs: instructions 0.15%, allocations 0.75%), so a change
    # beyond it is one of the code. None: a measurement.
    exact: float | None = None


METRICS = {
    "cpu_ms": Metric("CPU per PDF", "ms", decides=True),
    "pdfs_s": Metric("PDFs per second", "/s", better="higher", decides=True),
    "p50_ms": Metric("Latency, median", "ms", decides=True),
    "p95_ms": Metric("Latency, 95th percentile", "ms", decides=True),
    "container_mb": Metric("Container memory, peak", "MB", decides=True),
    "ready_ms": Metric("Start to ready", "ms", decides=True),
    "first_ms": Metric("Start to first PDF", "ms", decides=True),
    "server_mb": Metric("Server memory, peak", "MB"),
    "server_cpu_ms": Metric("Server CPU per PDF", "ms"),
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
    over: bool  # worse by more than is allowed
    stop: float  # what no version may pass, whatever the one before had
    accepted: str = ""  # why more than usual is allowed

    @property
    def about(self):
        return METRICS[self.metric]

    @property
    def stopped(self):
        return self.candidate > self.stop

    @property
    def fails(self):
        return self.stopped or self.over and self.about.decides


@dataclasses.dataclass(frozen=True)
class Budget:
    """budget.toml, for one base. `accepted` has the losses that it still has to be forgiven."""

    allowed: dict
    stop: dict = dataclasses.field(default_factory=dict)
    accepted: tuple = ()

    @classmethod
    def read(cls, data, contains):
        """`contains` says whether the base has a commit: what it has, it does not lose again."""
        return cls(data["allowed"] | data["explains"], data["stop"], tuple(one for one in data.get("accepted", ()) if not contains(one["since"])))

    def of(self, metric, cells):
        """The allowance for some cells together, and the reasons it is more than usual.

        All of them count alike, as in `together`, so what one is forgiven counts as its share.
        """
        usual, reasons, logs = self.allowed[metric], [], []
        for cell in cells:
            found = [one for one in self.accepted if one["metric"] == metric and one["scenario"] == scenario(cell)]
            reasons += [one["reason"] for one in found]
            logs.append(math.log1p(max([usual, *(one["allowed"] for one in found)])))
        return math.expm1(statistics.fmean(logs)), "; ".join(dict.fromkeys(reasons))

    def stops(self, metric, cell):
        stop = self.stop.get(metric, math.inf)
        return stop.get(scenario(cell), math.inf) if isinstance(stop, dict) else stop


def scenario(cell):
    return cell.partition("@")[0]


def judge(metric, cell, pairs, budget, cells):
    """The verdict on (base, candidate) pairs, each measured one right after the other. `cells` are those in them.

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
    allowed, accepted = budget.of(metric, cells)
    worse_by = low if about.better == "lower" else -high
    stop = budget.stops(metric, cells[0]) if len(cells) == 1 else math.inf
    return Row(metric, cell, base, candidate, change, low, high, verdict, len(pairs), allowed, verdict == WORSE and worse_by > allowed, stop, accepted)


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
            found.append(judge(metric, None, common, budget, list(cells)))
        if len(cells) > 1:
            found += [judge(metric, cell, list(pairs.values()), budget, [cell]) for cell, pairs in cells.items()]
    return found
