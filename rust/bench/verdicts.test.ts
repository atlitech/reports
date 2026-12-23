import { describe, expect, test } from "bun:test";
import { BUDGET } from "./results.ts";
import { DOCUMENTS } from "./scenarios.ts";
import { budgetFor, interval, METRIC_NAMES, METRICS, rows, signedRankCounts, sum, type Budget, type BudgetFile, type Metric, type Values } from "./verdicts.ts";

const TEN = Array.from({ length: 10 });
const ten = (...values: number[]) => TEN.map((_, index) => values[index % values.length]!);
/** As for a base that has every loss that was accepted. */
const usual = budgetFor(BUDGET, () => true);
const allowing = (allowed: Budget["allowed"], stop: Budget["stop"] = {}): Budget => ({ allowed, stop, accepted: [] });

/** The numbers of some cells as `collect` gives them. */
export const values = (metric: Metric, cells: Record<string, [base: number[], candidate: number[]]>): Values => ({
  [metric]: Object.fromEntries(Object.entries(cells).map(([cell, [base, candidate]]) => [cell, { base: { ...base }, candidate: { ...candidate } }])),
});
const row = (metric: Metric, base: number[], candidate: number[], budget = usual, cell = "short@1") => rows(values(metric, { [cell]: [base, candidate] }), budget)[0]!;

describe("the interval", () => {
  // Two-sided 1% critical values of the signed-rank statistic.
  test.each([[8, 0], [10, 3], [20, 37]])("has the published critical value for %d pairs", (n, critical) => {
    const counts = signedRankCounts(n), chance = (last: number) => sum(counts.slice(0, last + 1)) / 2 ** n;
    expect(sum(counts)).toBe(2 ** n);
    expect(chance(critical)).toBeLessThanOrEqual(0.005);
    expect(chance(critical + 1)).toBeGreaterThan(0.005);
  });

  test("needs nine pairs", () => {
    expect(interval(Array(8).fill(0.1))).toEqual({ middle: 0.1, low: -Infinity, high: Infinity });
    expect(interval(Array(9).fill(0.1))).toEqual({ middle: 0.1, low: 0.1, high: 0.1 });
  });

  test("is hardly moved by one wild pair", () => {
    expect(interval([...Array(9).fill(0.01), 3]).middle).toBeCloseTo(0.01);
  });

  test("covers the truth as often as it says", () => {
    let seed = 7, missed = 0;
    const uniform = () => (seed = (seed * 48_271) % 2_147_483_647) / 2_147_483_647;
    const normal = () => Math.sqrt(-2 * Math.log(uniform())) * Math.cos(2 * Math.PI * uniform());
    for (let run = 0; run < 4000; run++) {
      const { low, high } = interval(TEN.map(() => 0.05 + 0.03 * normal()));
      if (low > 0.05 || high < 0.05) missed++;
    }
    expect(missed / 4000).toBeWithin(0.001, 0.008);
  });
});

describe("a verdict", () => {
  const base = [100, 104, 98, 101, 97, 103, 99, 102, 100, 105];

  test("knows which direction is worse", () => {
    const lower = base.map((value) => value * 0.9);
    expect(row("pdfs_s", base, lower).verdict).toBe("worse");
    expect(row("cpu_ms", base, lower).verdict).toBe("better");
  });

  test("is not moved by drift that hits both of a pair", () => {
    const drifting = base.map((value, index) => value * (1 + index));
    const judged = row("cpu_ms", drifting, drifting.map((value) => value * 1.05));
    expect(judged.verdict).toBe("worse");
    expect(judged.change).toBeCloseTo(0.05);
  });

  test("does not take noise for a difference", () => {
    expect(row("cpu_ms", base, base.toReversed()).verdict).toBe("not distinguished");
  });

  test("needs enough blocks", () => {
    expect(row("cpu_ms", [100, 100, 100], [200, 200, 200])).toMatchObject({ verdict: "too few blocks", over: false });
  });

  test.each([["instructions", 1000, 1004, "not distinguished"], ["instructions", 1000, 1010, "worse"], ["binary_mb", 9, 8.9, "better"]] as const)(
    "of counts needs no repeats: %s %d to %d", (metric, old, now, verdict) => expect(row(metric, [old], [now]).verdict).toBe(verdict),
  );

  test("only takes pairs", () => {
    const side = (from: number) => Object.fromEntries(Array.from({ length: 12 }, (_, index) => [from + index, 100]));
    expect(rows({ cpu_ms: { "short@1": { base: side(0), candidate: side(2) } } }, usual)[0]!.pairs).toBe(10);
    expect(rows({ cpu_ms: { "short@1": { base: { 0: 1 } } } }, usual)).toEqual([]);
  });

  test("counts all scenarios alike, however large", () => {
    const [whole, ...alone] = rows(values("cpu_ms", { "short@1": [ten(10), ten(11)], "long@1": [ten(1100), ten(1000)] }), usual);
    expect(whole!.change).toBeCloseTo(0);
    expect(alone.map((one) => one.verdict)).toEqual(["worse", "better"]);
  });
});

describe("the budget", () => {
  test("has an allowance for every metric in its group", () => {
    const names = (decides: boolean) => METRIC_NAMES.filter((name) => Boolean(METRICS[name].decides) === decides).sort();
    expect(Object.keys(BUDGET.allowed).sort()).toEqual(names(true));
    expect(Object.keys(BUDGET.explains).sort()).toEqual(names(false));
    expect(METRIC_NAMES).toEqual(expect.arrayContaining(Object.keys(BUDGET.stop)));
    for (const stop of Object.values(BUDGET.stop)) if (typeof stop === "object") expect(DOCUMENTS).toEqual(expect.arrayContaining(Object.keys(stop)));
    for (const { metric, scenario, reason } of BUDGET.accepted ?? []) {
      expect(METRIC_NAMES).toContain(metric as Metric);
      expect(DOCUMENTS as string[]).toContain(scenario);
      expect(reason).not.toBe("");
    }
  });

  test("is only exceeded when the whole interval is beyond it", () => {
    const budget = allowing({ cpu_ms: 0.02, pdfs_s: 0.02 });
    expect(row("cpu_ms", ten(100), ten(101.9), budget).fails).toBe(false);
    expect(row("cpu_ms", ten(100), ten(102.1), budget).fails).toBe(true);
    // Worse for certain, but perhaps by less than is allowed.
    expect(row("cpu_ms", ten(100), ten(101, 105), budget)).toMatchObject({ verdict: "worse", over: false });
    expect(row("pdfs_s", ten(100), ten(97), budget).fails).toBe(true);
    expect(row("pdfs_s", ten(100), ten(120), budget).fails).toBe(false);
  });

  test("only warns of what explains, until its stop", () => {
    const budget = allowing({ instructions: 0.02 }, { instructions: { short: 3 } });
    for (const [old, now, over, fails] of [[1, 1, false, false], [1, 2.9, true, false], [2.9, 3.1, true, true], [3.2, 3.1, false, true]] as const) {
      expect(row("instructions", [old], [now], budget, "short")).toMatchObject({ over, fails });
    }
    expect(row("instructions", [30], [40], budget, "long").fails).toBe(false);
  });

  test("has stops for one scenario and not for a mean", () => {
    const budget = allowing({ instructions: 0.02 }, { instructions: { short: 3, long: 90 } });
    expect(rows(values("instructions", { short: [[1], [3.5]], long: [[1], [1]] }), budget).map((one) => one.stopped)).toEqual([false, true, false]);
  });

  test("forgives an accepted loss once, and no more than that", () => {
    const accepted = [{ metric: "cpu_ms", scenario: "scripted", allowed: 0.1, since: "abc", reason: "It waits." }];
    const file: BudgetFile = { allowed: { cpu_ms: 0.02 }, explains: {}, stop: {}, accepted };
    const before = budgetFor(file, () => false), after = budgetFor(file, (commit) => commit === "abc");
    expect(row("cpu_ms", ten(100), ten(108), before, "scripted@1")).toMatchObject({ fails: false, accepted: "It waits." });
    expect(row("cpu_ms", ten(100), ten(111), before, "scripted@1").fails).toBe(true);
    expect(row("cpu_ms", ten(100), ten(108), after, "scripted@1").fails).toBe(true);
    expect(row("cpu_ms", ten(100), ten(108), before, "short@1").fails).toBe(true);
    // Its share of all scenarios together, and not one for each of the others.
    const both = values("cpu_ms", { "scripted@1": [ten(100), ten(108)], "short@1": [ten(100), ten(100)] });
    const whole = rows(both, before)[0]!;
    expect(whole.allowed).toBeCloseTo(Math.sqrt(1.1 * 1.02) - 1);
    expect(whole.fails).toBe(false);
    expect(rows(both, after)[0]!.fails).toBe(true);
  });
});
