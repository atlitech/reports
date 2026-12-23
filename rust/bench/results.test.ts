import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { collect, disturbances, failure, fileName, numbers, record, results, type Load, type Phase } from "./results.ts";
import { SETS } from "./scenarios.ts";
import { METRIC_NAMES, SIDES } from "./verdicts.ts";
import { git } from "./versions.ts";

const directories: string[] = [];
afterEach(() => directories.splice(0).forEach((path) => rmSync(path, { recursive: true })));

/** A directory with some files of JSON. */
function directory(files: Record<string, unknown>): string {
  const path = mkdtempSync(join(tmpdir(), "rustexp-compare-test-"));
  directories.push(path);
  for (const [name, data] of Object.entries(files)) writeFileSync(join(path, name), JSON.stringify(data));
  return path;
}

const phase = (ok: number, more: Partial<Phase> = {}): Phase => ({ ok, errors: {}, first_error: null, wall_s: 5, per_second: ok / 5, latency_ms: { p50: 90, p95: 120 }, ...more });
const life = (more: Partial<Load> = {}): Load => ({
  started_unix_s: 100, ready_unix_s: 100.2, first_unix_s: 100.3, first: phase(1), warmup: null, measured: phase(50),
  container: { cpu_us: 5_000_000, memory_peak: 100_000_000, oom_kills: 0 }, server: { cpu_ns: 50_000_000, peak_rss: 15_000_000 },
  generator_cpu_s: 0.1, machine_cpu_s: 5.2, ...more,
});
const load = (more: Partial<Load> = {}) => ({ part: "load", data: life(more) }) as const;

describe("a raw result", () => {
  test("gives the numbers of one life", () => {
    const found = Object.fromEntries(Object.entries(numbers(load())).map(([metric, value]) => [metric, Number(value.toFixed(6))]));
    expect(found).toEqual({ cpu_ms: 100, pdfs_s: 10, p50_ms: 90, p95_ms: 120, container_mb: 100, server_mb: 15, server_cpu_ms: 1, ready_ms: 200, first_ms: 300 });
    expect(numbers(load({ measured: phase(10) }))).not.toHaveProperty("p95_ms");
  });

  test("has every metric in one of the parts", () => {
    const found = [
      load(), { part: "size", data: { binary: 1, image: 1, image_gzip: 1 } } as const,
      { part: "counts", data: { instructions: 1, allocated_bytes: 1, allocations: 1 } } as const,
    ].flatMap((one) => Object.keys(numbers(one)));
    expect(found.sort()).toEqual([...METRIC_NAMES].sort());
  });

  test("fails for a failed request, a killed process, and a failed command", () => {
    expect(failure(load())).toBeUndefined();
    expect(failure(load({ measured: phase(50, { errors: { http_503: 2 }, first_error: "http_503: busy" }) }))).toBe("2 requests failed: http_503: busy");
    expect(failure(load({ container: { ...life().container, oom_kills: 1 } }))).toContain("killed for memory");
    expect(failure({ part: "counts", data: { failed: "docker run\nboom\n" } })).toBe("boom");
  });

  test("is counted and left out when it failed", () => {
    const files = [0, 1, 2].flatMap((block) => [
      [fileName("load", "short@1", "base", block), life()], [fileName("load", "short@1", "candidate", block), block ? life() : { failed: "gone" }],
    ]);
    const { values, failures } = collect(results(directory(Object.fromEntries(files))));
    expect(values.cpu_ms!["short@1"]).toEqual({ base: { 0: 100, 1: 100, 2: 100 }, candidate: { 1: 100, 2: 100 } });
    expect(failures).toEqual({ candidate: { runs: 1, reason: "load short@1: gone" } });
  });

  test("tells of something else on the machine", () => {
    const measured = (more?: Partial<Load>) => [{ ...load(more), cell: "short@1", side: "base", block: 0 } as const];
    expect(disturbances(measured(), [1, 1.1])).toEqual([]);
    expect(disturbances(measured({ machine_cpu_s: 15.1 }), [1, 1.9])).toEqual([
      "Mostly idle cores were 1.9 times slower than busy ones.", "Something else used 2.0 CPUs while this was measured.",
    ]);
  });
});

test("the history has one line per number, and none for what depends on the machine", () => {
  const head = git("rev-parse", "HEAD");
  const path = directory({
    "session-1.json": { revisions: { base: head, candidate: null }, architecture: "arm64", tools: "t" },
    ...Object.fromEntries(SIDES.flatMap((side) => [
      [fileName("size", "image", side, 0), { binary: 9_000_000, image: 7.123456e8, image_gzip: 2e8 }], [fileName("load", "short@1", side, 0), life()],
    ])),
  });
  const said = spyOn(console, "error").mockImplementation(() => {});
  const history = join(path, "history.csv");
  record(path, history);
  record(path, history);
  expect(said.mock.calls[0]![0]).toContain("candidate is no commit");
  said.mockRestore();
  const [head_, ...lines] = readFileSync(history, "utf8").trim().split("\n").map((line) => line.split(","));
  expect(head_).toEqual(["date", "revision", "architecture", "tools", "metric", "scenario", "value", "unit"]);
  expect(lines.map(([, revision, , , metric, , value]) => [revision, metric, value])).toEqual([
    [head.slice(0, 12), "binary_mb", "9"], [head.slice(0, 12), "image_mb", "712.35"], [head.slice(0, 12), "image_gzip_mb", "200"],
  ]);
});

test("the full set has every cell", () => {
  expect(SETS.full).toHaveLength(12);
  expect(SETS.full).toEqual(expect.arrayContaining([...SETS.quick, ...SETS.change]));
});
