/** Assertions whose failures can be read without the source. `context` is more to print with one. */

import { deepStrictEqual } from "node:assert";

type Context = { toString(): string };

export class Failure extends Error {}

function fail(message: string, context?: Context): never {
  throw new Failure(context === undefined ? message : `${message}\n${context}`);
}

export function equal(actual: unknown, expected: unknown, context?: Context) {
  try {
    deepStrictEqual(actual, expected);
  } catch (error) {
    fail((error as Error).message, context);
  }
}

export function differs(actual: unknown, other: unknown, context?: Context) {
  if (Bun.deepEquals(actual, other, true)) fail(`expected something other than ${Bun.inspect(other)}`, context);
}

export function ok(value: unknown, context: Context = "expected something true"): asserts value {
  if (!value) fail(String(context));
}

export function matches(text: string | null | undefined, pattern: RegExp, context?: Context) {
  if (!pattern.test(text ?? "")) fail(`${JSON.stringify(text)} does not match ${pattern}`, context);
}

type Collection<T> = string | readonly T[] | ReadonlySet<T>;

function has<T>(all: Collection<T>, item: T) {
  return typeof all === "string"
    ? all.includes(item as string)
    : all instanceof Set
      ? all.has(item)
      : (all as readonly T[]).includes(item);
}

export function includes<T>(all: Collection<T>, item: T, context?: Context) {
  if (!has(all, item)) fail(`${Bun.inspect(all)} does not include ${Bun.inspect(item)}`, context);
}

export function excludes<T>(all: Collection<T>, item: T, context?: Context) {
  if (has(all, item)) fail(`${Bun.inspect(all)} includes ${Bun.inspect(item)}`, context);
}

const compare =
  (holds: (actual: number, limit: number) => boolean, words: string) => (actual: number, limit: number, context?: Context) => {
    if (!holds(actual, limit)) fail(`${actual} is not ${words} ${limit}`, context);
  };

export const above = compare((actual, limit) => actual > limit, "above");
export const below = compare((actual, limit) => actual < limit, "below");
export const atLeast = compare((actual, limit) => actual >= limit, "at least");
export const atMost = compare((actual, limit) => actual <= limit, "at most");

export function near(actual: number, expected: number, tolerance: number) {
  if (!(Math.abs(actual - expected) <= tolerance)) fail(`${actual} is not within ${tolerance} of ${expected}`);
}

export async function throws(
  kind: new (...args: never[]) => Error,
  action: () => Promise<unknown>,
  context: Context = `expected ${kind.name}`,
) {
  try {
    await action();
  } catch (error) {
    if (error instanceof kind) return;
    throw error;
  }
  fail(String(context));
}
