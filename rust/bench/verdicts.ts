/** Better, worse, or not distinguished: the arithmetic of compare.ts and quick.ts. No I/O. */

export type Verdict = "better" | "worse" | "not distinguished" | "too few blocks";
/** Ten pairs reach this; nine are the least that can. */
export const CONFIDENCE = 0.995;
export const SIDES = ["base", "candidate"] as const;
export type Side = (typeof SIDES)[number];

type About = {
  title: string;
  unit: string;
  better?: "higher";
  /** Whether users notice it, so that a loss fails. The others say where a change comes from. */
  decides?: true;
  /**
   * Counts and sizes repeat within this fraction (six runs: instructions 0.15%, allocations 0.75%), so a change beyond
   * it is one of the code. Without it, a measurement.
   */
  exact?: number;
};

const ABOUT = {
  cpu_ms: { title: "CPU per PDF", unit: "ms", decides: true },
  pdfs_s: { title: "PDFs per second", unit: "/s", better: "higher", decides: true },
  p50_ms: { title: "Latency, median", unit: "ms", decides: true },
  p95_ms: { title: "Latency, 95th percentile", unit: "ms", decides: true },
  container_mb: { title: "Container memory, peak", unit: "MB", decides: true },
  ready_ms: { title: "Start to ready", unit: "ms", decides: true },
  first_ms: { title: "Start to first PDF", unit: "ms", decides: true },
  server_mb: { title: "Server memory, peak", unit: "MB" },
  server_cpu_ms: { title: "Server CPU per PDF", unit: "ms" },
  instructions: { title: "Server instructions per PDF", unit: "M", exact: 0.005 },
  allocated_kb: { title: "Server allocated per PDF", unit: "KB", exact: 0.01 },
  allocations: { title: "Server allocations per PDF", unit: "", exact: 0.01 },
  binary_mb: { title: "Server binary", unit: "MB", exact: 0.0005 },
  image_mb: { title: "Image", unit: "MB", exact: 0.0005 },
  image_gzip_mb: { title: "Image, compressed", unit: "MB", exact: 0.0005 },
} satisfies Record<string, About>;

export type Metric = keyof typeof ABOUT;
export const METRICS: Record<Metric, About> = ABOUT;
export const METRIC_NAMES = Object.keys(ABOUT) as Metric[];

export const sum = (values: number[]) => values.reduce((total, value) => total + value, 0);
export const mean = (values: number[]) => sum(values) / values.length;

export function median(values: number[]): number {
  const sorted = values.toSorted((a, b) => a - b), half = sorted.length >> 1;
  return sorted.length % 2 ? sorted[half]! : (sorted[half - 1]! + sorted[half]!) / 2;
}

/** How many of the 2^n sign patterns give each value of the Wilcoxon signed-rank statistic. */
export function signedRankCounts(n: number): number[] {
  let counts = [1];
  for (let rank = 1; rank <= n; rank++) {
    const longer = [...counts, ...Array<number>(rank).fill(0)];
    counts.forEach((count, value) => (longer[value + rank]! += count));
    counts = longer;
  }
  return counts;
}

export type Interval = { middle: number; low: number; high: number };

/**
 * The Hodges-Lehmann estimate of the differences' centre and its exact confidence interval.
 *
 * It assumes only that the noise of a pair is symmetric, and one wild pair moves it little. The ends are infinite when
 * there are too few pairs for that confidence.
 */
export function interval(differences: number[], confidence = CONFIDENCE): Interval {
  const n = differences.length;
  const walsh = differences.flatMap((one, i) => differences.slice(i).map((other) => (one + other) / 2)).sort((a, b) => a - b);
  // The largest k with P(W < k) within half of the error allowed on each side.
  const allowed = ((1 - confidence) / 2) * 2 ** n;
  let k = 0, total = 0;
  for (const count of signedRankCounts(n)) {
    total += count;
    if (total > allowed) break;
    k++;
  }
  return { middle: median(walsh), low: k ? walsh[k - 1]! : -Infinity, high: k ? walsh[walsh.length - k]! : Infinity };
}

/** From logarithms of ratios to fractions: 0.1 is 10% more. */
export const asChange = ({ middle, low, high }: Interval): Interval => ({ middle: Math.expm1(middle), low: low === -Infinity ? low : Math.expm1(low), high: Math.expm1(high) });

/** A loss that was worth its price, in budget.toml. */
export type Accepted = { metric: string; scenario: string; allowed: number; since: string; reason: string };

/** budget.toml as it is written. */
export type BudgetFile = {
  allowed: Record<string, number>;
  explains: Record<string, number>;
  stop: Record<string, number | Record<string, number>>;
  accepted?: Accepted[];
};

/** budget.toml for one base. `accepted` has the losses that it still has to be forgiven. */
export type Budget = { allowed: Record<string, number>; stop: BudgetFile["stop"]; accepted: Accepted[] };

/** `contains` says whether the base has a commit: what it has, it does not lose again. */
export function budgetFor(file: BudgetFile, contains: (commit: string) => boolean): Budget {
  return { allowed: { ...file.allowed, ...file.explains }, stop: file.stop, accepted: (file.accepted ?? []).filter((one) => !contains(one.since)) };
}

const scenarioOf = (cell: string) => cell.split("@")[0]!;

/**
 * The allowance for some cells together, and the reasons it is more than usual.
 *
 * All of them count alike, as in `together`, so what one is forgiven counts as its share.
 */
function allowance(budget: Budget, metric: Metric, cells: string[]): { allowed: number; accepted: string } {
  const usual = budget.allowed[metric];
  if (usual === undefined) throw new Error(`budget.toml has no allowance for ${metric}`);
  const forgiven = cells.map((cell) => budget.accepted.filter((one) => one.metric === metric && one.scenario === scenarioOf(cell)));
  return {
    allowed: Math.expm1(mean(forgiven.map((found) => Math.log1p(Math.max(usual, ...found.map((one) => one.allowed)))))),
    accepted: [...new Set(forgiven.flat().map((one) => one.reason))].join("; "),
  };
}

function stopFor(budget: Budget, metric: Metric, cells: string[]): number {
  const stop = budget.stop[metric];
  if (cells.length !== 1 || stop === undefined) return Infinity;
  return typeof stop === "number" ? stop : (stop[scenarioOf(cells[0]!)] ?? Infinity);
}

export type Row = {
  metric: Metric;
  /** Undefined for all of them together. */
  cell?: string;
  base: number;
  candidate: number;
  /** With its interval, as fractions of the base. */
  change: number;
  low: number;
  high: number;
  verdict: Verdict;
  pairs: number;
  allowed: number;
  /** Why more than usual is allowed. */
  accepted: string;
  /** Worse by more than is allowed. */
  over: boolean;
  /** What no version may pass, whatever the one before had. */
  stop: number;
  stopped: boolean;
  fails: boolean;
};

/** What the base and the candidate had, one measured right after the other. */
type Pair = [number, number];
type Pairs = Map<number, Pair>;

/**
 * The verdict on pairs of the cells `cells`. It works on ratios, so that a drift of the machine that hits both of a pair
 * cancels.
 */
function judge(metric: Metric, cell: string | undefined, pairs: Pair[], budget: Budget, cells: string[]): Row {
  const about = METRICS[metric];
  const base = median(pairs.map(([old]) => old)), candidate = median(pairs.map(([, now]) => now));
  const exact = candidate / base - 1;
  const { middle: change, low, high } = about.exact === undefined
    ? asChange(interval(pairs.map(([old, now]) => Math.log(now / old))))
    : { middle: exact, low: exact, high: exact };
  const differs = about.exact === undefined ? low > 0 || high < 0 : Math.abs(change) > about.exact;
  const higher = about.better === "higher";
  const verdict = !Number.isFinite(low) ? "too few blocks" : !differs ? "not distinguished" : change > 0 === higher ? "better" : "worse";
  const { allowed, accepted } = allowance(budget, metric, cells);
  const over = verdict === "worse" && (higher ? -high : low) > allowed;
  const stop = stopFor(budget, metric, cells), stopped = candidate > stop;
  return { metric, cell, base, candidate, change, low, high, verdict, pairs: pairs.length, allowed, accepted, over, stop, stopped, fails: stopped || (over && about.decides === true) };
}

/** One pair per block from the pairs of several cells: the geometric mean of each side. Every cell must have the block. */
function together(cells: Pairs[]): Pair[] {
  const blocks = [...cells[0]!.keys()].filter((block) => cells.every((pairs) => pairs.has(block)));
  const geometric = (block: number, side: 0 | 1) => Math.exp(mean(cells.map((pairs) => Math.log(pairs.get(block)![side]))));
  return blocks.map((block) => [geometric(block, 0), geometric(block, 1)]);
}

/** Numbers by metric, cell, side, and block. */
export type Values = { [metric in Metric]?: Record<string, Partial<Record<Side, Record<number, number>>>> };

/** Per metric one row for all cells together, and then one for each when there are several. */
export function rows(values: Values, budget: Budget): Row[] {
  return METRIC_NAMES.flatMap((metric) => {
    const cells = new Map<string, Pairs>();
    for (const [cell, { base = {}, candidate = {} }] of Object.entries(values[metric] ?? {})) {
      const pairs: Pairs = new Map();
      for (const [block, old] of Object.entries(base)) {
        const now = candidate[Number(block)];
        if (now !== undefined) pairs.set(Number(block), [old, now]);
      }
      if (pairs.size) cells.set(cell, pairs);
    }
    if (!cells.size) return [];
    const common = together([...cells.values()]);
    const whole = common.length ? [judge(metric, undefined, common, budget, [...cells.keys()])] : [];
    return cells.size === 1 ? whole : [...whole, ...[...cells].map(([cell, pairs]) => judge(metric, cell, [...pairs.values()], budget, [cell]))];
  });
}
