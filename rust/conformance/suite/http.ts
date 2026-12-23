/**
 * A small HTTP/1.1 client over raw sockets.
 *
 * It shows what an ordinary client hides: whether a chunked body ended with its last chunk, how the body was cut
 * into chunks, repeated headers, and interim responses. It also sends what an ordinary client refuses to: partial
 * bodies, wrong lengths, and aborted connections.
 */

import net from "node:net";

export type Address = { host: string; port: number };
export type Headers = readonly (readonly [name: string, value: string])[];

const END = Buffer.from("\r\n");

/** The connection failed, or ended before a complete response head. */
export class NoResponse extends Error {}
export class TimedOut extends Error {}

export class Response {
  body = Buffer.alloc(0);
  /** The body ended as its framing promised. */
  complete = true;
  /** The sizes of the chunks, when there are any. */
  chunks: number[] = [];

  constructor(
    readonly status: number,
    readonly headers: Headers,
  ) {}

  header(name: string): string | null {
    const values = this.headers.filter(([key]) => key.toLowerCase() === name).map(([, value]) => value);
    if (values.length > 1) throw new Error(`${name} was sent ${values.length} times: ${values}`);
    return values[0] ?? null;
  }

  get mediaType() {
    return this.header("content-type")?.split(";")[0]!.trim().toLowerCase() ?? null;
  }

  json() {
    return JSON.parse(this.body.toString());
  }

  toString() {
    const headers = this.headers.map(([name, value]) => `${name}: ${value}`).join("; ");
    return `HTTP ${this.status} [${headers}] complete=${this.complete} ${JSON.stringify(this.body.toString("latin1", 0, 600))}`;
  }
}

/** Reads a socket only as far as somebody asks: the rest stays in the buffers on the way, and the sender waits. */
export class Stream {
  #arrived: Buffer[] = [];
  #size = 0;
  #ended = false;
  #wake = () => {};
  failure?: NodeJS.ErrnoException;

  constructor(
    readonly socket: net.Socket,
    public timeout = 60,
  ) {
    const end = () => {
      this.#ended = true;
      this.#wake();
    };
    socket.on("data", (data: Buffer) => {
      socket.pause();
      this.#arrived.push(data);
      this.#size += data.length;
      this.#wake();
    });
    socket.on("end", end).on("close", end);
    socket.on("error", (error) => {
      this.failure = error;
      end();
    });
    socket.pause();
  }

  /** Waits for more data; false when the connection has ended, orderly or not. */
  async more(timeout = this.timeout) {
    if (this.#ended) return false;
    const size = this.#size;
    const { promise, resolve } = Promise.withResolvers<void>();
    const timer = setTimeout(resolve, timeout * 1000);
    this.#wake = resolve;
    this.socket.resume();
    await promise;
    clearTimeout(timer);
    if (this.#size > size) return true;
    if (this.#ended) return false;
    this.socket.pause();
    throw new TimedOut(`nothing arrived within ${timeout} s`);
  }

  /** What has arrived and nobody has read. */
  arrived() {
    const all = Buffer.concat(this.#arrived);
    this.#arrived = [];
    this.#size = 0;
    return all;
  }

  /** The next bytes: `count`, or as many as there are before the end. */
  async take(count: number) {
    while (this.#size < count && (await this.more()));
    const all = this.arrived();
    if (all.length > count) this.#arrived = [all.subarray(count)];
    this.#size = Math.max(0, all.length - count);
    return all.subarray(0, count);
  }

  /** The next line without its end, or null when the connection ends before that. */
  async line() {
    for (;;) {
      const all = Buffer.concat(this.#arrived);
      const end = all.indexOf(END);
      if (end >= 0) return (await this.take(end + 2)).toString("latin1", 0, end);
      this.#arrived = [all];
      if (!(await this.more())) return null;
    }
  }

  /** The header lines up to the empty one, or null when the connection ends before that. */
  async headers() {
    const headers: [string, string][] = [];
    for (let line; (line = await this.line()) !== "";) {
      if (line === null) return null;
      const colon = line.indexOf(":");
      headers.push([line.slice(0, colon), line.slice(colon + 1).trim()]);
    }
    return headers;
  }

  /** A chunked body, and whether it came to its last chunk. */
  async chunked() {
    const chunks: Buffer[] = [];
    for (;;) {
      const size = parseInt((await this.line()) ?? "", 16);
      if (Number.isNaN(size)) return { chunks, complete: false };
      const data = await this.take(size + 2);
      if (size > 0 && data.length > 0) chunks.push(data.subarray(0, size));
      if (data.length < size + 2) return { chunks, complete: false };
      if (!data.subarray(size).equals(END)) throw new Error("a chunk does not end with CRLF");
      if (size === 0) return { chunks, complete: true };
    }
  }

  async rest() {
    while (await this.more());
    return this.arrived();
  }
}

export class Connection extends Stream {
  interim: Response[] = [];

  /** Sending never waits, and a connection that fails says so when it is read. */
  constructor(
    readonly address: Address,
    timeout = 60,
  ) {
    // Half open: a server that has finished sending does not end what the test still sends.
    super(net.connect({ ...address, allowHalfOpen: true, noDelay: true }), timeout);
  }

  close() {
    this.socket.destroy();
  }

  /** Closes with a reset instead of an orderly shutdown. */
  abort() {
    this.socket.resetAndDestroy();
  }

  send(data: string | Buffer) {
    if (this.socket.writable) this.socket.write(data);
  }

  sendHead(method: string, path: string, headers: Headers = []) {
    const host: Headers = headers.some(([name]) => name.toLowerCase() === "host")
      ? []
      : [["Host", `${this.address.host}:${this.address.port}`]];
    const lines = [...host, ...headers].map(([name, value]) => `${name}: ${value}\r\n`);
    this.send(Buffer.from(`${method} ${path} HTTP/1.1\r\n${lines.join("")}\r\n`, "latin1"));
  }

  sendRequest(method: string, path: string, headers: Headers = [], body?: Buffer) {
    const framed = headers.some(([name]) => /^(content-length|transfer-encoding)$/i.test(name));
    this.sendHead(method, path, body && !framed ? [...headers, ["Content-Length", String(body.length)]] : headers);
    if (body?.length) this.send(body);
  }

  sendChunk(data: Buffer) {
    this.send(Buffer.concat([Buffer.from(data.length.toString(16)), END, data, END]));
  }

  endChunks() {
    this.send("0\r\n\r\n");
  }

  /** The response head. Interim (1xx) responses are collected in `interim`. */
  async readHead(): Promise<Response> {
    const line = await this.line();
    if (line === null) throw new NoResponse(`the connection ended without a response (${this.failure?.code ?? "orderly"})`);
    const [version, status] = line.split(" ");
    if (!version!.startsWith("HTTP/1.")) throw new NoResponse(`not an HTTP/1.x status line: ${line}`);
    const headers = await this.headers();
    if (!headers) throw new NoResponse("the connection ended inside the response head");
    const response = new Response(Number(status), headers);
    if (response.status >= 200) return response;
    this.interim.push(response);
    return this.readHead();
  }

  async readBody(response: Response, head = false) {
    const length = response.header("content-length");
    if (head || response.status === 204 || response.status === 304) return response;
    if (response.header("transfer-encoding")?.toLowerCase() === "chunked") {
      const { chunks, complete } = await this.chunked();
      response.body = Buffer.concat(chunks);
      response.chunks = chunks.map((chunk) => chunk.length);
      response.complete = complete;
    } else if (length !== null) {
      response.body = await this.take(Number(length));
      response.complete = response.body.length === Number(length);
    } else {
      response.body = await this.rest();
    }
    return response;
  }

  async readResponse(head = false) {
    return this.readBody(await this.readHead(), head);
  }

  /** Whether the server closes the connection within `timeout`, with nothing left to read. */
  async closedByServer(timeout = 5) {
    return !(await this.more(timeout).catch(() => true));
  }
}
