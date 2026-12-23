"""Better, worse, or not distinguished: the arithmetic of compare.py. No I/O."""

import functools
import math
import statistics

BETTER, WORSE, SAME = "better", "worse", "not distinguished"
CONFIDENCE = 0.99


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


def judge(pairs, better="lower", confidence=CONFIDENCE):
    """The verdict on (base, candidate) pairs, each measured one right after the other.

    Returns the change of the candidate as a fraction of the base with its interval, and the verdict.
    Works on ratios, so that a drift of the machine that hits both of a pair cancels.
    """
    logs = [math.log(candidate / base) for base, candidate in pairs]
    middle, low, high = (math.expm1(value) if math.isfinite(value) else value for value in interval(logs, confidence))
    if low <= 0 <= high:
        verdict = SAME
    else:
        verdict = BETTER if (middle < 0) == (better == "lower") else WORSE
    return {"change": middle, "low": low, "high": high, "verdict": verdict, "pairs": len(pairs)}


def across(documents):
    """One pair per block from the pairs of several documents: the geometric mean of each side.

    `documents` maps a document to its pairs by block. A block counts when every document has it.
    """
    blocks = set.intersection(*(set(pairs) for pairs in documents.values()))
    mean = lambda values: math.exp(statistics.fmean(map(math.log, values)))
    return [
        (mean([pairs[block][0] for pairs in documents.values()]), mean([pairs[block][1] for pairs in documents.values()]))
        for block in sorted(blocks)
    ]


def over_budget(result, better, allowed):
    """Whether the change is worse than `allowed` for certain: the whole interval is beyond it."""
    worse_by = result["low"] if better == "lower" else -result["high"]
    return math.isfinite(worse_by) and worse_by > allowed
