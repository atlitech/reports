/** A fake renderer (or provisioning service) that answers whatever a test tells it to, byte by byte. */

import net from "node:net";
import { type Headers, Stream, TimedOut } from "./http.ts";
import { bindAddress, target } from "./server.ts";
import { Change } from "./tools.ts";

export const PDF = Buffer.from("%PDF-1.4 a small document\n%%EOF\n");
const PROBLEM = "application/problem+json";

type Body = string | Buffer | object;

const bytes = (body: Body) =>
  Buffer.isBuffer(body) ? body : Buffer.from(typeof body === "string" ? body : JSON.stringify(body));

function head(status: string, headers: Headers) {
  const lines = [["Connection", "close"], ...headers].map(([name, value]) => `${name}: ${value}\r\n`);
  return Buffer.from(`HTTP/1.1 ${status}\r\n${lines.join("")}\r\n`);
}

/** A complete response with a length. */
export function reply(status: number, body: Body = "", type: string | null = PROBLEM, headers: Headers = []) {
  const content = bytes(body);
  const typed: Headers = type === null ? [] : [["Content-Type", type]];
  return Buffer.concat([head(`${status} Status`, [["Content-Length", String(content.length)], ...typed, ...headers]), content]);
}

export const problem = (status: number, kind?: string | number, detail?: string) => reply(status, { kind, detail });
export const pdfReply = (body: Body = PDF, headers?: Headers) => reply(200, body, "application/pdf", headers);

/** The head of a PDF's response, with the header that frames its body, or without. */
export const pdfHead = (...framing: Headers[number] | []) =>
  head("200 OK", [["Content-Type", "application/pdf"], ...(framing.length ? [framing] : [])]);
export const CHUNKED = ["Transfer-Encoding", "chunked"] as const;
export const LAST_CHUNK = Buffer.from("0\r\n\r\n");
export const chunk = (data: Buffer | string) =>
  Buffer.concat([Buffer.from(`${data.length.toString(16)}\r\n`), bytes(data), Buffer.from("\r\n")]);
export const pdfInChunks = (...chunks: (Buffer | string)[]) =>
  Buffer.concat([pdfHead(...CHUNKED), ...chunks.map(chunk), LAST_CHUNK]);

export class Request {
  constructor(
    readonly method: string,
    readonly path: string,
    readonly headers: Headers,
    readonly body: Buffer,
  ) {}

  header(name: string) {
    return this.headers.find(([key]) => key.toLowerCase() === name)?.[1] ?? null;
  }
}

/** The connection of one request, for answers that `reply` cannot express. */
export class Peer {
  constructor(readonly stream: Stream) {}

  send(...data: Buffer[]) {
    this.stream.socket.write(Buffer.concat(data));
  }

  /** Whether the caller closes the connection within `seconds`. */
  async closedWithin(seconds: number) {
    try {
      return !(await this.stream.more(seconds));
    } catch (error) {
      if (error instanceof TimedOut) return false;
      throw error;
    }
  }
}

type Handler = (request: Request, peer: Peer) => Buffer | void | Promise<Buffer | void>;
/** Bytes, or what makes them, or nothing. A list gives one answer after another, the last one repeating. */
export type Answer = Buffer | Handler | Buffer[];

/**
 * The connection closes after each answer, and the answers say so, lest a client send its next request into the closing
 * one. Tenants share one listener: `url("acme")` is the renderer whose answer is `on.acme`.
 */
export class FakeRenderer {
  on: Record<string, Answer> = {};
  requests: Request[] = [];
  readonly #change = new Change();
  readonly #listener = net.createServer({ allowHalfOpen: true }, (socket) => void this.#serve(socket));

  static async open() {
    const renderer = new FakeRenderer();
    await new Promise<void>((listening) => renderer.#listener.listen(0, bindAddress(), listening));
    return renderer;
  }

  get port() {
    return (this.#listener.address() as net.AddressInfo).port;
  }

  url(name: string) {
    return `http://${target.host}:${this.port}/${name}`;
  }

  forget() {
    this.on = {};
    this.requests = [];
  }

  to(name: string) {
    return this.requests.filter(({ path }) => path.split("/")[1] === name);
  }

  async waitFor(name: string, count = 1) {
    if (!(await this.#change.until(() => this.to(name).length >= count, 20)))
      throw new Error(`${name} received ${this.to(name).length} requests, not ${count}`);
  }

  close() {
    this.#listener.close();
  }

  async #serve(socket: net.Socket) {
    const stream = new Stream(socket);
    try {
      const request = await read(stream);
      if (!request) return;
      this.requests.push(request);
      let answer = this.on[request.path.split("/")[1]!] ?? pdfReply();
      if (Array.isArray(answer)) answer = answer.length > 1 ? answer.shift()! : answer[0]!;
      this.#change.announce();
      const data = typeof answer === "function" ? await answer(request, new Peer(stream)) : answer;
      await new Promise<void>((sent) => socket.end(data ?? "", () => sent()));
    } catch {
      // The caller is gone.
    } finally {
      // Everything has been handed over, so this is an orderly end.
      socket.destroySoon();
    }
  }
}

async function read(stream: Stream) {
  const [method, path] = (await stream.line())?.split(" ") ?? [];
  const headers = await stream.headers();
  if (!path || !headers) return;
  const header = (wanted: string) => headers.find(([name]) => name.toLowerCase() === wanted)?.[1];
  const body = header("transfer-encoding")?.toLowerCase() === "chunked"
    ? Buffer.concat((await stream.chunked()).chunks) : await stream.take(Number(header("content-length") ?? 0));
  return new Request(method!, path, headers, body);
}
