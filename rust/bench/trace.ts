#!/usr/bin/env bun
import { chmodSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import { basename, join } from "node:path";
import { options, run, Stop } from "./cli.ts";
import { containers, copyOut, docker, inspect, SECCOMP, TOOLS, WORK } from "./containers.ts";
import { DOCUMENTS, imageUrls, requestBody } from "./scenarios.ts";
import { buildTools, version } from "./versions.ts";

const USAGE = `
Checks that the DevTools stub still does what Chrome does for the server: records what the server sends its browser and
gets back, once with Chrome and once with the stub, for every document, and compares. The counts of compare.ts are only
worth something while that is so.

  trace.ts [--image REV|IMAGE]      default: the working tree
  --no-build                        use the tools' images as they are

The recordings are in rust/bench/work/traces/. Exit code 1: they differ.
`;

export type Trace = { pages: string[]; events: string; browser: string };

/**
 * What a recording says each finished page was sent, and the events of the last page.
 *
 * Repeats of one command in a row count once: how many reads a PDF takes depends on its size.
 */
export function readTrace(recording: string): Trace {
  const pages: Record<string, string[]> = {}, events: Record<string, string[]> = {}, finished: string[] = [];
  const browser = new Set<string>();
  for (const [, way, message] of recording.matchAll(/^\s*[\d.]+ (->|<-)\s+\d+ (.*)/gm)) {
    const method = message!.match(/"method":"([^"]+)"/)?.[1];
    if (!method) continue;
    // A page's id is the last one in the message; the target events carry it in their params.
    const session = [...message!.matchAll(/"sessionId":"([^"]+)"/g)].at(-1)?.[1];
    if (way === "<-") {
      if (session) (events[session] ??= []).push(method);
    } else if (!session) {
      browser.add(method);
    } else {
      if (method === "IO.close") finished.push(session);
      const commands = (pages[session] ??= []);
      if (commands.at(-1) !== method) commands.push(method);
    }
  }
  return {
    // Sorted, because the page prepared in advance races the one in use.
    pages: finished.map((page) => pages[page]!.join(" ")).sort(),
    events: (events[finished.at(-1) ?? ""] ?? []).sort().join(" "),
    browser: [...browser].sort().join(" "),
  };
}

async function recordWith(browser: string, path: string, image: string): Promise<Trace> {
  const name = "rustexp-trace-server", directory = join(WORK, "traces"), log = join(directory, `rust-${browser}.txt`);
  mkdirSync(directory, { recursive: true });
  // The container's user writes there.
  chmodSync(directory, 0o777);
  rmSync(log, { force: true });
  using _ = containers(name);
  const variables = {
    // The recorder speaks no other. The commands are the same over a pipe.
    ReportsEngine__Browser__Transport: "WebSocket",
    ReportsEngine__Browser__ExecutablePath: "/bench/devtools-recorder",
    ReportsServer__Authentication__Mode: "None",
    ReportsEngine__Browser__EnvironmentVariables__RECORDER_BROWSER: path,
    ReportsEngine__Browser__EnvironmentVariables__RECORDER_LOG: `/traces/${basename(log)}`,
    // The stub reports these for every document, Chrome for the one that has them.
    ReportsEngine__Browser__EnvironmentVariables__FAKE_BROWSER_IMAGES: imageUrls("images"),
  };
  // Our own choice: OrbStack publishes a port that another program on the Mac already has.
  using probe = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {} } });
  const { port } = probe;
  probe.stop();
  await docker(
    "run", "--detach", "--name", name, "--security-opt", `seccomp=${SECCOMP}`, "--cpus", 2, "--memory", "2g", "--memory-swap", "2g", "--publish", `127.0.0.1:${port}:8080`,
    "--volume", `${join(WORK, "bin")}:/bench:ro`, "--volume", `${directory}:/traces`,
    ...Object.entries(variables).flatMap(([variable, value]) => ["--env", `${variable}=${value}`]), image,
  );
  const address = `http://127.0.0.1:${port}`;
  const isReady = () => fetch(`${address}/health/ready`).then((response) => response.ok, () => false);
  for (const limit = Date.now() + 60_000; !(await isReady()); await Bun.sleep(100)) {
    if (Date.now() > limit) throw new Stop(`${browser}: the server did not become ready.\n${await docker("logs", "--tail", 20, name)}`);
  }
  // Each once, and the one with images last: its events are compared.
  for (const document of [...DOCUMENTS.filter((one) => one !== "images"), "images"] as const) {
    const response = await fetch(`${address}/convert`, { method: "POST", headers: { "Content-Type": "application/json" }, body: Bun.file(requestBody(document)) });
    const pdf = await response.bytes();
    if (!response.ok) throw new Stop(`${browser}: ${document} was not converted: ${response.status} ${new TextDecoder().decode(pdf).slice(0, 300)}`);
  }
  return readTrace(readFileSync(log, "utf8"));
}

async function main(): Promise<number> {
  const chosen = options(USAGE, { image: { type: "string", default: "worktree" }, "no-build": { type: "boolean" } });
  if (!chosen["no-build"]) await buildTools(false);
  const { image } = await version(chosen.image);
  mkdirSync(join(WORK, "bin"), { recursive: true });
  await copyOut(TOOLS, "/tools", join(WORK, "bin"));
  const variable = "ReportsEngine__Browser__ExecutablePath=";
  const path = (await inspect<string[]>("image", image, ".Config.Env")).find((one) => one.startsWith(variable))!.slice(variable.length);
  const chrome = await recordWith("chrome", path, image), stub = await recordWith("stub", "/bench/fake-browser", image);
  if (!chrome.pages.length || !stub.pages.length) throw new Stop(`A browser was asked for no page. See ${join(WORK, "traces")}`);
  const same = { commands: chrome.pages.join("\n") === stub.pages.join("\n"), "browser commands": chrome.browser === stub.browser, events: chrome.events === stub.events };
  console.log(`The stub against Chrome: ${Object.entries(same).map(([part, equal]) => `${part} ${equal ? "same" : "DIFFERENT"}`).join(", ")}`);
  console.log(`One page: ${chrome.pages[0]}`);
  if (Object.values(same).every(Boolean)) return 0;
  console.log(`See ${join(WORK, "traces")}`);
  return 1;
}

if (import.meta.main) await run(main);
