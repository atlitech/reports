/**
 * Damages the traffic between the suite and the server, to prove that the tests notice.
 *
 * A small proxy in front of the server rewrites the requests, or the first response on a connection, before passing it
 * on. selfcheck.ts says which tests must fail under which fault.
 */

import net from "node:net";
import { type Address, Stream } from "./http.ts";

type Edit = (text: string) => string;
type Fault = { head?: Edit; body?: Edit; pdf?: true };

const replace =
  (pattern: RegExp | string, replacement: string): Edit =>
  (text) =>
    text.replace(pattern, replacement);

/** What each does to the head and the body of a response, or of those that are PDFs. */
export const FAULTS: Record<string, Fault> = {
  none: {}, // the control: the proxy alone breaks nothing
  status: { head: replace(/^HTTP\/1.1 400/, "HTTP/1.1 422") },
  "retry-after": { head: replace(/\r\nretry-after: \d+/i, "\r\nRetry-After: 7") },
  disposition: { head: replace(/\r\ncontent-disposition: [^\r]*/i, "") },
  challenge: { head: replace(/\r\nwww-authenticate: [^\r]*/i, "") },
  allow: { head: replace(/\r\nallow: [^\r]*/i, "") },
  "problem-type": { head: replace(/application\/problem\+json/, "application/json") },
  truncate: { pdf: true, body: (body) => body.slice(0, -6) },
  // Without chunks, the end of the connection ends the body.
  buffer: { pdf: true, head: replace(/\r\ntransfer-encoding: chunked/i, "\r\nConnection: close"), body: dechunk },
  kind: { body: replace('"InvalidRequest"', '"invalidRequest"') },
  trace: { body: replace('"traceId":"00-', '"traceId":"01-') },
  health: { body: replace('{"status":"Healthy"', '{"status":"healthy"') },
};

function dechunk(body: string) {
  let data = "";
  for (let at = 0; ;) {
    const line = body.indexOf("\r\n", at);
    const size = parseInt(body.slice(at, line), 16);
    if (!size) return data;
    data += body.slice(line + 2, line + 2 + size);
    at = line + 4 + size;
  }
}

function damage(response: string, { head = String, body = String, pdf }: Fault) {
  const end = response.indexOf("\r\n\r\n");
  if (end < 0 || (pdf && !response.slice(0, end).includes("application/pdf"))) return response;
  return head(response.slice(0, end)) + "\r\n\r\n" + body(response.slice(end + 4));
}

function complete(response: Buffer) {
  const end = response.indexOf("\r\n\r\n");
  if (end < 0) return false;
  const length = /\r\ncontent-length: (\d+)/i.exec(response.toString("latin1", 0, end))?.[1];
  if (length !== undefined) return response.length - end - 4 >= Number(length);
  return response.subarray(-5).toString("latin1") === "0\r\n\r\n";
}

/**
 * A function that puts a fault, or a change to the requests, in front of a server's address. The change, OLD=>NEW,
 * keeps the length, which the request has already told: an option under another name is an unknown member, which the
 * server ignores, as if it did not implement the option.
 */
export function injector(fault?: string, rewrite?: string) {
  const [old, now] = (rewrite ?? "").split("=>").map((text) => Buffer.from(text).toString("latin1"));
  if (rewrite && old!.length !== now?.length) throw new Error("--rewrite needs two texts of the same length");
  const edit: Edit = old ? (text) => text.replaceAll(old, () => now!) : (text) => text;

  return async (server: Address) => {
    const listener = net.createServer({ allowHalfOpen: true }, async (client) => {
      const upstream = net.connect({ ...server, allowHalfOpen: true });
      const answers = new Stream(upstream, 300);
      client.on("data", (data) => upstream.write(edit(data.toString("latin1")), "latin1"));
      // A client that is gone must look gone to the server as well.
      client.on("error", () => upstream.destroy()).on("end", () => upstream.destroy());
      let received = Buffer.alloc(0);
      while (await answers.more().catch(() => false)) {
        received = Buffer.concat([received, answers.arrived()]);
        if (!fault) {
          client.write(received);
          received = Buffer.alloc(0);
        } else if (complete(received)) break;
      }
      client.end(fault ? damage(received.toString("latin1"), FAULTS[fault]!) : received, "latin1");
      upstream.destroy();
    });
    await new Promise<void>((listening) => listener.listen(0, "127.0.0.1", listening));
    const { port } = listener.address() as net.AddressInfo;
    return { address: { host: "127.0.0.1", port }, close: () => void listener.close() };
  };
}
