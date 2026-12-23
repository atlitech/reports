#!/usr/bin/env bun
import { existsSync, mkdirSync, renameSync, writeFileSync } from "node:fs";
import { loadavg } from "node:os";
import { basename, dirname, join } from "node:path";
import { choose, log, number, options, run, stamp, Stop } from "./cli.ts";
import {
  clients, CommandFailed, containers, copyOut, COUNTER, cpuModel, docker, dockerCpus, exclusive, inspect, layers, layerSizes, PREFIX,
  slowdown, startLoad, startServer, steadyCores, temporaryDirectory, WORK,
} from "./containers.ts";
import { failure, fileName, HOME, record, report, results, sessions, toolsHash, type Counts, type Load, type Part, type Result, type Session, type Size } from "./results.ts";
import { DOCUMENTS, imageUrls, requestBody, SCENARIOS, SETS, type Cell, type Document } from "./scenarios.ts";
import { SIDES, sum, type Side } from "./verdicts.ts";
import { buildTools, defaultBase, git, version } from "./versions.ts";

const USAGE = `
Compares two versions of the Rust server in small containers: better, worse, or not distinguished.

  compare.ts                                 the working tree against the previous round (about 15 minutes)
  compare.ts --base REV --candidate REV      any two Git revisions, or names of images
  compare.ts --base dotnet                   against the .NET server of the working tree
  compare.ts --only counts,size              what needs no quiet machine (about 2 minutes)
  compare.ts --cells short@1 --only load     one scenario (about 4 minutes)
  compare.ts --set full                      every scenario at every size (over an hour)
  compare.ts --show NAME                     the summary of an earlier run

Raw results and the summary are in rust/bench/work/compare/<name>/. The same --name resumes, or adds to it.
Exit code 2: a number that users notice is over budget.toml, any number is beyond its stop, or the candidate failed.
README.md says how to read it.

  --base NAME        a revision or an image (default: the newest rust-round-* tag the candidate contains)
  --candidate NAME   a revision or an image (default: the working tree)
  --set NAME         ${Object.keys(SETS).join(", ")} (default: quick)
  --cells LIST       instead of a set, for example short@0.5,long@2
  --only PARTS       of size,counts,load
  --blocks N         pairs of runs per cell; under 9 there is no verdict (default: 10)
  --seconds N        of load in each run (default: by scenario); short runs see less
  --name NAME        where the results go
  --record           add the counts and sizes of clean revisions to history.csv
  --no-build         use the tools' images as they are, as the workflow does
  --no-summary       only measure; --show reports it later
  --print-base       print the default base's commit and stop
  --print-cells      print the cells of the set as JSON and stop
  --build-tools      build the tools' images and stop
`;

const PARTS: Part[] = ["size", "counts", "load"];
const FAILURES_TO_STOP = 3;

/** One pod's life: its start, its first PDF, and PDFs under load, with twice the clients it can serve at once. */
async function live(image: string, cell: Cell, seconds?: number): Promise<Load> {
  const [document, cpus] = cell.split("@") as [Document, string];
  const plan = SCENARIOS[document];
  const [server, load] = [`${PREFIX}-server`, `${PREFIX}-load`];
  using _ = containers(server, load);
  const client = startLoad(
    load, requestBody(document), [server], "pod", "--concurrency", clients(cpus),
    "--warmup", seconds ? Math.min(plan.warmup, 1) : plan.warmup, "--duration", seconds ?? plan.seconds * (Number(cpus) < 1 ? 1.5 : 1),
  );
  await client.next(); // It waits for the server.
  await startServer(server, load, image, { cpus, memory: plan.memory });
  const life = await client.next<Omit<Load, "started_unix_s">>();
  // To the microsecond, which Date does not have.
  const [, second, fraction] = (await inspect<string>("container", server, ".State.StartedAt")).match(/^(.*?)(\.\d+)?Z$/)!;
  return { ...life, started_unix_s: Date.parse(`${second}Z`) / 1000 + Number(fraction ?? 0) };
}

/** What the server alone does for a PDF, from valgrind behind the DevTools stub. No clock is involved. */
async function count(image: string, document: Document, side: Side): Promise<Counts> {
  const { pdf, requests } = SCENARIOS[document], body = requestBody(document);
  const name = `${PREFIX}-count-${document}-${side}-${process.pid}`;
  using directory = temporaryDirectory();
  using _ = containers(name);
  await copyOut(image, "/app", directory.path);
  const output = await docker(
    "run", "--rm", "--name", name, "--network", "none", "--cpus", "1", "--volume", `${directory.path}:/app:ro`, "--volume", `${dirname(body)}:/bodies:ro`,
    "--env", `FAKE_IMAGES=${imageUrls(document)}`, COUNTER, "/counts.sh", "/app/reports-server", `/bodies/${basename(body)}`, pdf, requests,
  );
  return JSON.parse(output.trim().split("\n").at(-1)!);
}

/** Compressed as a registry stores it. Layers are remembered: most are the same in every version. */
async function size(image: string): Promise<Size> {
  const memory = Bun.file(join(WORK, "layers.json"));
  const known: Record<string, [number, number]> = (await memory.exists()) ? await memory.json() : {};
  const own = await layers(image);
  const missing = new Set(own.filter((layer) => !known[layer]));
  if (missing.size) {
    Object.assign(known, await layerSizes(image, missing));
    await memory.write(JSON.stringify(known));
  }
  const files = await docker("run", "--rm", "--network", "none", "--entrypoint", "find", image, "/app", "-type", "f", "-printf", "%s\\n");
  const total = (index: 0 | 1) => sum(own.map((layer) => known[layer]![index]));
  return { binary: Math.max(...files.trim().split("\n").map(Number)), image: total(0), image_gzip: total(1) };
}

type Plan = { parts: Part[]; cells: Cell[]; blocks: number; seconds?: number };

/** Fills `directory` with one file per measurement. */
async function measure({ parts, cells, blocks, seconds }: Plan, images: Record<Side, string>, directory: string): Promise<{ slowdown?: number[] }> {
  async function keep<P extends Part>(part: P, cell: string, side: Side, block: number, action: () => Promise<unknown>) {
    const path = join(directory, fileName(part, cell, side, block));
    if (existsSync(path)) return;
    const data = await action().catch((error: unknown) => {
      if (error instanceof CommandFailed || error instanceof SyntaxError) return { failed: error.message };
      throw error;
    });
    writeFileSync(`${path}.partial`, JSON.stringify(data));
    renameSync(`${path}.partial`, path);
    log(`  ${new Date().toTimeString().slice(0, 8)} ${part} ${cell} ${side} ${block}${failure({ part, data } as Result) ? "  FAILED" : ""}`);
  }

  if (parts.includes("size")) for (const side of SIDES) await keep("size", "image", side, 0, () => size(images[side]));
  if (parts.includes("counts")) {
    const jobs = DOCUMENTS.flatMap((document) => SIDES.map((side) => ({ document, side }))).values();
    // They run side by side: nothing else that runs changes a count.
    await Promise.all(Array.from({ length: Math.max(2, (await dockerCpus()) - 2) }, async () => {
      for (const { document, side } of jobs) await keep("counts", document, side, 0, () => count(images[side], document, side));
    }));
  }
  if (!parts.includes("load")) return {};
  using _turn = await exclusive();
  using _cores = await steadyCores();
  const before = await slowdown();
  // So that every recorded start finds its files cached.
  for (const image of new Set(Object.values(images))) await live(image, "short@2", 1);
  for (let block = 0; block < blocks; block++) {
    for (const [position, cell] of cells.entries()) {
      // Who goes first alternates, so that what the order does cancels.
      for (const side of (block + position) % 2 ? SIDES.toReversed() : SIDES) {
        const failed = results(directory).filter((one) => one.part === "load" && one.cell === cell && one.side === side && failure(one));
        if (failed.length < FAILURES_TO_STOP) await keep("load", cell, side, block, () => live(images[side], cell, seconds));
      }
    }
  }
  return { slowdown: [before, await slowdown()] };
}

async function main(): Promise<number | void> {
  const text = { type: "string" } as const, flag = { type: "boolean" } as const;
  const chosen = options(USAGE, {
    base: text, candidate: { ...text, default: "worktree" }, set: { ...text, default: "quick" }, cells: text, only: text,
    blocks: { ...text, default: "10" }, seconds: text, name: text, show: text, record: flag,
    "no-build": flag, "no-summary": flag, "print-base": flag, "print-cells": flag, "build-tools": flag,
  });
  const { candidate } = chosen, base = () => chosen.base ?? defaultBase(candidate);
  const [set] = choose("set", chosen.set, Object.keys(SETS) as (keyof typeof SETS)[], 2);
  const cells = chosen.cells ? choose("cells", chosen.cells, SETS.full) : SETS[set!];
  const finish = (directory: string) => {
    const code = report(directory);
    if (chosen.record) record(directory);
    return code;
  };
  if (chosen["print-cells"]) return console.log(JSON.stringify(cells));
  if (chosen["build-tools"]) return buildTools(true);
  if (chosen["print-base"]) return console.log(git("rev-parse", `${base()}^{commit}`));
  if (chosen.show) return finish(join(HOME, chosen.show));

  const dotnet = [chosen.base, candidate].includes("dotnet"); // valgrind does not run it
  const parts = (chosen.only ? choose("parts", chosen.only, PARTS) : PARTS).filter((part) => !(dotnet && part === "counts"));
  const plan: Plan = { parts, cells, blocks: number("blocks", chosen.blocks, true), seconds: chosen.seconds ? number("seconds", chosen.seconds) : undefined };
  const versions = { base: await version(base()), candidate: await version(candidate) };
  if (!chosen["no-build"]) await buildTools(parts.includes("counts"));
  const images = { base: versions.base.image, candidate: versions.candidate.image };

  const directory = join(HOME, chosen.name ?? stamp());
  mkdirSync(directory, { recursive: true });
  if (sessions(directory).some((one) => SIDES.some((side) => one.images[side] !== images[side]))) {
    throw new Stop(`${directory} holds results of other images. Choose another --name.`);
  }
  const session: Session = {
    started: new Date().toISOString(),
    base: versions.base.title,
    candidate: versions.candidate.title,
    revisions: { base: versions.base.revision, candidate: versions.candidate.revision },
    images,
    machine: await cpuModel(),
    architecture: process.arch === "x64" ? "amd64" : process.arch,
    docker_cpus: await dockerCpus(),
    tools: toolsHash(),
    load: loadavg(),
  };
  const path = join(directory, `session-${Date.now()}000000.json`);
  const save = (more = {}) => writeFileSync(path, JSON.stringify({ ...session, ...more }, null, 1));
  save();
  save(await measure(plan, images, directory));
  log(`Raw results: ${directory}`);
  if (!chosen["no-summary"]) return finish(directory);
}

if (import.meta.main) await run(main);
