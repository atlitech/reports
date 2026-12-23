#!/usr/bin/env bun
/** Runs the conformance suite against one server. See README.md. */

import { basename, join } from "node:path";
import { parseArgs } from "node:util";
import type { Case } from "./suite/case.ts";
import { FAULTS, injector } from "./suite/faults.ts";
import { cleanUp, target } from "./suite/server.ts";
import { clock, parallel } from "./suite/tools.ts";

const USAGE = `bun run.ts --image IMAGE | --command COMMAND [options]

      --image IMAGE        a Docker image of the server
      --command COMMAND    the command line of a local server binary
      --server NAME        rust (the default) or dotnet: which server it is, and so what to expect where the two differ
  -k PATTERN               only tests whose ID contains PATTERN (or matches it, with *); repeatable
  -j, --workers N          test classes to run at once (6)
  -e, --env NAME=VALUE     a setting forced onto every server; repeatable
      --fault NAME         damage the responses on purpose, to check that the suite notices:
                           ${Object.keys(FAULTS).join(", ")}
      --rewrite OLD=>NEW   the same for the requests: replace a text in them
      --record             rewrite the golden OpenAPI documents; needs --server dotnet
  -l, --list               list the selected tests
  -v, --verbose            show durations`;

type Problem = { id: string; note?: string; error: unknown };
type TestClass = { module: string; name: string; tests: string[]; make: () => Case; type: typeof Case };

function usage(message: string): never {
  console.error(`${message}\n\n${USAGE}`);
  process.exit(2);
}

function parse() {
  try {
    return parseArgs({
      options: {
        image: { type: "string" },
        command: { type: "string" },
        server: { type: "string", default: "rust" },
        k: { type: "string", short: "k", multiple: true, default: [] },
        workers: { type: "string", short: "j", default: "6" },
        env: { type: "string", short: "e", multiple: true, default: [] },
        fault: { type: "string" },
        rewrite: { type: "string" },
        record: { type: "boolean", default: false },
        list: { type: "boolean", short: "l" },
        verbose: { type: "boolean", short: "v" },
      },
    }).values;
  } catch (error) {
    usage((error as Error).message);
  }
}

function matches(id: string, patterns: string[]) {
  return (
    !patterns.length ||
    patterns.some((pattern) =>
      pattern.includes("*")
        ? new RegExp(`^${pattern.split("*").map(RegExp.escape).join(".*")}$`).test(id)
        : id.toLowerCase().includes(pattern.toLowerCase()),
    )
  );
}

/** The selected tests, by class, and how many of them are only for the other server. */
async function load(patterns: string[]) {
  // Loaded only now: what tests expect depends on the target.
  const { Case, marks } = await import("./suite/case.ts");
  const classes: TestClass[] = [];
  let elsewhere = 0;
  const directory = join(import.meta.dir, "suite");
  for (const file of [...new Bun.Glob("test_*.ts").scanSync(directory)].sort()) {
    const module = basename(file, ".ts");
    for (const type of Object.values<unknown>(await import(join(directory, file)))) {
      if (typeof type !== "function" || !(type.prototype instanceof Case)) continue;
      const selected = Object.getOwnPropertyNames(type.prototype).filter(
        (test) => test.startsWith("test_") && matches(`suite.${module}.${type.name}.${test}`, patterns),
      );
      const tests = selected.filter((test) => {
        const wanted = marks.get(type.prototype[test])?.only ?? marks.get(type)?.only;
        return !wanted || wanted === target.server;
      });
      elsewhere += selected.length - tests.length;
      const make = () => new (type as unknown as new () => Case)();
      if (tests.length) classes.push({ module, name: type.name, tests, make, type: type as unknown as typeof Case });
    }
  }
  return { classes, elsewhere };
}

const values = parse();
if (!values.image === !values.command) usage("give either --image or --command");
if (values.server !== "rust" && values.server !== "dotnet") usage("--server is rust or dotnet");
if (values.record && values.server !== "dotnet") usage("--record needs --server dotnet, whose documents are the golden ones");
if (values.fault && !(values.fault in FAULTS)) usage(`there is no fault ${values.fault}`);
const pairs = values.env.map((pair) => [pair.slice(0, pair.indexOf("=")), pair.slice(pair.indexOf("=") + 1)] as const);
Object.assign(target, {
  server: values.server,
  image: values.image,
  command: values.command,
  record: values.record,
  extraEnv: Object.fromEntries(pairs),
  fault: values.fault || values.rewrite ? injector(values.fault, values.rewrite) : undefined,
});

const { classes, elsewhere } = await load(values.k);
const total = classes.reduce((sum, { tests }) => sum + tests.length, 0);
if (values.list) {
  for (const { module, name, tests } of classes) for (const test of tests) console.log(`suite.${module}.${name}.${test}`);
  process.exit(0);
}
if (!total) {
  console.error("no test matches");
  process.exit(2);
}

// An interrupt ends the run through the same cleanup as a normal end, and so does an error that nobody caught.
let interrupted = false;
async function abandon(why: unknown, code: number) {
  if (interrupted) return;
  interrupted = true;
  console.error(why);
  await cleanUp();
  process.exit(code);
}
for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"] as const) process.on(signal, () => void abandon("interrupted", 130));
for (const event of ["uncaughtException", "unhandledRejection"]) process.on(event, (error) => void abandon(error, 1));

const { marks, Skipped } = await import("./suite/case.ts");
const began = clock();
const problems: Problem[] = [],
  skipped: string[] = [],
  times: { id: string; seconds: number }[] = [];
let passed = 0;

/** Undoes what a test, or the class, has set up; the error if something fails. */
async function undo(cleanups: (() => unknown)[]) {
  const errors: unknown[] = [];
  for (const cleanup of cleanups.reverse()) {
    try {
      await cleanup();
    } catch (error) {
      errors.push(error);
    }
  }
  return errors;
}

async function run({ module, name, tests, make }: TestClass) {
  const started = clock(),
    found: Problem[] = [],
    instance = make();
  const ofClass = instance.cleanups;
  try {
    await instance.setUp();
    for (const test of tests) await runTest(instance, `suite.${module}.${name}.${test}`, test, found);
  } catch (error) {
    if (error instanceof Skipped) skipped.push(...tests.map((test) => `suite.${module}.${name}.${test}: ${error.message}`));
    else found.push({ id: `setUp (suite.${module}.${name})`, error });
  }
  found.push(...(await undo(ofClass)).map((error) => ({ id: `cleanup (suite.${module}.${name})`, error })));
  problems.push(...found);
  if (interrupted || !(values.verbose || found.length)) return;
  const state = found.length ? `${found.length} FAILED` : "ok";
  console.log(`${module}.${name}: ${tests.length} tests, ${(clock() - started).toFixed(1)} s, ${state}`);
}

async function runTest(instance: Case, id: string, test: string, found: Problem[]) {
  const method = (instance as unknown as Record<string, () => Promise<void>>)[test]!;
  const note = marks.get(method)?.deviation,
    started = clock(),
    errors: Problem[] = [];
  instance.cleanups = [];
  instance.failures = [];
  let skip = false;
  try {
    await instance.beforeEach();
    await method.call(instance);
  } catch (error) {
    if (error instanceof Skipped) skip = !!skipped.push(`${id}: ${error.message}`);
    else errors.push({ id, note, error });
  }
  errors.push(...instance.failures.map(({ label, error }) => ({ id: `${id} [${label}]`, note, error })));
  errors.push(...(await undo(instance.cleanups)).map((error) => ({ id, note, error })));
  times.push({ id, seconds: clock() - started });
  if (!errors.length && !skip) passed++;
  found.push(...errors);
}

/** The message, and where in the suite it comes from. */
function describe(error: unknown) {
  if (!(error instanceof Error)) return String(error);
  const at = error.stack?.split("\n").filter((line) => /\bsuite\/(test_|case\.ts)/.test(line)) ?? [];
  return [`${error.name}: ${error.message}`, ...at].join("\n");
}

try {
  const ordered = classes.map((test) => ({ ...test, cost: test.make().cost })).sort((a, b) => b.cost - a.cost);
  await parallel(Number(values.workers), ordered, run);
} finally {
  if (!interrupted) await cleanUp();
}
if (interrupted) await new Promise(() => {}); // abandon() ends the process

for (const { id, note, error } of problems)
  console.log(`\nFAIL ${id}${note ? ` [the documentation says otherwise: NOTES.md, ${note}]` : ""}\n${describe(error)}`);
for (const entry of skipped) console.log(`skipped ${entry}`);
if (values.verbose) {
  console.log("\nslowest tests:");
  for (const { id, seconds } of times.sort((a, b) => b.seconds - a.seconds).slice(0, 12))
    console.log(`  ${seconds.toFixed(1).padStart(5)} s  ${id}`);
}
console.log(
  `\n${total} tests, ${passed} passed, ${problems.length} failures, ${skipped.length} skipped, ` +
    `${(clock() - began).toFixed(1)} s${elsewhere ? ` (and ${elsewhere} only for the other server)` : ""}`,
);
process.exit(problems.length ? 1 : 0);
