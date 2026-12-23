#!/usr/bin/env bun
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { choose, log, number, options, run, Stop } from "./cli.ts";
import { clients, CommandFailed, containers, docker, exclusive, execute, REPOSITORY, RUST, startLoad, startServer, steadyCores, WORK } from "./containers.ts";
import { DOCUMENTS, requestBody, SCENARIOS, type Document } from "./scenarios.ts";
import { percent, signed } from "./summary.ts";
import { asChange, mean, METRICS, sum, type Metric } from "./verdicts.ts";
import { build, buildTools, checkout, defaultBase, git } from "./versions.ts";

// --- What decides how precise it is ---------------------------------------------------------------

const DEFAULTS = { documents: ["short", "scripted"], cpus: "1", containers: "3", blocks: "3" };
/** Seconds of a turn: enough for a few PDFs. Every turn finishes what it began, so a slow document gets one per client. */
const TURN: Record<Document, number> = { short: 1, images: 1, scripted: 1, long: 0.1 };
const WARMUP: Record<Document, number> = { short: 2, images: 2, scripted: 2, long: 0.1 };
const SHOWN = ["cpu_ms", "pdfs_s", "p50_ms", "container_mb", "server_cpu_ms"] as const satisfies Metric[];
type Shown = (typeof SHOWN)[number];

/**
 * How much a pair of containers with the same server differs, as a standard deviation. Measured on GitHub's runners of
 * both architectures; README.md says how. Few pairs cannot tell their own deviation well, so theirs only counts when it
 * is larger.
 */
const DEVIATION: Record<Shown, number> = { cpu_ms: 0.011, pdfs_s: 0.017, p50_ms: 0.023, container_mb: 0.014, server_cpu_ms: 0.028 };
const DEVIATION_LONG: Record<Shown, number> = { cpu_ms: 0.025, pdfs_s: 0.023, p50_ms: 0.036, container_mb: 0.013, server_cpu_ms: 0.18 };
/** The interval's half width in standard errors. The same server twice is then called different in under 1% of all cases. */
const WIDTH = 2.8;
/** A deviation this many times the known one says that something else uses the machine. */
const TOO_BUSY = 3;

/** What one server did in its turn, as `overhead-load duel` reports it. */
export type Turn = {
  side: 0 | 1;
  ok: number;
  errors: Record<string, number>;
  first_error: string | null;
  wall_s: number;
  p50_ms: number;
  cpu_us: number;
  memory_peak: number;
  oom_kills: number;
  server_cpu_ns: number;
};

const numbers = (turn: Turn): Record<Shown, number> => ({
  cpu_ms: turn.cpu_us / 1e3 / turn.ok,
  pdfs_s: turn.ok / turn.wall_s,
  p50_ms: turn.p50_ms,
  container_mb: turn.memory_peak / 1e6,
  server_cpu_ms: turn.server_cpu_ns / 1e6 / turn.ok,
});

/**
 * What one pair of containers says: the ratio of candidate to base, as a logarithm, by metric. It is the mean over the
 * blocks A B B A, in each of which the machine's drift hits both alike. `swapped` when the candidate is A.
 *
 * The blocks are no samples of their own: two containers differ by more than their turns do.
 */
export function pairs(turns: Turn[], swapped = false): Record<Shown, number> {
  const measured = turns.map(numbers);
  const ratio = (metric: Shown) => {
    // Per block (B + B - A - A) / 2.
    const signs = [-1, 1, 1, -1];
    return ((swapped ? -1 : 1) * sum(measured.map((one, turn) => signs[turn % 4]! * Math.log(one[metric])))) / (turns.length / 2);
  };
  return Object.fromEntries(SHOWN.map((metric) => [metric, ratio(metric)])) as Record<Shown, number>;
}

/** The verdict on one metric from the ratios of all pairs of containers. */
export function verdict(metric: Shown, document: Document, ratios: number[]) {
  const middle = mean(ratios), known = (document === "long" ? DEVIATION_LONG : DEVIATION)[metric];
  const observed = Math.sqrt(sum(ratios.map((ratio) => (ratio - middle) ** 2)) / Math.max(1, ratios.length - 1));
  /** The smallest change that would have been seen. */
  const sees = (WIDTH * Math.max(known, observed)) / Math.sqrt(ratios.length);
  const change = asChange({ middle, low: middle - sees, high: middle + sees });
  const higher = METRICS[metric].better === "higher";
  const text = Math.abs(middle) <= sees ? "" : middle > 0 === higher ? "better" : "WORSE";
  return { ...change, text, sees: Math.expm1(sees), busy: observed > TOO_BUSY * known } as const;
}

/** What makes the turns worthless, or undefined. */
export function problem(turns: Turn[], names: string[]): string | undefined {
  for (const { side, ok, errors, first_error, oom_kills } of turns) {
    if (!ok || Object.keys(errors).length) return `${names[side]}: ${first_error ?? "no PDF"}`.slice(0, 300);
    if (oom_kills) return `${names[side]}: processes killed for memory`;
  }
  return undefined;
}

// --- Measuring ------------------------------------------------------------------------------------

const USAGE = `
A first answer in a minute for each document: is the working tree better or worse than the last round?

  quick.ts                          one-page invoice and scripted chart, 1 CPU
  quick.ts short images long        other documents (${DOCUMENTS.join(", ")})
  quick.ts --base REV --cpus 0.5    another version to compare with, another size of pod
  quick.ts --same                   the base against itself: what the noise looks like now

Both servers run at the same time and take turns of a second under load, A B B A, so nothing is started or warmed up
again and the machine's drift hits both alike. Only the server's binary is built, without the slow optimizations that
matter little when Chrome does the work, and mounted into one image: the base's. So it cannot see changes of the
Dockerfile, of start-up, or of the server's own instructions; compare.ts can, and has the last word on a round.

  --base REV         a revision (default: the newest rust-round-* tag)
  --cpus N           of each pod (default: ${DEFAULTS.cpus})
  --containers N     pairs of containers for each document (default: ${DEFAULTS.containers}); more see smaller changes
  --blocks N         of turns A B B A for each pair (default: ${DEFAULTS.blocks})
  --same             compare the base with itself

A number without a verdict is not "the same": beside it is the size of change that it would have missed.
With --containers 2 --blocks 2 it takes half the time and sees 2.5% in CPU per PDF instead of 1.8%.

The raw turns are in rust/bench/work/quick/turns-<document>-<pair>.json. In every second pair, side 0 is the candidate.
`;

const PREFIX = "rustexp-quick";
const HOME = join(WORK, "quick");

/** Compiles the server of `tree` for Linux. Its dependencies and what did not change are kept in a volume. */
async function compile(tree: string, output: string, volume: string): Promise<void> {
  const started = performance.now();
  const builder = readFileSync(join(RUST, "Dockerfile"), "utf8").match(/^FROM (rust:\S+)/m)![1]!;
  // Not every version compared has the profile.
  const profile = ['inherits="release"', 'lto="off"', "codegen-units=16", "incremental=true"].map((setting) => `--config 'profile.quick.${setting}'`);
  const command = `cargo build --locked ${profile.join(" ")} --profile quick -p reports-server && cp /target/quick/reports-server /out/${basename(output)}`;
  await execute([
    "docker", "run", "--rm", "--volume", `${tree}/rust:/src:ro`, "--volume", `${volume}:/target`, "--volume", `${PREFIX}-registry:/usr/local/cargo/registry`,
    "--volume", `${dirname(output)}:/out`, "--workdir", "/src", "--env", "CARGO_TARGET_DIR=/target", "--env", "RUSTUP_TOOLCHAIN=1.100.1", builder, "sh", "-c", command,
  ], { seconds: 3600 }).catch((error: CommandFailed) => {
    throw new Stop(error.message.replace(/^\s*(Compiling|Downloaded) .*\n/gm, ""));
  });
  log(`built ${basename(output)} in ${((performance.now() - started) / 1000).toFixed(0)} s`);
}

async function baseBinary(commit: string): Promise<string> {
  const output = join(HOME, `base-${commit.slice(0, 12)}`);
  if (!existsSync(output)) {
    // In a volume of its own: cargo goes by modification times, which a checkout of another commit confuses.
    using tree = await checkout(commit);
    await execute(["find", join(tree.path, "rust/crates"), "-name", "*.rs", "-exec", "touch", "{}", "+"]);
    await compile(tree.path, output, `${PREFIX}-target-base`);
  }
  return output;
}

/** The turns of one pair of containers. */
async function fight(image: string, binaries: string[], document: Document, cpus: string, blocks: number): Promise<Turn[]> {
  const servers = [`${PREFIX}-0`, `${PREFIX}-1`], load = `${PREFIX}-load`;
  using _ = containers(...servers, load);
  const client = startLoad(
    load, requestBody(document), servers, "duel", "--concurrency", clients(cpus),
    "--warmup", WARMUP[document], "--turn", TURN[document], "--blocks", blocks,
  );
  for (;;) {
    const event = await client.next<{ side: 0 | 1 } | { turns: Turn[] }>();
    if ("turns" in event) return event.turns;
    await startServer(
      servers[event.side]!, load, image, { cpus, memory: SCENARIOS[document].memory },
      "--volume", `${binaries[event.side]}:/app/reports-server:ro`, "--env", `ASPNETCORE_HTTP_PORTS=${8080 + event.side}`,
    );
  }
}

async function main(): Promise<number> {
  const text = { type: "string" } as const;
  const chosen = options(USAGE, {
    base: text, cpus: { ...text, default: DEFAULTS.cpus }, containers: { ...text, default: DEFAULTS.containers },
    blocks: { ...text, default: DEFAULTS.blocks }, same: { type: "boolean" },
  }, true);
  const documents = choose("documents", (chosen.rest.length ? chosen.rest : DEFAULTS.documents).join(), DOCUMENTS, 2);
  const rounds = number("containers", chosen.containers, true), blocks = number("blocks", chosen.blocks, true);
  number("cpus", chosen.cpus);
  if (rounds < 2) throw new Stop("One pair of containers cannot tell how much pairs differ on this machine. Use --containers 2 or more.", 2);
  const started = performance.now();
  const commit = git("rev-parse", `${chosen.base ?? defaultBase("HEAD")}^{commit}`);
  mkdirSync(HOME, { recursive: true });
  const base = await baseBinary(commit), candidate = chosen.same ? base : join(HOME, "candidate");
  if (!chosen.same) await compile(REPOSITORY, candidate, `${PREFIX}-target`);
  // The base's image is the stage for both.
  const image = `${PREFIX}:${commit.slice(0, 12)}`;
  if (!(await docker("images", "--quiet", image)).trim()) {
    using tree = await checkout(commit);
    await build(image, tree.path);
  }
  await buildTools(false);

  const built = performance.now(), took = (since: number, until = performance.now()) => `${((until - since) / 1000).toFixed(0)} s`;

  let failed = false;
  using _turn = await exclusive();
  using _cores = await steadyCores();
  const measuring = performance.now();
  console.log(`${" ".repeat(36)}${"change".padStart(8)}   interval`);
  for (const document of documents) {
    const found: ReturnType<typeof pairs>[] = [];
    let reason: string | undefined;
    for (let round = 0; round < rounds && !reason; round++) {
      // Which one starts first and has the first turn alternates.
      const swapped = round % 2 === 1;
      const turns = await fight(image, swapped ? [candidate, base] : [base, candidate], document, chosen.cpus, blocks);
      writeFileSync(join(HOME, `turns-${document}-${round}.json`), JSON.stringify(turns));
      reason = problem(turns, swapped ? ["candidate", "base"] : ["base", "candidate"]);
      found.push(pairs(turns, swapped));
    }
    if (reason) {
      console.log(`${document.padEnd(10)}FAILED    ${reason}`);
      failed = true;
      continue;
    }
    const busy: string[] = [];
    for (const metric of SHOWN) {
      const { title } = METRICS[metric];
      const { middle, low, high, text, sees, busy: doubtful } = verdict(metric, document, found.map((one) => one[metric]));
      const span = `${signed(low)} to ${signed(high)}`.padEnd(18);
      console.log(`${document.padEnd(10)}${title.padEnd(26)}${signed(middle).padStart(8)}   ${span} ${text || `not distinguished; a change under ${percent(sees)} would not show`}`);
      if (doubtful) busy.push(title);
    }
    if (busy.length) console.log(`${document.padEnd(10)}Do not trust this: the machine is too busy. Pairs of containers differ over ${TOO_BUSY} times more than usual in ${busy.join(", ")}.`);
  }
  log(`${took(started, built)} building, ${took(measuring)} measuring`);
  return failed ? 2 : 0;
}

if (import.meta.main) await run(main);
