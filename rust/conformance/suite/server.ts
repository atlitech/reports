/** Starts the server under test, as a container or as a local binary, and cleans it up. */

import { randomBytes } from "node:crypto";
import { readdirSync, rmSync } from "node:fs";
import { mkdtemp, readdir, readFile, rm } from "node:fs/promises";
import net from "node:net";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { type Address, Connection, type Headers, NoResponse, type Response, TimedOut } from "./http.ts";
import { Pdf } from "./pdf.ts";
import { clock, sleep, waitFor } from "./tools.ts";

const ROOT = resolve(import.meta.dir, "../../..");
const SECCOMP = join(ROOT, "deploy/seccomp/chromium.json");
// Another prefix tells apart the containers of people who share a machine.
export const RUN = (process.env.CONFORMANCE_PREFIX ?? "rustexp-conformance-") + randomBytes(3).toString("hex");
export const LABEL = "rustexp-conformance-run";
const READY_TIMEOUT = 90;

/** Settings, as environment variables. Null takes away one that was there. */
export type Env = Record<string, string | number | null>;
/** A conversion's options, as they are in the request. */
export type Options = Record<string, unknown>;
type Running = { address: Address; close(): void };

/** What to run; set once by run.ts, before the tests are loaded. */
export const target = {
  /** Which of the two servers this is. */
  server: "rust" as "rust" | "dotnet",
  image: undefined as string | undefined,
  command: undefined as string | undefined,
  extraEnv: {} as Env,
  /** From faults.ts: puts something between the suite and the server. */
  fault: undefined as ((server: Address) => Promise<Running>) | undefined,
  record: false,
  get inDocker() {
    return this.image !== undefined;
  },
  /** The name under which the server under test reaches this machine. */
  get host() {
    return this.inDocker ? "host.docker.internal" : "127.0.0.1";
  },
};

/** Where fixtures listen so that the server under test can reach them. */
export const bindAddress = () => (target.inDocker && process.platform === "linux" ? "0.0.0.0" : "127.0.0.1");

// Everything that needs an end. Once the run is over, nothing new may start.
const live = new Set<Server>();
const starting = new Set<Promise<unknown>>();
let over = false;

type Execution = { check?: boolean; timeout?: number; input?: string };

async function execute(command: string[], { check = true, timeout = 60, input }: Execution = {}) {
  const child = Bun.spawn(command, {
    stdin: input === undefined ? "ignore" : Buffer.from(input),
    stdout: "pipe",
    stderr: "pipe",
  });
  let late = false;
  const timer = setTimeout(() => {
    late = true;
    child.kill("SIGKILL");
  }, timeout * 1000);
  const [stdout, stderr, code] = await Promise.all([child.stdout.text(), child.stderr.text(), child.exited]);
  clearTimeout(timer);
  const what = command.slice(0, 2).join(" ");
  if (late) throw new TimedOut(`${what} took longer than ${timeout} s`);
  if (check && code !== 0) throw new Error(`${what} failed: ${stderr}`);
  return { stdout, stderr, code };
}

export async function docker(command: (string | number)[], options?: Execution) {
  const creates = /^(run|create|network|volume)$/.test(String(command[0]));
  if (over && creates) throw new Error("the run is over");
  const execution = execute(["docker", ...command.map(String)], options);
  if (creates) {
    const settled: Promise<unknown> = execution.catch(() => {}).finally(() => starting.delete(settled));
    starting.add(settled);
  }
  return (await execution).stdout;
}

const defined = (env: Env) =>
  Object.fromEntries(Object.entries(env).flatMap(([name, value]) => (value === null ? [] : [[name, String(value)]])));

const setting = (env: Env) => Object.entries(defined(env)).flatMap(([name, value]) => ["--env", `${name}=${value}`]);

export type Process = { pid: number; parent: number; state: string; command: string };

export type Start = {
  /** Wait until it is ready, and not only alive. */
  ready?: boolean;
  /** Wait until it answers at all. */
  wait?: boolean;
  mounts?: [source: string, target: string][];
  network?: string;
  hosts?: Record<string, string>;
  /** The container's memory limit. */
  memory?: string;
  tmpfs?: string;
  /** A Docker volume for the temporary directory, which other servers can share. */
  volume?: string;
  /** The most a thread's stack may take, in bytes. */
  stack?: number;
  /** Settings that a test is about, which run.ts --env does not change. */
  regardless?: Env;
};

let started = 0;

/** One running server. */
export class Server {
  readonly name = `${RUN}-${++started}`;
  address!: Address;
  readonly #env: Record<string, string>;
  #fault?: Running;
  #stopped?: Promise<void>;
  // Of a local server only.
  #process!: Bun.Subprocess;
  #temporary!: string;

  private constructor(env: Env, regardless: Env = {}) {
    this.#env = defined({ ReportsServer__Authentication__Mode: "None", ...env, ...target.extraEnv, ...regardless });
  }

  static async start(env: Env = {}, { ready = true, wait = true, ...options }: Start = {}) {
    const server = new Server(env, options.regardless);
    live.add(server);
    try {
      server.address = { host: "127.0.0.1", port: await freePort() };
      await (target.inDocker ? server.#startContainer(options) : server.#startProcess(options));
      if (target.fault && wait) {
        server.#fault = await target.fault(server.address);
        server.address = server.#fault.address;
      }
      if (wait) await server.#waitUntilUp(ready ? "/health/ready" : "/health/live");
      return server;
    } catch (error) {
      await server.stop();
      throw error;
    }
  }

  async #startContainer({ mounts = [], network, hosts = {}, memory, tmpfs, volume, stack }: Start) {
    if (process.platform === "linux") hosts = { "host.docker.internal": "host-gateway", ...hosts };
    await docker([
      "run",
      "--detach",
      "--name",
      this.name,
      "--label",
      `${LABEL}=${RUN}`,
      "--publish",
      `127.0.0.1:${this.address.port}:8080`,
      "--security-opt",
      `seccomp=${SECCOMP}`,
      ...Object.entries(hosts).flatMap(([host, address]) => ["--add-host", `${host}:${address}`]),
      ...(network ? ["--network", network] : []),
      ...(memory ? ["--memory", memory, "--memory-swap", memory] : []), // without swap, as in Kubernetes
      ...(tmpfs ? ["--tmpfs", tmpfs] : []),
      ...(stack ? ["--ulimit", `stack=${stack}:-1`] : []),
      ...(volume ? ["--mount", `type=volume,source=${volume},target=/tmp`] : []),
      ...mounts.flatMap(([source, path]) => ["--mount", `type=bind,source=${source},target=${path}`]),
      ...setting(this.#env),
      target.image!,
    ]);
  }

  async #startProcess({ mounts }: Start) {
    if (mounts?.length) throw new Error("mounts need --image");
    this.#temporary = await mkdtemp(join(tmpdir(), `${RUN}-`));
    const { PATH, HOME, LANG } = process.env;
    const command = target.command!.split(" ");
    const program = [Bun.which(command[0]!), ...command.slice(1)].findLast((part) => part?.includes("/"));
    const log = Bun.file(`${this.#temporary}.log`);
    this.#process = Bun.spawn(command, {
      env: {
        PATH,
        HOME,
        LANG,
        ASPNETCORE_HTTP_PORTS: String(this.address.port),
        ASPNETCORE_URLS: `http://127.0.0.1:${this.address.port}`,
        TMPDIR: this.#temporary,
        ...this.#env,
      },
      // Its own directory, where a .NET server finds its appsettings.json.
      cwd: program ? dirname(resolve(program)) : undefined,
      stdin: "ignore",
      stdout: log,
      stderr: log,
      detached: true,
    });
  }

  async #waitUntilUp(path: string) {
    const deadline = clock() + READY_TIMEOUT;
    let last = "no answer";
    while (clock() < deadline) {
      try {
        const response = await this.get(path, [], 5);
        if (response.status === 200) return;
        last = String(response);
      } catch (error) {
        last = String(error);
        if ((await this.exitCode()) !== null)
          throw new Error(`the server exited during startup:\n${(await this.logs()).slice(-3000)}`);
      }
      await sleep(0.05);
    }
    throw new Error(`${path} never answered 200 (${last}):\n${(await this.logs()).slice(-3000)}`);
  }

  // Requests

  connect(timeout?: number) {
    return new Connection(this.address, timeout);
  }

  async request(
    method: string,
    path: string,
    { body, headers, timeout }: { body?: Buffer; headers?: Headers; timeout?: number } = {},
  ) {
    const connection = this.connect(timeout);
    try {
      connection.sendRequest(method, path, headers, body);
      return await connection.readResponse(method === "HEAD");
    } finally {
      connection.close();
    }
  }

  get(path: string, headers: Headers = [], timeout?: number) {
    return this.request("GET", path, { headers, timeout });
  }

  /** POST /convert with a body given as bytes, text, or an object to encode as JSON. */
  post(
    body: unknown,
    headers: Headers = [],
    { type = JSON_TYPE, path = "/convert", timeout }: { type?: string | null; path?: string; timeout?: number } = {},
  ) {
    return this.request("POST", path, { body: encode(body), headers: jsonHeaders(headers, type), timeout });
  }

  convert(html: string, options: Options = {}, headers: Headers = []) {
    return this.post(conversion(html, options), headers);
  }

  async pdf(html: string, options?: Options, headers?: Headers) {
    const response = await this.convert(html, options, headers);
    if (response.status !== 200 || !response.complete) throw new Error(`the conversion failed: ${response}`);
    return new Pdf(response.body);
  }

  /** Sends a conversion and returns its connection without waiting for the answer. */
  begin(html: string, options: Options = {}, headers: Headers = []) {
    const connection = this.connect();
    connection.sendRequest("POST", "/convert", jsonHeaders(headers), encode(conversion(html, options)));
    return connection;
  }

  // Looking inside

  async logs() {
    if (!target.inDocker) return readFile(`${this.#temporary}.log`, "utf8").catch(() => "");
    const { stdout, stderr } = await execute(["docker", "logs", this.name], { check: false });
    return stdout + stderr;
  }

  /** The exit code, or null while the server runs. */
  async exitCode(): Promise<number | null> {
    if (!target.inDocker) return this.#process.exitCode;
    const state = JSON.parse(await docker(["inspect", "--format", "{{json .State}}", this.name]));
    return state.Status === "exited" ? state.ExitCode : null;
  }

  async waitForExit(timeout = 60) {
    if (!target.inDocker)
      return Promise.race([
        this.#process.exited,
        sleep(timeout).then(() => {
          throw new TimedOut("still running");
        }),
      ]);
    try {
      return Number(await docker(["wait", this.name], { timeout }));
    } catch (error) {
      if (!(error instanceof TimedOut)) throw error;
      const processes = await docker(["top", this.name, "-eo", "pid,ppid,stat,wchan:20,etime,args"], { check: false });
      throw new Error(`still running after ${timeout} s\n${processes.slice(0, 4000)}\n${(await this.logs()).slice(-4000)}`);
    }
  }

  /**
   * Runs a script as the server's user, where the server runs; `input` is what it reads. `root` may look into every
   * process of a container, also one that forbids its own user to.
   */
  async shell(script: string, { root = false, ...options }: Execution & { root?: boolean } = {}) {
    if (!target.inDocker) return (await execute(["sh", "-c", script], options)).stdout;
    const more = [...(options.input === undefined ? [] : ["--interactive"]), ...(root ? ["--privileged", "--user", "0"] : [])];
    return docker(["exec", ...more, this.name, "sh", "-c", script], options);
  }

  /** The server's process and everything below it, zombies included. */
  async processes() {
    const found = target.inDocker ? await this.#containerProcesses() : await localProcesses();
    const below = (process: Process): Process[] => [
      process,
      ...found.filter((other) => other.parent === process.pid).flatMap(below),
    ];
    const root = target.inDocker ? 1 : this.#process.pid;
    return found.filter(({ pid }) => pid === root).flatMap(below);
  }

  async #containerProcesses() {
    const listing = await this.shell(
      "for d in /proc/[0-9]*; do s=$(cat $d/stat 2>/dev/null) || continue; printf '%s\\001' \"$s\"; " +
        "tr '\\000\\n' '  ' < $d/cmdline 2>/dev/null; printf '\\002'; done",
    );
    return [...listing.matchAll(/(\d+) \(([^\x01]*)\) (\S) (\d+)[^\x01]*\x01([^\x02]*)\x02/g)].map(
      ([, pid, name, state, parent, command]): Process => ({
        pid: Number(pid),
        parent: Number(parent),
        state: state!,
        command: command!.trim() || `[${name}]`,
      }),
    );
  }

  /** The server itself; in a container, an init process starts it. */
  async process() {
    const [root, first] = await this.processes();
    return (target.inDocker ? first : root)!;
  }

  /** The most memory the server's process has had, without its browser, in megabytes; needs /proc. */
  async peakMemory() {
    const status = await this.shell(`cat /proc/${(await this.process()).pid}/status`);
    return (Number(/VmHWM:\s+(\d+) kB/.exec(status)![1]) * 1024) / 1e6;
  }

  /** The browser's main process, or null. */
  async browser() {
    // It has a debugging port or a debugging pipe.
    const candidates = (await this.processes()).filter(
      ({ command, state }) => command.includes("--remote-debugging-p") && !command.includes("--type=") && state !== "Z",
    );
    // Some builds fork before they exec; the outermost process is the browser.
    return candidates.find(({ parent }) => !candidates.some(({ pid }) => pid === parent)) ?? null;
  }

  async browserId() {
    return (await this.browser())?.pid;
  }

  async renderers() {
    return (await this.processes()).filter(({ command, state }) => command.includes("--type=renderer") && state !== "Z");
  }

  async kill(pid: number | undefined, signal = "KILL") {
    await this.shell(`kill -${signal} ${pid}`);
  }

  /** What is in the server's temporary directory; also works once it has stopped. */
  async temporaryEntries() {
    if (!target.inDocker) return readdir(this.#temporary);
    if ((await this.exitCode()) === null) return (await this.shell("ls -A /tmp")).split("\n").filter(Boolean);
    const changes = (await docker(["diff", this.name])).matchAll(/^[AC] \/tmp\/([^/\n]+)/gm);
    return [...new Set(Array.from(changes, ([, name]) => name!))];
  }

  /** The directories in which its browsers keep their data. */
  async profiles() {
    return (await this.temporaryEntries()).filter((name) => !/^(dotnet-|clr-|\.)/.test(name));
  }

  // Stopping

  /** Sends SIGTERM without waiting for the end. */
  async terminate() {
    if (target.inDocker) await docker(["kill", "--signal", "TERM", this.name]);
    else this.#process.kill("SIGTERM");
  }

  /** Removes the server at once; shutdown tests use terminate() first. */
  stop() {
    return (this.#stopped ??= this.#remove().finally(() => live.delete(this)));
  }

  async #remove() {
    this.#fault?.close();
    if (target.inDocker) {
      await docker(["rm", "--force", "--volumes", this.name], { check: false });
    } else if (this.#process) {
      this.#process.kill("SIGTERM");
      await Promise.race([this.#process.exited, sleep(10)]);
      try {
        process.kill(-this.#process.pid, "SIGKILL"); // whatever is left of its group
      } catch {}
      await this.#process.exited;
      for (const path of [this.#temporary, `${this.#temporary}.log`]) await rm(path, { recursive: true, force: true });
    }
  }
}

/**
 * A port nobody uses, below those that the systems hand out by themselves. Docker would find one, too, but on a Mac it
 * knows only its own: it also publishes ports of other programs, which then get the requests.
 */
async function freePort(): Promise<number> {
  const port = 20_000 + Math.floor(Math.random() * 12_000);
  const probe = net.createServer();
  const free = await new Promise<boolean>((resolve) =>
    probe.once("error", () => resolve(false)).listen(port, "127.0.0.1", () => resolve(true)),
  );
  if (!free) return freePort();
  await new Promise((closed) => probe.close(closed));
  return port;
}

async function localProcesses() {
  const { stdout } = await execute(["ps", "-axo", "pid=,ppid=,stat=,command="]);
  return [...stdout.matchAll(/^\s*(\d+)\s+(\d+)\s+(\S)\S*\s+(.*)$/gm)].map(([, pid, parent, state, command]): Process => ({
    pid: Number(pid),
    parent: Number(parent),
    state: state!,
    command: command!,
  }));
}

const JSON_TYPE = "application/json";

const conversion = (html: string, options: Options) => (Object.keys(options).length ? { html, options } : { html });

export function encode(body: unknown) {
  return Buffer.isBuffer(body) ? body : Buffer.from(typeof body === "string" ? body : JSON.stringify(body));
}

export function jsonHeaders(headers: Headers = [], type: string | null = JSON_TYPE): Headers {
  return type === null ? headers : [["Content-Type", type], ...headers];
}

/** Runs the server with configurations it must refuse, many of them in one idle container. */
export class StartAttempts {
  static readonly TIMEOUT = 20;
  readonly #name = `${RUN}-${++started}`;
  #command: string[] = [];

  static async open() {
    const attempts = new StartAttempts();
    if (target.inDocker) {
      const { Entrypoint, Cmd } = JSON.parse(await docker(["inspect", "--format", "{{json .Config}}", target.image!]));
      attempts.#command = [...(Entrypoint ?? []), ...(Cmd ?? [])].filter((part) => part !== "/usr/bin/tini" && part !== "--");
      await docker([
        "run",
        "--detach",
        "--name",
        attempts.#name,
        "--label",
        `${LABEL}=${RUN}`,
        "--init",
        "--entrypoint",
        "sleep",
        target.image!,
        3600,
      ]);
    }
    return attempts;
  }

  /** The exit code and the output; fails if the server keeps running. */
  async run(env: Env): Promise<[code: number, output: string]> {
    if (target.inDocker) {
      const settings = setting({ ReportsServer__Authentication__Mode: "None", ...env, ...target.extraEnv });
      const { code, stdout, stderr } = await execute(
        ["docker", "exec", ...settings, this.#name, "timeout", String(StartAttempts.TIMEOUT), ...this.#command],
        { check: false, timeout: StartAttempts.TIMEOUT + 60 },
      );
      if (code === 124) throw new Error("the server started"); // timeout's own
      return [code, stdout + stderr];
    }
    const server = await Server.start(env, { wait: false });
    try {
      return [await server.waitForExit(StartAttempts.TIMEOUT), await server.logs()];
    } finally {
      await server.stop();
    }
  }

  async close() {
    if (target.inDocker) await docker(["rm", "--force", this.#name], { check: false });
  }
}

// At the very end, because tests that were interrupted may still have been at work.
process.on("exit", () => {
  for (const name of readdirSync(tmpdir())) if (name.startsWith(`${RUN}-`)) rmSync(join(tmpdir(), name), { recursive: true, force: true });
});

/** Removes whatever a run has left behind, and what it was about to start when it was interrupted. */
export async function cleanUp() {
  over = true;
  await Promise.all([...live].map((server) => server.stop()));
  await Promise.all(starting);
  if (!target.inDocker) return;
  const labelled = ["--quiet", "--filter", `label=${LABEL}=${RUN}`];
  // The daemon may still be at work on what an interrupted command asked for.
  await waitFor("the removal of all containers", async () => {
    const left = (await docker(["ps", "--all", ...labelled], { check: false })).split("\n").filter(Boolean);
    if (left.length) await docker(["rm", "--force", "--volumes", ...left], { check: false });
    return left.length === 0;
  });
  for (const kind of ["network", "volume"]) {
    // Not through docker(), which starts nothing any more.
    const { stdout } = await execute(["docker", kind, "ls", ...labelled], { check: false });
    const left = stdout.split("\n").filter(Boolean);
    if (left.length) await execute(["docker", kind, "rm", ...left], { check: false });
  }
}

export { NoResponse, type Response };
