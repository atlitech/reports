#!/usr/bin/env bun
/** The parts of profile.sh that are easier in TypeScript: what to profile, and its tables. */

import { mkdirSync, readFileSync } from "node:fs";
import { basename, join } from "node:path";
import { choose, run, Stop } from "./cli.ts";
import { BENCH, copyOut, PREFIX, REPOSITORY, RUST, SECCOMP, TOOLS, WORK } from "./containers.ts";
import { DOCUMENTS, imageUrls, requestBody, SCENARIOS } from "./scenarios.ts";
import { grouped } from "./summary.ts";
import { median, sum } from "./verdicts.ts";
import { build, buildTools, checkout, commitOf, version } from "./versions.ts";

const USAGE = `
  profile_tables.ts prepare REVISION DOCUMENT symbols|plain   build what is needed, and print it as shell variables
  profile_tables.ts instructions FEW MANY REQUESTS            from callgrind_annotate, for two lengths REQUESTS apart
  profile_tables.ts allocations FEW MANY REQUESTS             from dhat's files, likewise
  profile_tables.ts devtools LOG                              from the log of devtools-recorder`;

const ROWS = 25;

async function prepare(revision: string, name: string, wanted: string): Promise<string[]> {
  const document = choose("documents", name, DOCUMENTS)[0]!;
  await buildTools(false);
  const { image } = await version(revision);
  let builder = "";
  if (wanted === "symbols") {
    await build(`${PREFIX}:profile`, join(BENCH, "counts"), join(BENCH, "counts/Dockerfile"), "profile");
    const commit = commitOf(revision), stage = (tree: string) => build(`${PREFIX}:build`, tree, undefined, "build");
    if (revision === "worktree") {
      builder = await stage(REPOSITORY);
    } else if (commit) {
      using tree = await checkout(commit);
      builder = await stage(tree.path);
    } else {
      throw new Stop(`${revision} is an image, whose server has no symbols. Name a revision.`);
    }
  } else {
    mkdirSync(join(WORK, "bin"), { recursive: true });
    await copyOut(TOOLS, "/tools", join(WORK, "bin"));
  }
  const { pdf, requests } = SCENARIOS[document];
  const values = { IMAGE: image, BUILDER: builder, BODY: requestBody(document), PDF: pdf, REQUESTS: requests, IMAGES: imageUrls(document), SECCOMP };
  return Object.entries(values).map(([variable, value]) => `${variable}='${String(value).replaceAll("'", "'\\''")}'`);
}

/** A Rust symbol without its hash and crate disambiguators. */
const short = (symbol: string) => symbol.replace(/::h[0-9a-f]{16}\b|\[[0-9a-f]{8,16}\]/g, "");

/**
 * Instructions by function, and in total. callgrind has a line for each file whose code was inlined into a function, and
 * for each level of recursion.
 */
function byFunction(text: string): { total: number; functions: Map<string, number> } {
  const functions = new Map<string, number>();
  let total = 0;
  for (const [, digits, where] of text.matchAll(/^\s*([\d,]+) \(\s*[\d.]+%\)\s+(.*)/gm)) {
    const count = Number(digits!.replaceAll(",", ""));
    if (!total) {
      total = count; // the first line
      continue;
    }
    // file:function'level [binary]
    const name = short(where!.replace(/^\S*?[^:\s]:(?=[^:\s])|'\d+(?= |$)| \[[^\]]*\]$/g, ""));
    functions.set(name, (functions.get(name) ?? 0) + count);
  }
  return { total, functions };
}

export function instructions(few: string, many: string, requests: number): string[] {
  const before = byFunction(few), after = byFunction(many);
  const total = (after.total - before.total) / requests;
  const rows = [...after.functions].map(([name, count]) => ({ name, count: (count - (before.functions.get(name) ?? 0)) / requests }));
  return [
    `${grouped(total, 0)} instructions per PDF`,
    `${"per PDF".padStart(12)} ${"share".padStart(6)}  function`,
    ...rows.sort((a, b) => b.count - a.count).slice(0, ROWS).filter(({ count }) => count > 0)
      .map(({ name, count }) => `${grouped(count, 0).padStart(12)} ${((100 * count) / total).toFixed(1).padStart(5)}%  ${name.slice(0, 120)}`),
  ];
}

/** The part of dhat's output that is used: `fs` has positions in `ftbl`, innermost first. */
export type Dhat = { ftbl: string[]; pps: { tb: number; tbk: number; fs: number[] }[] };

/** Names that both the server's crates and libraries give their files. */
const COMMON_FILES = new Set(["mod.rs", "lib.rs", "main.rs", "error.rs", "message.rs", "connection.rs", "stream.rs", "client.rs", "request.rs"]);

/** Bytes and blocks by the first line of the server's own code on the stack, and what that called. */
export function byCaller({ ftbl, pps }: Dhat, ownFiles: Set<string>): Map<string, { bytes: number; blocks: number }> {
  const frames = ftbl.map((frame) => {
    const [, name = "", place = ""] = frame.match(/^(?:0x[0-9A-F]+: )?(.*?)(?: \((?:in )?([^()]*)\))?$/) ?? [];
    const file = place.split(":")[0]!;
    // Libraries' generic code is compiled for the server's types, so its name can hold ours, but its file cannot.
    return { name: short(name), place, ours: ownFiles.has(file) || (/^<*reports_/.test(short(name)) && COMMON_FILES.has(file)) };
  });
  const found = new Map<string, { bytes: number; blocks: number }>();
  for (const { tb, tbk, fs } of pps) {
    const stack = fs.map((index) => frames[index]!), at = stack.findIndex((frame) => frame.ours), ours = stack[at];
    const called = at > 0 ? ` > ${stack[at - 1]!.name.slice(0, 50)}` : "";
    const name = ours ? `${ours.place} ${ours.name.slice(0, 70)}${called}` : `(a library) ${stack.at(-1)!.name}`;
    const { bytes, blocks } = found.get(name) ?? { bytes: 0, blocks: 0 };
    found.set(name, { bytes: bytes + tb, blocks: blocks + tbk });
  }
  return found;
}

export function allocations(few: Dhat, many: Dhat, requests: number): string[] {
  const own = new Set([...new Bun.Glob("crates/reports-*/src/**/*.rs").scanSync(RUST)].map((path) => basename(path)).filter((file) => !COMMON_FILES.has(file)));
  const before = byCaller(few, own);
  const rows = [...byCaller(many, own)].map(([name, { bytes, blocks }]) => ({
    name, bytes: (bytes - (before.get(name)?.bytes ?? 0)) / requests, blocks: (blocks - (before.get(name)?.blocks ?? 0)) / requests,
  }));
  const total = sum(rows.map((row) => row.bytes));
  return [
    `${grouped(total, 0)} bytes in ${grouped(sum(rows.map((row) => row.blocks)), 1)} allocations per PDF`,
    `${"bytes/PDF".padStart(12)} ${"share".padStart(6)} ${"blocks".padStart(7)}  the server's code > what it called`,
    ...rows.sort((a, b) => b.bytes - a.bytes || b.blocks - a.blocks).slice(0, ROWS).filter(({ bytes }) => bytes > 0)
      .map(({ name, bytes, blocks }) => `${grouped(bytes, 0).padStart(12)} ${((100 * bytes) / total).toFixed(1).padStart(5)}% ${blocks.toFixed(1).padStart(7)}  ${name.slice(0, 150)}`),
  ];
}

/**
 * Calls, milliseconds, and bytes per PDF of each command.
 *
 * The time is from a command to its reply: what the server waits for, not CPU. Commands that are under way together, as
 * those of the page that is prepared for the next document, count in full, so the sum can exceed the time of a PDF.
 */
export function devtools(recording: string): string[] {
  const sent = new Map<string, { at: number; method: string }>();
  const rows = new Map<string, { ms: number[]; out: number; in: number }>();
  const row = (name: string) => rows.get(name) ?? rows.set(name, { ms: [], out: 0, in: 0 }).get(name)!;
  let pages = 0;
  for (const [, time, way, length, message] of recording.matchAll(/^\s*([\d.]+) (->|<-)\s+(\d+) (.*)/gm)) {
    const at = Number(time), size = Number(length);
    // A command has its id first. A long message is cut in the middle, but both ends are there.
    const id = message!.match(/^\{"id":(\d+)/)?.[1], method = message!.match(/"method":"([^"]+)"/)?.[1];
    const command = id && sent.get(id);
    if (way === "->" && id && method) {
      sent.set(id, { at, method });
      row(method).out += size;
      if (method === "Page.printToPDF") pages++;
    } else if (command) {
      sent.delete(id);
      row(command.method).ms.push(at - command.at);
      row(command.method).in += size;
    } else if (method) {
      row(`(event) ${method}`).in += size;
      row(`(event) ${method}`).ms.push(0);
    }
  }
  if (!pages) return ["No PDF in the log"];
  const table = [...rows].filter(([, { ms }]) => ms.length).map(([name, { ms, ...bytes }]) => ({ name, ms, total: sum(ms), ...bytes }));
  return [
    `${pages} PDFs`,
    `${"command".padEnd(44)} ${"calls".padStart(6)} ${"ms".padStart(8)} ${"median".padStart(7)} ${"sent B".padStart(10)} ${"received B".padStart(11)}   per PDF`,
    ...table.sort((a, b) => b.total - a.total || b.in - a.in).map(({ name, ms, total, out, in: received }) => {
      const times = name.startsWith("(event)") ? " ".repeat(16) : `${(total / pages).toFixed(2).padStart(8)} ${median(ms).toFixed(2).padStart(7)}`;
      return `${name.padEnd(44)} ${(ms.length / pages).toFixed(1).padStart(6)} ${times} ${grouped(out / pages, 0).padStart(10)} ${grouped(received / pages, 0).padStart(11)}`;
    }),
  ];
}

async function main(): Promise<void> {
  const [command, ...rest] = process.argv.slice(2);
  const read = (path = "") => readFileSync(path, "utf8");
  const [first, second, third] = rest;
  const lines =
    command === "prepare" && third ? await prepare(first!, second!, third)
    : command === "instructions" && third ? instructions(read(first), read(second), Number(third))
    : command === "allocations" && third ? allocations(JSON.parse(read(first)), JSON.parse(read(second)), Number(third))
    : command === "devtools" && first ? devtools(read(first))
    : undefined;
  if (!lines) throw new Stop(USAGE, 2);
  console.log(lines.join("\n"));
}

if (import.meta.main) await run(main);
