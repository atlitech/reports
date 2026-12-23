/** The raw results of compare.ts, one file each in work/compare/<name>/, and what is made of them. */

import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import budgetFile from "./budget.toml";
import { log, Stop } from "./cli.ts";
import { BENCH, RUST, WORK } from "./containers.ts";
import { markdown, text, type Findings } from "./summary.ts";
import { budgetFor, median, METRIC_NAMES, METRICS, rows, SIDES, sum, type BudgetFile, type Metric, type Row, type Side, type Values } from "./verdicts.ts";
import { contains, describe, git } from "./versions.ts";

export const HOME = join(WORK, "compare");
export const BUDGET: BudgetFile = budgetFile;

/** Fewer samples make a 95th percentile one of the two slowest. */
const SAMPLES_FOR_P95 = 30;
/** A CPU that takes this much longer for the same work when it is mostly idle makes times of small pods doubtful. */
const SLOWDOWN = 1.2;
/** So does this much CPU used by other containers and programs in Docker's machine. */
const FOREIGN_CPUS = 0.5;

/** Requests that one or more clients sent, as overhead-load reports them. */
export type Phase = {
  ok: number;
  errors: Record<string, number>;
  first_error: string | null;
  wall_s: number;
  per_second: number;
  latency_ms: { p50: number; p95: number };
};

/** What `overhead-load pod` prints, and when the container started. */
export type Load = {
  started_unix_s: number;
  ready_unix_s: number;
  first_unix_s: number;
  first: Phase;
  warmup: Phase | null;
  measured: Phase;
  container: { cpu_us: number; memory_peak: number; oom_kills: number };
  server: { cpu_ns: number; peak_rss: number };
  generator_cpu_s: number;
  machine_cpu_s: number;
};
export type Counts = { instructions: number; allocated_bytes: number; allocations: number };
export type Size = { binary: number; image: number; image_gzip: number };
export type Failed = { failed: string };

export type Part = "size" | "counts" | "load";
export type Result = ({ part: "size"; data: Size | Failed } | { part: "counts"; data: Counts | Failed } | { part: "load"; data: Load | Failed });
export type Measured = Result & { cell: string; side: Side; block: number };

/** One run of compare.ts that put results into the directory. */
export type Session = {
  started: string;
  base: string;
  candidate: string;
  revisions: Record<Side, string | null>;
  images: Record<Side, string>;
  machine: string;
  architecture: string;
  docker_cpus: number;
  tools: string;
  load: number[];
  slowdown?: number[];
};

const readJson = <T>(path: string): T => JSON.parse(readFileSync(path, "utf8"));
const jsonFiles = (directory: string) => (existsSync(directory) ? readdirSync(directory).filter((name) => name.endsWith(".json")).sort() : []);

export const fileName = (part: Part, cell: string, side: Side, block: number) => `${part}__${cell}__${side}__${block}.json`;

export function sessions(directory: string): Session[] {
  return jsonFiles(directory).filter((name) => name.startsWith("session-")).map((name) => readJson(join(directory, name)));
}

export function results(directory: string): Measured[] {
  return jsonFiles(directory).filter((name) => name.split("__").length === 4).map((name) => {
    const [part, cell, side, block] = name.slice(0, -".json".length).split("__");
    return { part, cell, side, block: Number(block), data: readJson(join(directory, name)) } as Measured;
  });
}

/** What went wrong, in one line, or undefined. */
export function failure({ part, data }: Result): string | undefined {
  // The command comes first and what it said last.
  if ("failed" in data) return data.failed.trim().split("\n").at(-1)!.slice(0, 200);
  if (part !== "load") return undefined;
  for (const phase of [data.first, data.warmup, data.measured]) {
    const failed = sum(Object.values(phase?.errors ?? {}));
    if (failed) return `${failed} requests failed: ${phase?.first_error?.slice(0, 200)}`;
  }
  if (data.container.oom_kills) return `${data.container.oom_kills} processes killed for memory`;
  return data.first.ok && data.measured.ok ? undefined : "no PDF in time";
}

/** The metrics in one raw result that did not fail. */
export function numbers({ part, data }: Result): { [metric in Metric]?: number } {
  if ("failed" in data) return {};
  if (part === "size") return { binary_mb: data.binary / 1e6, image_mb: data.image / 1e6, image_gzip_mb: data.image_gzip / 1e6 };
  if (part === "counts") return { instructions: data.instructions / 1e6, allocated_kb: data.allocated_bytes / 1e3, allocations: data.allocations };
  const { measured, container, server } = data;
  return {
    cpu_ms: container.cpu_us / 1e3 / measured.ok,
    pdfs_s: measured.per_second,
    p50_ms: measured.latency_ms.p50,
    ...(measured.ok >= SAMPLES_FOR_P95 && { p95_ms: measured.latency_ms.p95 }),
    container_mb: container.memory_peak / 1e6,
    ready_ms: (data.ready_unix_s - data.started_unix_s) * 1e3,
    first_ms: (data.first_unix_s - data.started_unix_s) * 1e3,
    server_mb: server.peak_rss / 1e6,
    server_cpu_ms: server.cpu_ns / 1e6 / measured.ok,
  };
}

export function collect(found: Measured[]): { values: Values; failures: Findings["failures"] } {
  const values: Values = {}, failures: Findings["failures"] = {};
  for (const one of found) {
    const { part, cell, side, block } = one, reason = failure(one);
    if (reason) {
      failures[side] = { runs: (failures[side]?.runs ?? 0) + 1, reason: `${part} ${cell}: ${reason}` };
      continue;
    }
    for (const [metric, value] of Object.entries(numbers(one)) as [Metric, number][]) {
      (((values[metric] ??= {})[cell] ??= {})[side] ??= {})[block] = value;
    }
  }
  return { values, failures };
}

/** What makes the times doubtful, whatever they say. */
export function disturbances(found: Measured[], slowdowns: number[]): string[] {
  const slowest = Math.max(1, ...slowdowns);
  const foreign = found.flatMap((one) => {
    if (one.part !== "load" || "failed" in one.data || failure(one)) return [];
    const { machine_cpu_s, container, generator_cpu_s, measured } = one.data;
    return [(machine_cpu_s - container.cpu_us / 1e6 - generator_cpu_s) / measured.wall_s];
  });
  const others = foreign.length ? median(foreign) : 0;
  return [
    ...(slowest > SLOWDOWN ? [`Mostly idle cores were ${slowest.toFixed(1)} times slower than busy ones.`] : []),
    ...(others > FOREIGN_CPUS ? [`Something else used ${others.toFixed(1)} CPUs while this was measured.`] : []),
  ];
}

export function judged(directory: string): Findings {
  const all = sessions(directory), last = all.at(-1);
  if (!last) throw new Stop(`No results in ${directory}`);
  const found = results(directory), { values, failures } = collect(found);
  const cells = [...new Set(found.filter((one) => one.part === "load" && !failure(one)).map((one) => one.cell))].sort();
  const machines = [...new Set(all.map((one) => one.machine))].sort().join(", ");
  // A workflow's job that has no history knows a revision only by its image.
  const name = (side: Side) => describe(last.revisions[side] ?? "?") ?? last[side];
  return {
    title: `${name("candidate")} against ${name("base")} on ${machines}${cells.length ? `; ${cells.join(", ")} CPU` : ""}`,
    rows: rows(values, budgetFor(BUDGET, (commit) => contains(last.revisions.base, commit))),
    failures,
    warnings: disturbances(found, all.flatMap((one) => one.slowdown ?? [])),
  };
}

export const fails = ({ rows, failures }: { rows: Row[]; failures: Findings["failures"] }) => Boolean(failures.candidate) || rows.some((row) => row.fails);

/** Writes and prints the summary of everything in `directory`. Returns the exit code. */
export function report(directory: string): number {
  const findings = judged(directory);
  writeFileSync(join(directory, "summary.md"), markdown(findings));
  writeFileSync(join(directory, "summary.txt"), `${text(findings)}\n`);
  console.log(text(findings));
  return fails(findings) ? 2 : 0;
}

// --- History --------------------------------------------------------------------------------------

const FIELDS = "date,revision,architecture,tools,metric,scenario,value,unit";

/** Identifies what counts depend on besides the server: another stub or counter starts a new series. */
export function toolsHash(): string {
  const crate = join(RUST, "crates/fake-browser");
  const stub = [...new Bun.Glob("src/**/*.rs").scanSync(crate)].filter((path) => !path.includes("recorder/")).sort().map((path) => join(crate, path));
  const hash = new Bun.CryptoHasher("sha256");
  for (const path of [...stub, join(BENCH, "counts/Dockerfile"), join(BENCH, "counts/counts.sh")]) hash.update(readFileSync(path));
  return hash.digest("hex").slice(0, 8);
}

/** Puts the counts and sizes of clean revisions into history.csv. Times and memory depend on the machine. */
export function record(directory: string, path = join(BENCH, "history.csv")): void {
  const { values } = collect(results(directory)), { revisions, architecture, tools } = sessions(directory).at(-1)!;
  const old = existsSync(path) ? readFileSync(path, "utf8").trim().split("\n").slice(1) : [];
  // A line replaces the one for the same number. No field has a comma.
  const lines = new Map(old.map((line) => [line.split(",").slice(0, -2).join(), line]));
  for (const side of SIDES) {
    const revision = revisions[side];
    if (!revision) {
      log(`Not recorded: the ${side} is no commit, or has changes on top of it.`);
      continue;
    }
    const version = [git("show", "--no-patch", "--format=%cs", revision), revision.slice(0, 12), architecture, tools];
    for (const metric of METRIC_NAMES.filter((name) => METRICS[name].exact !== undefined)) {
      for (const [cell, sides] of Object.entries(values[metric] ?? {})) {
        const value = sides[side]?.[0];
        if (value === undefined) continue;
        const key = [...version, metric, cell].join();
        lines.set(key, `${key},${Number(value.toPrecision(5))},${METRICS[metric].unit}`);
      }
    }
  }
  writeFileSync(path, `${[FIELDS, ...lines.values()].join("\n")}\n`);
}
