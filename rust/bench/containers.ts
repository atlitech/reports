/** Docker, the machine it runs on, and the servers and clients that are measured in it. */

import { closeSync, mkdtempSync, openSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { cpus, tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { defer, log, Stop } from "./cli.ts";

export const BENCH = import.meta.dir;
export const RUST = dirname(BENCH);
export const REPOSITORY = dirname(RUST);
export const WORK = join(BENCH, "work");
export const SECCOMP = join(REPOSITORY, "deploy/seccomp/chromium.json");

/** All containers and images of these tools have this prefix. */
export const PREFIX = "rustexp-compare";
export const TOOLS = `${PREFIX}:tools`;
export const COUNTER = `${PREFIX}:counts`;

/** A command that ended with an error, with the last of what it said. */
export class CommandFailed extends Stop {}

/** The output of a command. */
export async function execute(command: (string | number)[], { seconds = 600, stdin }: { seconds?: number; stdin?: string } = {}): Promise<string> {
  const child = Bun.spawn(command.map(String), { stdin: stdin === undefined ? "ignore" : Buffer.from(stdin), stdout: "pipe", stderr: "pipe", timeout: seconds * 1000 });
  const [output, errors] = await Promise.all([child.stdout.text(), child.stderr.text(), child.exited]);
  if (child.exitCode !== 0) {
    const end = child.exitCode === null ? `ended by ${child.signalCode}; it may take ${seconds} s` : `exit code ${child.exitCode}`;
    throw new CommandFailed(`${command.join(" ").slice(0, 300)}\n${end}\n${output.slice(-1500)}${errors.slice(-4000)}`);
  }
  return output;
}

export const docker = (...command: (string | number)[]) => execute(["docker", ...command]);

export async function inspect<T>(kind: "image" | "container", name: string, field: string): Promise<T> {
  return JSON.parse(await docker(kind, "inspect", "--format", `{{json ${field}}}`, name));
}

export const dockerCpus = async () => Number(await docker("info", "--format", "{{.NCPU}}"));

export function remove(...names: string[]): void {
  Bun.spawnSync(["docker", "rm", "--force", "--volumes", ...names], { stdout: "ignore", stderr: "ignore" });
}

/** Removes containers of an earlier run now, and those of this one at the end of the block. */
export function containers(...names: string[]): Disposable {
  remove(...names);
  return defer(() => remove(...names));
}

export function temporaryDirectory(): Disposable & { path: string } {
  const path = mkdtempSync(join(tmpdir(), `${PREFIX}-`));
  return { path, ...defer(() => rmSync(path, { recursive: true, force: true })) };
}

/** Copies a directory out of an image. */
export async function copyOut(image: string, source: string, target: string): Promise<void> {
  const container = (await docker("create", image)).trim();
  try {
    await docker("cp", "--quiet", `${container}:${source}/.`, target);
  } finally {
    remove(container);
  }
}

/** Which processor this is. Cloud machines of one kind have different ones. */
export async function cpuModel(): Promise<string> {
  if (process.platform === "darwin") return cpus()[0]?.model ?? "unknown processor";
  try {
    const fields = await execute(["lscpu"]);
    const field = (name: string) => fields.match(new RegExp(`^${name}:\\s*(.+)$`, "m"))?.[1] ?? "";
    return `${field("Vendor ID")} ${field("Model name") || "?"}`.trim();
  } catch {
    return "unknown processor";
  }
}

// --- Servers under load ---------------------------------------------------------------------------

/** Lines of a process's output as they come. */
async function* lines(output: ReadableStream<Uint8Array>): AsyncGenerator<string> {
  const decoder = new TextDecoder();
  let rest = "";
  for await (const chunk of output) {
    const parts = (rest + decoder.decode(chunk, { stream: true })).split("\n");
    rest = parts.pop() ?? "";
    yield* parts;
  }
  if (rest) yield rest;
}

/**
 * Starts overhead-load where it can lend its network to servers that do not exist yet, and read their counters.
 * `next` is its next line of output; it throws when there is none, with the last words of it and the servers.
 */
export function startLoad(name: string, body: string, servers: string[], ...command: (string | number)[]) {
  const child = Bun.spawn(
    ["docker", "run", "--rm", "--name", name, "--network", "none", "--pid", "host", "--cap-add", "SYS_PTRACE",
      "--volume", `${dirname(body)}:/bodies:ro`, TOOLS, String(command[0]), "--body", `/bodies/${basename(body)}`, ...command.slice(1).map(String)],
    { stdout: "pipe", stderr: "pipe", timeout: 600_000 },
  );
  const errors = child.stderr.text();
  const output = lines(child.stdout);
  return {
    async next<T>(): Promise<T> {
      const line = await output.next();
      if (!line.done) return JSON.parse(line.value) as T;
      const logs = servers.map((server) => Bun.spawnSync(["docker", "logs", "--tail", "20", server]));
      throw new CommandFailed(`${(await errors).slice(-1000)}\n${logs.map((one) => `${one.stdout}${one.stderr}`).join("")}`);
    },
  };
}

export type Pod = { cpus: string; memory: string };

/** A server in the network of the container `beside`, as small as `pod`. */
export async function startServer(name: string, beside: string, image: string, pod: Pod, ...more: string[]): Promise<void> {
  await docker(
    "run", "--detach", "--name", name, "--network", `container:${beside}`, "--security-opt", `seccomp=${SECCOMP}`,
    "--cpus", pod.cpus, "--memory", pod.memory, "--memory-swap", pod.memory, "--env", "ReportsServer__Authentication__Mode=None", ...more, image,
  );
}

/** Twice the clients that a pod serves at once. */
export const clients = (cpus: string) => (Number(cpus) > 1 ? 4 : 2);

// --- The machine ----------------------------------------------------------------------------------

/** Waits for its turn: two timed runs at once would measure each other, whichever checkout they are from. */
export async function exclusive(): Promise<Disposable> {
  const { dlopen } = await import("bun:ffi");
  const { symbols } = dlopen(process.platform === "darwin" ? "libSystem.dylib" : "libc.so.6", { flock: { args: ["int", "int"], returns: "int" } });
  const file = openSync(join(tmpdir(), "rustexp-bench.lock"), "w");
  const EXCLUSIVE = 2, NOT_BLOCKING = 4;
  for (let waited = false; symbols.flock(file, EXCLUSIVE | NOT_BLOCKING) !== 0; waited = true) {
    if (!waited) log("Waiting for another measurement on this machine to finish");
    await Bun.sleep(500);
  }
  return defer(() => closeSync(file));
}

/**
 * Keeps a Mac's cores at one speed while something is timed.
 *
 * macOS puts a virtual CPU that is mostly idle on a slow core at a low clock, so a pod with half a CPU seems to need up
 * to four times the CPU for a PDF, and not each time. Six loops keep the virtual CPUs busy. They have the lowest weight
 * and priority there are, so they get only time that nothing else wants.
 */
export async function steadyCores(): Promise<Disposable> {
  if (process.platform !== "darwin") return defer(() => {});
  const name = `${PREFIX}-spinners`;
  const spinners = containers(name);
  const loops = Math.max(1, Math.min(6, (await dockerCpus()) - 4));
  // They end by themselves should this process be killed.
  const script = `for loop in $(seq ${loops}); do nice -n 19 /tools/overhead-load burn --seconds 7200 & done; wait`;
  await docker("run", "--detach", "--rm", "--name", name, "--network", "none", "--cpu-shares", "2", "--entrypoint", "sh", TOOLS, "-c", script);
  return spinners;
}

/** How much longer a CPU takes for the same work when it is mostly idle. */
export async function slowdown(): Promise<number> {
  return JSON.parse(await docker("run", "--rm", "--network", "none", "--cpus", "0.5", TOOLS, "speed", "--seconds", "3")).slowdown;
}

// --- The size of images ---------------------------------------------------------------------------

/** The digests of the image's layers, uncompressed. */
export async function layers(image: string): Promise<string[]> {
  return (await inspect<string[]>("image", image, ".RootFS.Layers")).map((layer) => layer.replace("sha256:", ""));
}

/** The sizes of the layers `wanted`, by digest: as a tar, and compressed as a registry would store it. */
export async function layerSizes(image: string, wanted: Set<string>): Promise<Record<string, [number, number]>> {
  const found: Record<string, [number, number]> = {};
  using directory = temporaryDirectory();
  await execute(["bash", "-o", "pipefail", "-c", 'docker save "$1" | tar -x -C "$2"', "-", image, directory.path]);
  const blobs = join(directory.path, "blobs/sha256");
  await Promise.all(readdirSync(blobs).map(async (name) => {
    let [path, digest] = [join(blobs, name), name];
    if (!wanted.has(digest)) {
      // Docker with containerd's store saves layers as they were pulled, compressed and named after that.
      const head = readFileSync(path).subarray(0, 2);
      if (head[0] !== 0x1f || head[1] !== 0x8b) return;
      await execute(["sh", "-c", 'gzip -dc <"$1" >"$1.tar"', "-", path]);
      path = `${path}.tar`;
      digest = new Bun.CryptoHasher("sha256").update(readFileSync(path)).digest("hex");
      if (!wanted.has(digest)) return;
    }
    // Not Bun's own gzip, which compresses 4 to 6% differently: these sizes are followed over time.
    found[digest] = [Bun.file(path).size, Number(await execute(["sh", "-c", 'gzip -6 -n <"$1" | wc -c', "-", path]))];
  }));
  const missing = [...wanted].filter((digest) => !found[digest]);
  if (missing.length) throw new CommandFailed(`docker save ${image} did not hold the layers ${missing.join(", ")}`);
  return found;
}
