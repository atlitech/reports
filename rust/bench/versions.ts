/** Which versions of the server to compare, and their images. */

import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { log, Stop } from "./cli.ts";
import { BENCH, COUNTER, execute, inspect, PREFIX, REPOSITORY, RUST, temporaryDirectory, TOOLS } from "./containers.ts";

/** The output of a Git command, or undefined when it fails. */
export function tryGit(repository: string, ...command: string[]): string | undefined {
  const done = Bun.spawnSync(["git", "-C", repository, ...command], { stderr: "ignore" });
  return done.success ? done.stdout.toString().trim() : undefined;
}

export function git(...command: string[]): string {
  const output = tryGit(REPOSITORY, ...command);
  if (output === undefined) throw new Stop(`git ${command.join(" ")} failed.`);
  return output;
}

export const commitOf = (name: string, repository = REPOSITORY) => tryGit(repository, "rev-parse", "--verify", "--quiet", `${name}^{commit}`);

/** Whether the server's sources differ from the commit that is checked out. */
function changed(repository = REPOSITORY): boolean {
  const server = ["rust/crates", "rust/Cargo.toml", "rust/Cargo.lock", "rust/Dockerfile"];
  const tools = [":!rust/crates/fake-browser", ":!rust/crates/overhead-load"];
  return Boolean(tryGit(repository, "status", "--porcelain", "--", ...server, ...tools));
}

/** The newest finished round that `candidate` contains, or where it left main when main has the Rust server. */
export function defaultBase(candidate: string, repository = REPOSITORY): string {
  const commit = commitOf(candidate === "worktree" ? "HEAD" : candidate, repository);
  if (!commit) throw new Stop(`${candidate} is not a Git revision, so name the --base to compare it with.`);
  const tags = tryGit(repository, "tag", "--list", "rust-round-*", "--merged", commit, "--sort=-version:refname")?.split("\n").filter(Boolean) ?? [];
  // A round is compared with the one before, but changes on top of it with the round itself.
  const before = tags.find((tag) => commitOf(tag, repository) !== commit || (candidate === "worktree" && changed(repository)));
  if (before) return before;
  for (const main of ["origin/main", "main"]) {
    const fork = tryGit(repository, "merge-base", commit, main);
    if (fork && tryGit(repository, "cat-file", "-t", `${fork}:rust/Dockerfile`)) return fork;
  }
  // The first round has only itself: a control.
  if (tags[0]) return tags[0];
  throw new Stop(`${candidate} contains no rust-round-* tag, and main has no Rust server. Name a --base.`);
}

/** The commit by its distance from the last round; undefined for one that this checkout does not have. */
export const describe = (commit: string) => tryGit(REPOSITORY, "describe", "--tags", "--always", "--match", "rust-round-*", commit);

/** Whether the base has a commit. One that is not in this history any more is as old as all that. */
export function contains(base: string | null, commit: string, repository = REPOSITORY): boolean {
  return base !== null && Bun.spawnSync(["git", "-C", repository, "merge-base", "--is-ancestor", commit, base], { stderr: "ignore" }).exitCode !== 1;
}

/** The files of a commit, in a directory of their own. */
export async function checkout(commit: string): Promise<Disposable & { path: string }> {
  const directory = temporaryDirectory();
  await execute(["bash", "-o", "pipefail", "-c", 'git -C "$1" archive "$2" | tar -x -C "$3"', "-", REPOSITORY, commit, directory.path]);
  if (!existsSync(join(directory.path, "rust/Dockerfile"))) throw new Stop(`${commit.slice(0, 12)} has no Rust server.`);
  return directory;
}

/** Builds always: Docker knows better than any hash of ours whether something it copies has changed. */
export async function build(tag: string, context: string, file = join(context, "rust/Dockerfile"), target?: string, ...more: string[]): Promise<string> {
  const started = performance.now();
  // Attestations would make the same sources a new image each time.
  await execute(["docker", "build", "--quiet", "--provenance=false", "--file", file, "--tag", tag, ...(target ? ["--target", target] : []), ...more, context], { seconds: 3600 });
  const seconds = (performance.now() - started) / 1000;
  if (seconds > 20) log(`Built ${tag} in ${seconds.toFixed(0)} s`);
  return inspect("image", tag, ".Id");
}

/** Builds the tools when there is no image of their present sources. */
export async function buildTools(counts: boolean): Promise<void> {
  const files = [...new Bun.Glob("{Cargo.*,bench/Dockerfile.tools,crates/{fake-browser,overhead-load}/{Cargo.toml,src/**}}").scanSync(RUST)].sort();
  const hash = new Bun.CryptoHasher("sha256");
  for (const file of files) hash.update(`${file}\0`).update(readFileSync(join(RUST, file)));
  const sources = `sources=${hash.digest("hex")}`;
  const built = Bun.spawnSync(["docker", "image", "ls", "--quiet", "--filter", `reference=${TOOLS}`, "--filter", `label=${sources}`]);
  if (!built.stdout.length) await build(TOOLS, RUST, join(BENCH, "Dockerfile.tools"), undefined, "--label", sources);
  if (counts) await build(COUNTER, join(BENCH, "counts"), join(BENCH, "counts/Dockerfile"), "counts");
}

/** The last release that was the .NET server. */
const DOTNET = "ghcr.io/atlitech/reports-server:0.26.2";

/** What is measured: an image, and the revision it was built from when that is known and clean. */
export type Version = { image: string; revision: string | null; title: string };

/** Builds the version with a name: `worktree`, `dotnet`, a Git revision, or an image, which is only looked up. */
export async function version(name: string): Promise<Version> {
  if (name === "dotnet") {
    await execute(["docker", "pull", "--quiet", DOTNET], { seconds: 600 });
    return { image: await inspect("image", DOTNET, ".Id"), revision: null, title: "the .NET server, 0.26.2" };
  }
  if (name === "worktree") {
    const image = await build(`${PREFIX}:worktree`, REPOSITORY);
    const head = git("rev-parse", "HEAD"), dirty = changed();
    return { image, revision: dirty ? null : head, title: `${describe(head)}${dirty ? " with changes" : ""}` };
  }
  const commit = commitOf(name);
  if (commit) {
    using tree = await checkout(commit);
    return { image: await build(`${PREFIX}:${commit.slice(0, 12)}`, tree.path), revision: commit, title: describe(commit) ?? name };
  }
  const found = Bun.spawnSync(["docker", "image", "inspect", name], { stderr: "ignore" });
  if (!found.success) throw new Stop(`${name} is neither a Git revision nor an image.`);
  const [image] = JSON.parse(found.stdout.toString());
  // The workflow builds the images by itself and says from what.
  const revision: string | null = image.Config.Labels?.["org.opencontainers.image.revision"] ?? null;
  return { image: image.Id, revision, title: (revision && describe(revision)) || name };
}
