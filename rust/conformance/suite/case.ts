/** The base class of the tests, and what they share. */

import { createHash } from "node:crypto";
import { equal, matches, ok } from "./assert.ts";
import { Gate } from "./gate.ts";
import type { Connection, Headers, Response } from "./http.ts";
import { type Env, type Options, Server, type Start, target } from "./server.ts";
import { parallel } from "./tools.ts";

export const TRACE_ID = /^00-[0-9a-f]{32}-[0-9a-f]{16}-[0-9a-f]{2}$/;
const RFC9110 = "https://tools.ietf.org/html/rfc9110#section-";
const TYPES: Record<number, string | undefined> = {
  400: `${RFC9110}15.5.1`,
  401: `${RFC9110}15.5.2`,
  403: `${RFC9110}15.5.4`,
  404: `${RFC9110}15.5.5`,
  405: `${RFC9110}15.5.6`,
  408: `${RFC9110}15.5.9`,
  409: `${RFC9110}15.5.10`,
  413: `${RFC9110}15.5.14`,
  415: `${RFC9110}15.5.16`,
  422: "https://tools.ietf.org/html/rfc4918#section-11.2",
  429: undefined, // the one status whose problem has no type
  500: `${RFC9110}15.6.1`,
  503: `${RFC9110}15.6.4`,
  504: `${RFC9110}15.6.5`,
};
export const NOT_A_REQUEST =
  "The request body is not a conversion request. Send a JSON object with an html string and, optionally, options.";
export const INVALID = "The conversion request is invalid.";
export const FAILED = "The document could not be converted.";
export const NO_SIGNAL = "The document did not signal that it was ready.";
export const DENIED = "The document violates the rendering policy.";
export const BUSY = "The server is busy. Try again later.";
export const UNAVAILABLE = "The browser that renders documents is unavailable.";
export const LATE = "The conversion did not finish in time.";

/**
 * What to expect where the two servers differ on purpose: the value for the one under test. `because` is for the
 * reader. DIFFERENCES.md lists what the Rust server does differently.
 */
export function either<R, D = R>(expected: { rust: R; dotnet: D; because: string }): R | D {
  return expected[target.server];
}

export const REFUSAL_CLOSES = either({
  rust: "close",
  dotnet: null,
  because: "A client that keeps its connection to a busy server never tries a new one.",
});

type Marks = { only?: "rust" | "dotnet"; deviation?: string };

/** What a decorator has said of a test or of a class of them. */
export const marks = new WeakMap<object, Marks>();

function mark(note: Marks) {
  return (test: object, _: ClassDecoratorContext | ClassMethodDecoratorContext) => {
    marks.set(test, { ...marks.get(test), ...note });
  };
}

/** Marks a test, or a class of them, for what the other server does not have or do at all. */
export const only = (server: "rust" | "dotnet", _because: string) => mark({ only: server });

/**
 * Marks a test of something both servers do although the .NET server's documentation says otherwise. `note` names the
 * entry in NOTES.md, and the runner prints it with a failure.
 */
export const deviates = (note: string) => mark({ deviation: note });

export class Skipped extends Error {}

export type Document = readonly [html: string, options?: Options];

/** Tests that share one server, started with `env`, or that start their own when it is null. */
export abstract class Case {
  env: Env | null = null;
  /** Roughly how many seconds the class takes; the longest start first. */
  cost = 5;
  server!: Server;
  /** Undone in reverse order: at first after the class, then after each test. The runner replaces it. */
  cleanups: (() => unknown)[] = [];
  /** The failures within the current test that did not end it. */
  failures: { label: string; error: unknown }[] = [];

  /** Before the first test. */
  async setUp() {
    if (this.env) this.server = await this.serve(this.env);
  }

  /** Before each test. */
  beforeEach(): void | Promise<void> {}

  cleanup(undo: () => unknown) {
    this.cleanups.push(undo);
  }

  /** Runs a part of a test whose failure does not keep the rest from running. */
  async part(label: unknown, body: () => unknown) {
    try {
      await body();
    } catch (error) {
      this.failures.push({ label: typeof label === "string" ? label : Bun.inspect(label, { compact: true }), error });
    }
  }

  /** The same for each entry of a table. */
  async each<const T>(table: Record<string, T>, body: (entry: T, label: string) => unknown) {
    for (const [label, entry] of Object.entries(table)) await this.part(label, () => body(entry, label));
  }

  /** For tests that read /proc, limit resources, or need a network of their own. */
  needsDocker() {
    if (!target.inDocker) throw new Skipped("needs --image");
  }

  async serve(env?: Env, options?: Start) {
    const server = await Server.start(env, options);
    this.cleanup(() => server.stop());
    return server;
  }

  openGate() {
    const gate = new Gate();
    this.cleanup(() => gate.close());
    return gate;
  }

  /** Starts a conversion whose connection closes with the test. */
  start(server: Server, html: string, options?: Options, headers?: Headers) {
    return this.closing(server.begin(html, options, headers));
  }

  closing(connection: Connection) {
    this.cleanup(() => connection.close());
    return connection;
  }

  /** Converts the documents a few at a time, as many as a caller may by default; the responses in the same order. */
  convertMany(documents: readonly Document[], server = this.server) {
    return parallel(4, documents, ([html, options]) => server.convert(html, options));
  }

  /** The same by label. */
  async convertAll(documents: Record<string, Document>) {
    const responses = await this.convertMany(Object.values(documents));
    return Object.fromEntries(Object.keys(documents).map((label, n) => [label, responses[n]!]));
  }
}

type More = {
  /** Where the parser's messages say they are from; without it, there must be none. */
  errors?: string[];
  retryAfter?: number;
};

/**
 * The response is exactly this problem; only the trace ID and parser messages may vary. `detail` is the exact text or
 * a pattern; without it, there must be none.
 */
export function assertProblem(
  response: Response,
  status: number,
  kind: string,
  title: string,
  detail?: string | RegExp,
  { errors, retryAfter }: More = {},
) {
  equal([response.status, response.mediaType], [status, "application/problem+json"], response);
  ok(response.complete, response);
  const { traceId, errors: messages, ...problem } = response.json();
  matches(traceId, TRACE_ID, response);
  if (detail instanceof RegExp) {
    matches(problem.detail, detail);
    detail = problem.detail as string;
  }
  equal(messages && Object.keys(messages).sort(), errors?.toSorted(), response);
  for (const list of Object.values<unknown>(messages ?? {}))
    ok(Array.isArray(list) && list.length && list.every((message) => message && typeof message === "string"), response);
  const type = TYPES[status];
  equal(problem, { title, status, kind, ...(type && { type }), ...(detail !== undefined && { detail }) });
  equal(response.header("retry-after"), retryAfter === undefined ? null : String(retryAfter));
  if (status === 429 || status === 503) equal(response.header("connection"), REFUSAL_CLOSES, response);
}

export function assertInvalid(response: Response, detail: string | RegExp) {
  assertProblem(response, 400, "InvalidRequest", INVALID, detail);
}

export function assertConverted(response: Response) {
  equal([response.status, response.mediaType], [200, "application/pdf"], response);
  ok(response.complete, "the PDF was cut short");
}

export function assertUnauthorized(response: Response, challenge: string) {
  assertProblem(response, 401, "Unauthorized", "Unauthorized", "Valid conversion service credentials are required.");
  equal(response.header("www-authenticate"), challenge);
}

export function assertForbidden(response: Response, detail = "The caller is not authorized for this operation.") {
  assertProblem(response, 403, "Forbidden", "Forbidden", detail);
  equal(response.header("www-authenticate"), null);
}

export const KEY_HEADER = "X-Reports-Api-Key";
export const CONVERT = "reports.convert",
  DIAGNOSTICS = "reports.diagnostics",
  TENANTS = "reports.tenants";

const sha256 = (text: string, encoding: "hex" | "base64") => createHash("sha256").update(text).digest(encoding);

export const credential = (id: string) => `${id}.${sha256(id, "hex")}`;

/** The request header that presents the key `id`. */
export const key = (id: string): Headers => [[KEY_HEADER, credential(id)]];

export const keyHash = (id: string) => sha256(credential(id), "base64");

/** The settings for API keys. */
export function apiKeys(...keys: [id: string, caller: string, permissions: string[], more?: Env][]): Env {
  const env: Env = { ReportsServer__Authentication__Mode: "ApiKey" };
  for (const [index, [id, caller, permissions, more]] of keys.entries()) {
    const settings = { Id: id, Hash: keyHash(id), CallerId: caller, ...more };
    for (const [name, value] of [
      ...Object.entries(settings),
      ...permissions.map((permission, n) => [`Permissions__${n}`, permission] as const),
    ])
      env[`ReportsServer__Authentication__ApiKeys__${index}__${name}`] = value;
  }
  return env;
}
