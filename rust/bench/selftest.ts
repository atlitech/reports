#!/usr/bin/env bun
import { existsSync, readdirSync, rmSync } from "node:fs";
import { join } from "node:path";
import { choose, options, run } from "./cli.ts";
import { docker, execute, PREFIX, TOOLS } from "./containers.ts";
import { HOME, judged } from "./results.ts";
import { METRIC_NAMES, type Metric } from "./verdicts.ts";
import { buildTools, version } from "./versions.ts";

const USAGE = `
Tests compare.ts against itself: it must find a handicap, and must not find a difference where there is none.

  selftest.ts [--image REV|IMAGE] [--only same,cpu,memory] [--blocks N] [--seconds N]     about 1.5 minutes each

  same     the image under two names: at most one number better or worse, and none over budget
  cpu      a process beside the server that uses about a quarter of a CPU: more CPU per PDF
  memory   a process beside the server that holds 15 MB: more container memory, and nothing else over budget

  --image NAME   what to test with (default: the working tree)
  --cell CELL    where (default: short@1)
  --no-build     use the tools' images as they are
`;

/** What runs beside the candidate, what that must make worse, and what it must leave within budget. */
const CASES: Record<"same" | "cpu" | "memory", { beside?: string; worse: Metric[]; calm: Metric[] }> = {
  same: { worse: [], calm: METRIC_NAMES },
  cpu: { beside: "while :; do /overhead-load burn --seconds 0.03; sleep 0.1; done", worse: ["cpu_ms"], calm: ["server_mb"] },
  memory: { beside: "{ head -c 15000000 /dev/zero; sleep 1d; } | tail -n 1", worse: ["container_mb"], calm: ["cpu_ms", "pdfs_s", "server_mb", "ready_ms"] },
};

async function handicapped(image: string, name: string, beside: string): Promise<string> {
  const tag = `${PREFIX}:selftest-${name}`;
  const start = JSON.stringify(["/usr/bin/tini", "--", "sh", "-c", `(${beside}) & exec ./reports-server`]);
  const stdin = `FROM ${image}\nCOPY --from=${TOOLS} /tools/overhead-load /overhead-load\nENTRYPOINT ${start}\n`;
  await execute(["docker", "build", "--quiet", "--provenance=false", "--tag", tag, "-"], { stdin });
  return tag;
}

await run(async () => {
  const text = { type: "string" } as const;
  const chosen = options(USAGE, {
    image: { ...text, default: "worktree" }, only: { ...text, default: Object.keys(CASES).join() }, blocks: { ...text, default: "10" },
    seconds: { ...text, default: "2" }, cell: { ...text, default: "short@1" }, "no-build": { type: "boolean" },
  });
  const cases = choose("cases", chosen.only, Object.keys(CASES) as (keyof typeof CASES)[]);
  if (!chosen["no-build"]) await buildTools(false);
  const plain = `${PREFIX}:selftest-same`;
  await docker("tag", (await version(chosen.image)).image, plain);
  let good = true;
  for (const name of cases) {
    const { beside, worse, calm } = CASES[name];
    const directory = join(HOME, `selftest-${name}`);
    for (const file of existsSync(directory) ? readdirSync(directory) : []) rmSync(join(directory, file));
    console.log(`--- ${name}`);
    const { exitCode } = Bun.spawnSync([
      process.execPath, join(import.meta.dir, "compare.ts"), "--base", plain, "--candidate", beside ? await handicapped(plain, name, beside) : plain,
      "--only", "load", "--no-build", "--cells", chosen.cell, "--blocks", chosen.blocks, "--seconds", chosen.seconds, "--name", `selftest-${name}`,
    ], { stdout: "inherit", stderr: "inherit" });
    const rows = judged(directory).rows.filter((row) => !row.cell);
    const different = rows.filter((row) => row.verdict !== "not distinguished").map((row) => `${row.metric} is ${row.verdict}`);
    const wrong = [
      ...worse.filter((metric) => rows.find((row) => row.metric === metric)?.verdict !== "worse").map((metric) => `${metric} is not worse`),
      ...rows.filter((row) => calm.includes(row.metric) && row.over).map((row) => `${row.metric} is over budget`),
      // One small difference in the whole summary is luck in 1 of 30 comparisons, by the confidence chosen.
      ...(name === "same" && different.length > 1 ? different : []),
      ...((exitCode !== 0) !== (worse.length > 0) ? [`exit code ${exitCode}`] : []),
    ];
    good &&= !wrong.length;
    console.log(`\n=== ${name}: ${wrong.join("; ") || "as it should be"}\n`);
  }
  return good ? 0 : 1;
});
