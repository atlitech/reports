import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { commitOf, contains, defaultBase } from "./versions.ts";

/** A repository for each test. */
let path: string;
const IDENTITY = ["user.name=t", "user.email=t@example.com", "commit.gpgsign=false", "tag.gpgsign=false"].flatMap((setting) => ["-c", setting]);

function git(...command: string[]) {
  const { success, stderr } = Bun.spawnSync(["git", "-C", path, ...IDENTITY, ...command]);
  if (!success) throw new Error(stderr.toString());
}

function write(name: string, content: string) {
  mkdirSync(dirname(join(path, name)), { recursive: true });
  writeFileSync(join(path, name), content);
}

function commit(name: string, tag?: string) {
  write(name, `${name} ${tag}`);
  git("add", ".");
  git("commit", "--quiet", "--message", name);
  if (tag) git("tag", tag);
}

const base = (candidate = "worktree") => defaultBase(candidate, path);

beforeEach(() => {
  path = mkdtempSync(join(tmpdir(), "rustexp-compare-test-"));
  git("init", "--quiet", "--initial-branch=main");
  commit("README");
  git("switch", "--quiet", "--create", "work");
});
afterEach(() => rmSync(path, { recursive: true }));

test("the base is the newest round by number", () => {
  for (const number of [1, 2, 10]) commit("rust/crates/a.rs", `rust-round-${number}`);
  commit("rust/crates/b.rs");
  expect(base()).toBe("rust-round-10");
});

test("a round itself is compared with the one before", () => {
  commit("rust/crates/a.rs", "rust-round-1");
  expect(base()).toBe("rust-round-1"); // There is none before the first.
  commit("rust/crates/b.rs", "rust-round-2");
  expect(base()).toBe("rust-round-1");
  expect(base("rust-round-2")).toBe("rust-round-1");
  write("rust/crates/b.rs", "changed");
  expect(base()).toBe("rust-round-2");
});

test("a round on another branch does not count", () => {
  commit("rust/crates/a.rs", "rust-round-1");
  git("switch", "--quiet", "--create", "other");
  commit("rust/crates/b.rs", "rust-round-2");
  git("switch", "--quiet", "work");
  commit("rust/crates/c.rs");
  expect(base()).toBe("rust-round-1");
});

test("a base has what was committed before it", () => {
  commit("rust/crates/a.rs", "rust-round-1");
  commit("rust/crates/b.rs", "rust-round-2");
  expect(contains("rust-round-2", "rust-round-1", path)).toBe(true);
  expect(contains("rust-round-1", "rust-round-1", path)).toBe(true);
  expect(contains("rust-round-1", "rust-round-2", path)).toBe(false);
  expect(contains(null, "rust-round-1", path)).toBe(false);
  expect(contains("rust-round-1", "0123456789ab", path)).toBe(true); // rebased away
});

test("without rounds the base is where main was left", () => {
  expect(() => base()).toThrow("main has no Rust server");
  git("switch", "--quiet", "main");
  commit("rust/Dockerfile");
  const fork = commitOf("HEAD", path)!;
  git("switch", "--quiet", "--create", "later");
  commit("rust/crates/a.rs");
  expect(base()).toBe(fork);
  expect(() => base("some:image")).toThrow("not a Git revision");
});
