import { describe, expect, test } from "bun:test";
import { pairs, problem, verdict, type Turn } from "./quick.ts";
import type { Document } from "./scenarios.ts";
import recorded from "./testdata/quick-turns.json";

/**
 * Turns on GitHub's runners: six pairs of containers with three blocks each. "change" is commit 81cb296 against
 * rust-round-0, and "same" is rust-round-0 against itself. A turn is [ok, wall_s, p50_ms, cpu_us, memory_peak, server_cpu_ns].
 */
const RECORDED = recorded as Record<string, number[][][]>;
const DOCUMENTS = ["short", "images", "scripted"] as const satisfies Document[];
const METRICS = ["cpu_ms", "pdfs_s", "p50_ms", "container_mb", "server_cpu_ms"] as const;

const turns = (rows: number[][]) => rows.map(([ok, wall_s, p50_ms, cpu_us, memory_peak, server_cpu_ns], turn) => (
  { side: [0, 1, 1, 0][turn % 4], ok, wall_s, p50_ms, cpu_us, memory_peak, server_cpu_ns, errors: {}, first_error: null, oom_kills: 0 } as Turn
));
/** The ratio of each pair of containers; in every second one the candidate went first. */
const ratios = (name: string) => RECORDED[name]!.map((rows, round) => pairs(turns(rows), round % 2 === 1));

describe("on GitHub's machines", () => {
  test("the same server is hardly ever called different", () => {
    for (const metric of METRICS) {
      let alarms = 0, comparisons = 0;
      for (const document of DOCUMENTS) for (const architecture of ["arm64", "amd64"]) {
        const found = ratios(`${architecture} ${document} same`).map((one) => one[metric]);
        // Every three of the six pairs. Both sides are the same, so each pair could as well have been the other way round.
        for (let a = 0; a < 6; a++) for (let b = a + 1; b < 6; b++) for (let c = b + 1; c < 6; c++) for (const sign of [1, -1]) {
          comparisons++;
          if (verdict(metric, document, [found[a]!, sign * found[b]!, found[c]!]).text) alarms++;
        }
      }
      expect(comparisons).toBe(240);
      expect(alarms / comparisons).toBeLessThan(0.02);
    }
  });

  test.each([
    ["short", "cpu_ms", -0.177, "better"], ["images", "cpu_ms", -0.281, "better"], ["scripted", "cpu_ms", 0.014, ""],
    ["short", "container_mb", -0.29, "better"], ["images", "container_mb", -0.25, "better"], ["scripted", "container_mb", -0.24, "better"],
    ["scripted", "p50_ms", 0.199, "WORSE"], ["short", "pdfs_s", 0.216, "better"],
  ] as const)("a known change is found: %s %s %d", (document, metric, change, text) => {
    const found = verdict(metric, document, ratios(`arm64 ${document} change`).map((one) => one[metric]));
    expect(found.middle).toBeWithin(change - 0.015, change + 0.015);
    expect(found.text).toBe(text);
  });
});

describe("a verdict", () => {
  test("says what it would have missed", () => {
    const found = verdict("cpu_ms", "short", [0.01, 0.01, 0.01]);
    expect(found.text).toBe("");
    expect(found.sees).toBeCloseTo(0.018, 3);
    expect(verdict("cpu_ms", "short", [0.02, 0.02, 0.02]).text).toBe("WORSE");
    expect(verdict("pdfs_s", "short", [0.03, 0.03, 0.03]).text).toBe("better");
    expect(verdict("cpu_ms", "long", [0.02, 0.02, 0.02]).text).toBe("");
  });

  test("grows careful with pairs that differ, and says when the machine is too busy", () => {
    const found = verdict("cpu_ms", "short", [0.1, 0.02, 0.05]);
    expect(found).toMatchObject({ text: "", busy: true });
    expect(verdict("cpu_ms", "short", [0.05, 0.04, 0.06])).toMatchObject({ text: "WORSE", busy: false });
  });

  test("does not depend on who went first", () => {
    const [first] = RECORDED["arm64 short change"]!, other = first!.map((_, turn) => first![turn ^ 1]!);
    expect(pairs(turns(other), true).cpu_ms).toBeCloseTo(pairs(turns(first!)).cpu_ms, 12);
  });
});

test("a failed request makes the turns worthless", () => {
  const good = turns(RECORDED["arm64 short same"]![0]!), names = ["candidate", "base"];
  expect(problem(good, names)).toBeUndefined();
  const failed = { ...good[1]!, errors: { http_503: 1 }, first_error: "http_503: busy" };
  expect(problem([good[0]!, failed], names)).toBe("base: http_503: busy");
  expect(problem([{ ...good[0]!, oom_kills: 1 }], names)).toBe("candidate: processes killed for memory");
});
