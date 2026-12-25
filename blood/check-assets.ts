#!/usr/bin/env bun
// Checks what the shared tests of approved assets do not, because their web server speaks no TLS: certificates, and the ways
// a response can end or be cut off. Also that nothing is left behind. blood/check-assets.ts IMAGE
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Pdf } from "../rust/conformance/suite/pdf.ts";

const image = process.argv[2] ?? "reports-server-blood";
const run = `blood-assets-${process.pid}`, directory = mkdtempSync(join(tmpdir(), "blood-assets-"));
const command = (...a: string[]) => { const r = Bun.spawnSync(a, { cwd: directory }); return { ok: r.exitCode === 0, text: (r.stdout.toString() + r.stderr.toString()).trim() }; };
const must = (...a: string[]) => { const r = command(...a); if (!r.ok) throw new Error(`${a.slice(0, 4).join(" ")}: ${r.text}`); return r.text; };
const docker = (...a: string[]) => must("docker", ...a);
let failures = 0;
const check = (what: string, good: boolean, detail: unknown = "") => { if (!good) failures++; console.log(good ? "ok  " : "FAIL", what, detail); };

/** A network at public-looking addresses that lead nowhere else. */
function network() {
  for (let third = 10; third < 250; third++) {
    const r = command("docker", "network", "create", "--subnet", `11.98.${third}.0/24`, run);
    if (r.ok) return `11.98.${third}`;
    if (!/overlap|no more/i.test(r.text)) throw new Error(r.text);
  }
  throw new Error("no free subnet");
}

const svg = (more = "") => `<svg xmlns="http://www.w3.org/2000/svg" width="96" height="96"><!--${more}--><rect width="96" height="96" fill="#00f"/></svg>`;
const response = (headers: string[], body: string) => ["HTTP/1.1 200 OK", "Content-Type: image/svg+xml", ...headers, "", body].join("\r\n");
const chunked = (body: string) => body.match(/[^]{1,50}/g)!.map((part) => `${part.length.toString(16)}\r\n${part}\r\n`).join("") + "0\r\n\r\n";
const large = svg("x".repeat(5_000_000)), small = svg();
const files = {
  length: response([`Content-Length: ${small.length}`], small),
  chunked: response(["Transfer-Encoding: chunked"], chunked(small)),
  large: response([`Content-Length: ${large.length}`], large),
  interim: "HTTP/1.1 103 Early Hints\r\nLink: </x>\r\n\r\n" + response([`Content-Length: ${small.length}`], small),
  closed: response([], small),
  short: response([`Content-Length: ${small.length + 1}`], small),
  cut: response(["Transfer-Encoding: chunked"], chunked(small).slice(0, -5)),
  gzip: response(["Content-Encoding: gzip", `Content-Length: ${small.length}`], small),
  huge: response(["Content-Length: 99999999"], small),
  "not-found": response([`Content-Length: ${small.length}`], small).replace("200 OK", "404 Not Found"),
  private: "HTTP/1.1 302 Found\r\nLocation: https://127.0.0.1/length\r\nContent-Length: 0\r\n\r\n",
};

try {
  const prefix = network(), address = `${prefix}.80`;
  for (const [name, text] of Object.entries(files)) writeFileSync(join(directory, name), text);
  must("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.pem", "-days", "2", "-subj", "/CN=test authority");
  must("openssl", "req", "-newkey", "rsa:2048", "-nodes", "-keyout", "server.key", "-out", "server.csr", "-subj", "/CN=assets.test");
  writeFileSync(join(directory, "names"), `subjectAltName=DNS:assets.test,IP:${address}`);
  must("openssl", "x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-days", "2", "-extfile", "names", "-out", "server.pem");
  must("chmod", "-R", "a+rX", directory);
  docker("run", "-d", "--name", `${run}-web`, "--network", run, "--ip", address, "--user", "0", "-v", `${directory}:/files:ro`, "-w", "/files",
    "--entrypoint", "openssl", image, "s_server", "-HTTP", "-accept", "443", "-cert", "server.pem", "-key", "server.key", "-quiet");

  const start = async (name: string, more: string[]) => {
    const origins = ["https://assets.test", "https://other.test", "https://nowhere.test", `https://${address}`];
    docker("run", "-d", "--init", "--name", `${run}-${name}`, "--network", run, "-p", "127.0.0.1:0:8080", "--security-opt", "seccomp=unconfined",
      "--add-host", `assets.test:${address}`, "--add-host", `other.test:${address}`, "-e", "ReportsServer__Authentication__Mode=None",
      "-e", "ReportsEngine__Network__Mode=AllowList", ...origins.flatMap((origin, n) => ["-e", `ReportsEngine__Network__AllowedOrigins__${n}=${origin}`]),
      "-v", `${directory}/ca.pem:/ca.pem:ro`, ...more, image);
    const url = `http://${docker("port", `${run}-${name}`, "8080").split("\n")[0]}`;
    for (let i = 0; !await fetch(`${url}/health/ready`).then((r) => r.ok, () => false); i++) {
      if (i > 150) throw new Error(docker("logs", `${run}-${name}`));
      await Bun.sleep(100);
    }
    return async (html: string) => {
      const started = Date.now();
      const r = await fetch(`${url}/convert`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ html: `<!DOCTYPE html>${html}` }) });
      const body = Buffer.from(await r.arrayBuffer());
      const blue = r.status === 200 && [...new Pdf(body).page.colors].some((color) => color === "0 0 1");
      return `${r.status}${blue ? " blue" : r.status === 200 ? " empty" : ""} ${Date.now() - started > 5000 ? "slow" : ""}`.trim();
    };
  };
  const [trusting, untrusting] = await Promise.all([start("trusting", ["-e", "SSL_CERT_FILE=/ca.pem"]), start("untrusting", [])]);
  const image_ = (url: string) => `<img src="${url}">`;
  const open = () => Number(docker("exec", `${run}-trusting`, "sh", "-c", "ls /proc/$(pidof reports-server)/fd | wc -l"));

  await trusting(image_("https://assets.test/length"));
  const before = open();
  for (const name of ["length", "chunked", "large", "interim", "closed"] as const) { const got = await trusting(image_(`https://assets.test/${name}`)); check(`a response is taken: ${name}`, got === "200 blue", got); }
  for (const name of ["short", "cut", "gzip", "huge", "not-found", "private"]) { const got = await trusting(image_(`https://assets.test/${name}`)); check(`a response is refused: ${name}`, got === "422", got); }
  const byNumber = await trusting(image_(`https://${address}/length`));
  check("a certificate for an address is good for it", byNumber === "200 blue", byNumber);
  const other = await trusting(image_("https://other.test/length"));
  check("a certificate for another name is refused", other === "422", other);
  const nowhere = await trusting(image_("https://nowhere.test/length"));
  check("a name without an address is refused", nowhere === "422", nowhere);
  const unknown = await untrusting(image_("https://assets.test/length"));
  check("an unknown authority is refused", unknown === "422", unknown);
  const many = await trusting(Array.from({ length: 12 }, (_, n) => image_(`https://assets.test/length?${n}`)).join("").replaceAll(/\?\d+/g, ""));
  check("a document may have many", many === "200 blue", many);

  await Bun.sleep(1000);
  const after = open(), left = docker("exec", `${run}-trusting`, "sh", "-c", "ls -a /tmp | grep -c reports-name; ps -e -o stat= 2>/dev/null | grep -c Z; true").split("\n").join(" ");
  check("no connection stays open", after <= before, `${before} -> ${after}`);
  check("no file and no dead process stays", left === "0 0", left);
} finally {
  for (const name of ["web", "trusting", "untrusting"]) command("docker", "rm", "-f", `${run}-${name}`);
  command("docker", "network", "rm", run);
  rmSync(directory, { recursive: true, force: true });
}
process.exit(failures ? 1 : 0);
