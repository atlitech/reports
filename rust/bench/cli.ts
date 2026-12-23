/** What every command here does the same way: options, errors, and tidying up. */

import { parseArgs, type ParseArgsConfig } from "node:util";

/** Ends the command with a message instead of a stack trace. */
export class Stop extends Error {
  constructor(message: string, readonly code = 1) {
    super(message);
  }
}

type Options = NonNullable<ParseArgsConfig["options"]>;

/** The command's options. Prints the usage and ends for `--help`. */
export function options<const T extends Options>(usage: string, known: T, positionals = false) {
  try {
    const { values, positionals: rest } = parseArgs({ options: { ...known, help: { type: "boolean" } } as T, allowPositionals: positionals });
    if ("help" in values && values.help) {
      console.log(usage.trim());
      process.exit(0);
    }
    return { ...values, rest };
  } catch (error) {
    throw new Stop(`${(error as Error).message}\nSee --help.`, 2);
  }
}

export function number(name: string, text: string, whole = false): number {
  const value = Number(text);
  if (!(value > 0) || (whole && !Number.isInteger(value))) throw new Stop(`--${name} ${text} is not a ${whole ? "whole " : ""}number above 0.`, 2);
  return value;
}

/** Checks the parts of a comma-separated list. */
export function choose<T extends string>(what: string, list: string, known: readonly T[], code = 1): T[] {
  const parts = list.split(",");
  const unknown = parts.filter((part) => !known.includes(part as T));
  if (unknown.length) throw new Stop(`Unknown ${what} ${unknown.join(", ")}. Known: ${known.join(", ")}`, code);
  return parts as T[];
}

const open = new Set<() => void>();

/** Runs `release` at the end of the block that has this as a `using`, or when the command is interrupted. */
export function defer(release: () => void): Disposable {
  open.add(release);
  return {
    [Symbol.dispose]() {
      if (open.delete(release)) release();
    },
  };
}

/** Runs a command. It returns its exit code, or nothing for 0. */
export async function run(main: () => Promise<number | void>): Promise<never> {
  process.on("SIGINT", () => {
    for (const release of [...open].reverse()) release();
    process.exit(130);
  });
  try {
    process.exit((await main()) ?? 0);
  } catch (error) {
    if (!(error instanceof Stop)) throw error;
    console.error(error.message);
    process.exit(error.code);
  }
}

export const log = (line: string) => console.error(line);

/** The local time as `20261223-120000`. */
export const stamp = () => new Date().toLocaleString("sv").replace(/[-:]/g, "").replace(" ", "-");
