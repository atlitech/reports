#!/usr/bin/env bun
// Checks what the shared tests do not: that keys are only taken from a provider with a trusted certificate for its own
// name, and that each request on a connection has a deadline of its own. blood/check-tokens.ts IMAGE
import { Issuer } from "../rust/conformance/suite/issuer.ts";
import { target } from "../rust/conformance/suite/server.ts";

const image = process.argv[2] ?? "reports-server-blood";
target.image = image;
const docker = (...a: string[]) => { const r = Bun.spawnSync(["docker", ...a]); return (r.stdout.toString() + r.stderr.toString()).trim(); };
let failures = 0, n = 0;
const check = (what: string, good: boolean, detail: unknown) => { if (!good) failures++; console.log(good ? "ok  " : "FAIL", what, "-", detail); };

async function serve<T>(env: Record<string, unknown>, more: string[], use: (url: string, log: () => string) => Promise<T>) {
  const name = `blood-check-${process.pid}-${n++}`;
  const started = docker("run", "-d", "--init", "--name", name, "-p", "127.0.0.1:0:8080", "--security-opt", "seccomp=unconfined", ...more,
    ...Object.entries(env).flatMap(([key, value]) => ["-e", `${key}=${value}`]), image);
  try {
    const url = `http://${docker("port", name, "8080").split("\n")[0]}`;
    for (let i = 0; ; i++) { if (await fetch(`${url}/health/ready`).then((r) => r.ok, () => false)) break; if (i > 100) throw new Error(started + docker("logs", name)); await Bun.sleep(100); }
    return await use(url, () => docker("logs", name).split("\n").filter((line) => /identity|refused|Read \d/.test(line)).join(" | "));
  } finally { docker("rm", "-f", name); }
}
const convert = (url: string, token?: string) => fetch(`${url}/convert`, { method: "POST", body: '{"html":"<p>x"}',
  headers: { "content-type": "application/json", ...(token && { authorization: `Bearer ${token}` }) } }).then(async (r) => { await r.arrayBuffer(); return r.status; });

const issuer = await Issuer.open();
try {
  const port = new URL(issuer.url).port, mounts = issuer.mounts.flatMap(([from, to]) => ["--mount", `type=bind,source=${from},target=${to}`]);
  const authority = "ReportsServer__Authentication__Jwt__Authority", other = `https://other.test:${port}`;
  const { SSL_CERT_FILE, ...untrusting } = issuer.env;
  await Promise.all([
    serve(issuer.env, mounts, async (url, log) => check("a trusted certificate is accepted", await convert(url, await issuer.token()) === 200, log())),
    serve(untrusting, mounts, async (url, log) => check("an unknown authority is refused", await convert(url, await issuer.token()) === 401 && !log().includes("Read "), log())),
    serve({ ...issuer.env, [authority]: other }, [...mounts, "--add-host", "other.test:host-gateway"], async (url, log) =>
      check("a certificate for another name is refused", await convert(url, await issuer.token({ iss: other })) === 401 && !log().includes("Read "), log())),
    serve({ ReportsServer__Authentication__Mode: "None", ReportsServer__Limits__RequestTimeout: "00:00:02" }, [], async (url) => {
      const socket = await new Promise<{ ask: () => Promise<string>; end: () => void }>((resolve) => {
        let got = "", tell = (_: string) => {};
        Bun.connect({ hostname: "127.0.0.1", port: Number(new URL(url).port), socket: {
          data: (_, data) => { got += data.toString("latin1"); if (got.endsWith("0\r\n\r\n") || /^HTTP\/1.1 [45]/.test(got)) { tell(got.slice(9, 12)); got = ""; } },
          close: () => tell("closed"),
          open: (s) => resolve({ end: () => s.end(), ask: () => new Promise((done) => { tell = done; s.write('POST /convert HTTP/1.1\r\nHost: a\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{"html":"<p>x"}'); }) }),
        } });
      });
      const first = await socket.ask(); await Bun.sleep(3000); const second = await socket.ask(); await Bun.sleep(1500); const third = await socket.ask(); socket.end();
      check("each request on a connection has its own deadline", `${first} ${second} ${third}` === "200 200 200", `${first} ${second} ${third}`);
    }),
  ]);
} finally { issuer.close(); }
process.exit(failures ? 1 : 0);
