/** The suite's own tools, which decide what a test sees: each is shown what it must not miss. Needs no server. */

import { afterAll, expect, test } from "bun:test";
import net from "node:net";
import { deflateSync } from "node:zlib";
import { injector } from "./suite/faults.ts";
import { type Address, Connection, NoResponse, TimedOut } from "./suite/http.ts";
import { Issuer } from "./suite/issuer.ts";
import { Pdf } from "./suite/pdf.ts";
import { sleep } from "./suite/tools.ts";

const undo: (() => unknown)[] = [];
afterAll(async () => {
  for (const each of undo) await each();
});

/** A server that does this with each connection. */
async function serve(act: (socket: net.Socket) => unknown): Promise<Address> {
  const server = net.createServer({ allowHalfOpen: true }, (socket) => void act(socket.on("error", () => {})));
  await new Promise<void>((listening) => server.listen(0, "127.0.0.1", listening));
  undo.push(() => server.close());
  return { host: "127.0.0.1", port: (server.address() as net.AddressInfo).port };
}

function connect(address: Address, timeout?: number) {
  const connection = new Connection(address, timeout);
  undo.push(() => connection.close());
  return connection;
}

const HEAD = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n";

test("a body that ends early is not complete, however it ends", async () => {
  for (const [body, complete, text] of [
    ["Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n", true, "abcde"],
    ["Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n", false, "abc"],
    ["Transfer-Encoding: chunked\r\n\r\n5\r\nabc", false, "abc"],
    ["Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n", false, "abc"],
    ["Content-Length: 5\r\n\r\nabcde", true, "abcde"],
    ["Content-Length: 5\r\n\r\nabc", false, "abc"],
    ["\r\nabc", true, "abc"],
  ] as const) {
    const response = await connect(await serve((socket) => socket.end(HEAD + body))).readResponse();
    expect([response.complete, String(response.body)]).toEqual([complete, text]);
  }
});

test("a reset ends a response, and is no response before its head", async () => {
  const reset = (data: string) => serve(async (socket) => {
    socket.write(data);
    await sleep(0.05);
    socket.resetAndDestroy();
  });
  const cut = await connect(await reset(`${HEAD}Content-Length: 5\r\n\r\nabc`)).readResponse();
  expect([cut.complete, String(cut.body)]).toEqual([false, "abc"]);
  await expect(connect(await reset("HTTP/1.1 200 OK\r\nCont")).readResponse()).rejects.toThrow(NoResponse);
  await expect(connect({ host: "127.0.0.1", port: 1 }).readResponse()).rejects.toThrow("ECONNREFUSED");
});

test("abort() resets the connection, and close() ends it", async () => {
  const seen: string[] = [];
  const address = await serve((socket) => socket.on("error", (error: NodeJS.ErrnoException) => seen.push(error.code!)).on("end", () => seen.push("end")).resume());
  for (const how of ["abort", "close"] as const) {
    const connection = connect(address);
    connection.send("x");
    await sleep(0.05);
    connection[how]();
    await sleep(0.05);
  }
  expect(seen).toEqual(["ECONNRESET", "end"]);
});

test("a wait that times out loses nothing", async () => {
  const connection = connect(await serve(async (socket) => {
    socket.write("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 ");
    await sleep(0.3);
    socket.end("OK\r\nContent-Length: 2\r\n\r\nok");
  }), 0.1);
  await expect(connection.readResponse()).rejects.toThrow(TimedOut);
  await sleep(0.15);
  connection.timeout = 5;
  expect(String((await connection.readResponse()).body)).toBe("ok");
});

test("what nobody reads makes the sender wait", async () => {
  let sent = 0;
  const connection = connect(await serve((socket) => {
    const more = () => { while (socket.write(Buffer.alloc(65536), () => (sent += 65536))); };
    socket.on("drain", more);
    more();
  }));
  await sleep(0.3);
  const before = sent;
  await sleep(0.2);
  expect(sent).toBe(before);
  expect((await connection.take(20_000_000)).length).toBe(20_000_000);
});

test("the proxy damages what it is told to", async () => {
  const address = await serve((socket) => socket.once("data", (data) =>
    socket.write(`${HEAD.replace("text/plain", "application/pdf")}Transfer-Encoding: chunked\r\n\r\n4\r\n${String(data).slice(-4)}\r\n0\r\n\r\n`)));
  const ask = async (fault?: string, rewrite?: string) => {
    const proxy = await injector(fault, rewrite)(address);
    undo.push(proxy.close);
    const connection = connect(proxy.address);
    connection.sendRequest("POST", "/", [], Buffer.from("scale"));
    const response = await connection.readHead();
    return `${(await connection.readBody(response)).body} ${response.complete} ${response.header("transfer-encoding")}`;
  };
  expect(await ask("none")).toBe("cale true chunked");
  expect(await ask("truncate")).toBe("cale false chunked");
  expect(await ask("buffer")).toBe("cale true null");
  expect(await ask("none", "scale=>scal_")).toBe("cal_ true chunked");
});

test("a PDF is read as a reader would show it", () => {
  const content = deflateSync("1 0 0 rg 10 20 30 40 re f q 2 0 0 2 0 0 cm BT /F 9 Tf 5 6 Td [(a\\(b\\)\\101) 3 <63 6>] TJ ET Q /I Do");
  const objects = [
    "<</Type/Catalog/Pages 2 0 R>>", "<</Type/Pages/Kids[3 0 R]/MediaBox[0 0 612 792]>>",
    "<</Type/Page/Contents 4 0 R/Resources<</Font<</F 5 0 R>>/XObject<</I 6 0 R>>>>>>",
    `<</Length ${content.length}/Filter/FlateDecode>>\nstream\n${content.toString("latin1")}\nendstream`,
    "<</Type/Font/BaseFont/ABCDEF+Some#20Font>>", "<</Subtype/Image/Length 0>>\nstream\n\nendstream", "<</Title<FEFF00E9>>>",
  ];
  let file = "%PDF-1.4\n";
  const offsets = objects.map((object, n) => {
    const offset = file.length;
    file += `${n + 1} 0 obj % a comment\n${object}\nendobj\n`;
    return `${String(offset).padStart(10, "0")} 00000 n \n`;
  });
  file += `xref\n0 ${offsets.length + 1}\n0000000000 65535 f \n${offsets.join("")}trailer\n<</Root 1 0 R/Info 7 0 R>>\nstartxref\n${file.length}\n%%EOF\n`;
  const pdf = new Pdf(Buffer.from(file, "latin1"));
  expect([pdf.title, pdf.tagged, pdf.pages.length, pdf.page.size, pdf.page.images]).toEqual(["\u00e9", false, 1, [612, 792], 1]);
  expect(pdf.page.fills).toEqual([{ color: "1 0 0", x: 10, y: 20, width: 30, height: 40 }]);
  expect(pdf.page.spans).toEqual([{ text: "a(b)Ac`", x: 10, y: 12 }]);
  expect([...pdf.page.fonts]).toEqual(["Some Font"]);
  expect(() => new Pdf(Buffer.from(file.slice(0, -7), "latin1"))).toThrow("%%EOF");
});

test("the issuer's certificate and signatures hold", async () => {
  const issuer = await Issuer.open();
  undo.push(() => issuer.close());
  const get = async (path: string, ca?: string) => (await fetch(issuer.url + path, { tls: { ca } })).json();
  const ca = await Bun.file(`${issuer.directory}/ca.pem`).text();
  await expect(get("/keys")).rejects.toThrow();
  const { keys } = (await get("/keys", ca)) as { keys: import("node:crypto").webcrypto.JsonWebKey[] };
  const [head, claims, signature] = (await issuer.token({ sub: "somebody" })).split(".") as [string, string, string];
  expect(JSON.parse(Buffer.from(claims, "base64url").toString()).sub).toBe("somebody");
  const algorithm = { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" };
  const verified = await Promise.all(keys.map(async (jwk) => crypto.subtle.verify(
    algorithm, await crypto.subtle.importKey("jwk", jwk, algorithm, false, ["verify"]), Buffer.from(signature, "base64url"), Buffer.from(`${head}.${claims}`))));
  expect(verified).toEqual([true, false]);
});
