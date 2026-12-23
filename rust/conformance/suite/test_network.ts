/**
 * The network policy: what a document may load, and what really leaves the server.
 *
 * The assets are served from a container at a public-looking address on a network of the suite's own,
 * since the policy refuses private addresses. Its log says what reached it, so a test also notices a
 * request that was sent although the conversion was refused.
 */

import { join } from "node:path";
import { equal, excludes, includes } from "./assert.ts";
import { assertConverted, assertProblem, Case, DENIED, deviates, either, only } from "./case.ts";
import type { Response } from "./http.ts";
import { Pdf } from "./pdf.ts";
import { docker, type Env, LABEL, type Options, RUN, Server, target } from "./server.ts";
import { range, waitFor } from "./tools.ts";

const SCRIPT = join(import.meta.dir, "assets.pl");
export const ASSETS = "http://assets.test";
const GREEN = "0 1 0", BLUE = "0 0 1";
export const REFUSED = "The document requested an external resource or navigation denied by the rendering network policy.";

/** The web server for assets, of one class. */
class Assets {
  static #count = 0;
  readonly #name = `${RUN}-assets-${++Assets.#count}`;
  address!: string;
  #seen = 1;

  async open() {
    this.address = `${await this.#network()}.80`;
    await docker([
      "run", "--detach", "--name", this.#name, "--label", `${LABEL}=${RUN}`, "--network", this.#name, "--ip", this.address,
      "--user", 0, "--entrypoint", "perl", "--mount", `type=bind,source=${SCRIPT},target=/assets.pl,readonly`,
      target.image!, "/assets.pl",
    ]);
    await waitFor("the asset server", async () => (await this.#log()).join() === "listening");
  }

  /** Creates a network in a block that is routed nowhere here; another run may hold some of it. */
  async #network() {
    for (const third of range(10, 250)) {
      const subnet = `11.99.${third}`;
      try {
        await docker(["network", "create", "--label", `${LABEL}=${RUN}`, "--subnet", `${subnet}.0/24`, this.#name]);
        return subnet;
      } catch (error) {
        if (!/overlap|no more/i.test(String(error))) throw error;
      }
    }
    throw new Error("no free subnet");
  }

  async #log() {
    return (await docker(["logs", this.#name])).trim().split("\n");
  }

  /** Every trace of a client since the last call, down to connections that carried no request. */
  async traffic() {
    const lines = await this.#log(), fresh = lines.slice(this.#seen);
    this.#seen = lines.length;
    return fresh;
  }

  /** The requests since the last call, as the method and target, and the headers. */
  async requests() {
    return (await this.traffic()).filter((line) => line !== "connection").map((line) => {
      const [, request, headers] = /^(\S+ \S+) (.*)$/.exec(line)!;
      return { request: request!, headers: headers! };
    });
  }

  server(env: Env) {
    return Server.start(env, { network: this.#name, hosts: { "assets.test": this.address, "other.test": this.address } });
  }

  async close() {
    await docker(["rm", "--force", this.#name], { check: false });
    await docker(["network", "rm", this.#name], { check: false });
  }
}

export class NetworkCase extends Case {
  readonly settings: Env = {};
  readonly assets = new Assets();

  override async setUp() {
    this.needsDocker();
    this.cleanup(() => this.assets.close());
    await this.assets.open();
    this.server = await this.assets.server(this.settings);
    this.cleanup(() => this.server.stop());
  }

  override async beforeEach() {
    await this.assets.traffic();
  }

  async reached() {
    return (await this.assets.requests()).map(({ request }) => request);
  }

  async assertDenied(html: string, { reached = [], options }: { reached?: string[]; options?: Options } = {}) {
    const response = await this.server.convert(html, options);
    // What reached the listener first: an answer must not hide a leak.
    equal(await this.reached(), reached);
    assertProblem(response, 422, "PolicyDenied", DENIED, REFUSED);
  }

  /** A document that runs `code`, and signals long after its requests would have been sent. */
  script(code: string, milliseconds: number = 800) {
    return `<!DOCTYPE html><title>original</title><body><script>${code};setTimeout(() => done(), ${milliseconds})</script>`;
  }
}

// Ways out of a document that no policy but Unrestricted allows, wherever they lead.
const ESCAPES = {
  "a frame": `<iframe src="${ASSETS}/next"></iframe>`,
  "a navigation": `<script>location = "${ASSETS}/next"</script>`,
  "a refresh": `<meta http-equiv="refresh" content="0;url=${ASSETS}/next">`,
  "a form": `<form action="${ASSETS}/next"></form><script>document.forms[0].submit()</script>`,
};
// Nothing in the document waits for these, so .NET might print it before they are noticed.
const SCRIPTED_ESCAPES = {
  "a POST": `fetch("${ASSETS}/data.json", {method: "POST"})`,
  "a web socket": 'new WebSocket("ws://assets.test/socket")',
  "a popup": `window.open("${ASSETS}/next")`,
  "a beacon": `navigator.sendBeacon("${ASSETS}/beacon", "x")`,
};
// These fail quietly: the document is printed without them.
const SILENT = {
  "a local file": 'location = "file:///etc/passwd"',
  "a frame with a local file": 'const f = document.createElement("iframe"); f.src = "file:///etc/passwd"; document.body.append(f)',
  "a connection ahead of need": `const l = document.createElement("link"); l.rel = "preconnect"; l.href = "${ASSETS}"; document.head.append(l)`,
  "a web socket in a worker": `const w = new Worker(URL.createObjectURL(new Blob(["new WebSocket('ws://assets.test/socket')"])))`,
  WebRTC: 'const p = new RTCPeerConnection({iceServers: [{urls: "stun:assets.test:80"}]}); p.createDataChannel("x");' +
    " p.createOffer().then(o => p.setLocalDescription(o))",
};

/** The default. */
export class DisabledTests extends NetworkCase {
  async test_external_resources_are_refused_and_never_requested() {
    await this.each({
      "an image": `<img src="${ASSETS}/image.svg">`,
      "a style sheet": `<link rel="stylesheet" href="${ASSETS}/style.css">`,
      "a script": `<script src="${ASSETS}/script.js"></script>`,
      "a font": `<style>@font-face{font-family:f;src:url(${ASSETS}/font)}p{font-family:f}</style><p>x`,
      "a background": `<style>body{background:url(${ASSETS}/image.svg)}</style>`,
      "an address": `<img src="http://${this.assets.address}/image.svg">`,
      "a loopback address": '<img src="http://127.0.0.1:8080/health/live">',
      ...ESCAPES,
    }, (html) => this.assertDenied("<!DOCTYPE html>" + html));
  }

  async test_channels_outside_the_page_are_refused() {
    const worker = `new Worker(URL.createObjectURL(new Blob(['fetch("${ASSETS}/data.json")'])))`;
    const fetch = `fetch("${ASSETS}/data.json")`;
    await this.each({ ...SCRIPTED_ESCAPES, "a fetch": fetch, "a worker": worker }, async (code) => {
      await this.assertDenied(this.script(code), { options: { waitForSignal: "done" } });
    });
  }

  async test_what_the_browser_refuses_by_itself() {
    await this.each(SILENT, async (code) => {
      const document = await this.server.pdf(this.script(code), { waitForSignal: "done" });
      equal([document.title, document.text], ["original", ""]);
      equal(await this.reached(), []);
    });
  }

  @only("rust", "With .NET, Chrome announces a peer connection's addresses to the local network (mDNS).")
  async test_a_peer_connection_sends_no_multicast() {
    const sent = async () => {
      const [names, values] = (await this.server.shell("grep ^IpExt: /proc/net/netstat")).trim().split("\n").map((line) => line.split(/\s+/));
      return values![names!.indexOf("OutMcastPkts")];
    };

    const before = await sent();
    await this.server.pdf(this.script("const p = new RTCPeerConnection(); p.createDataChannel('x');" +
        " p.createOffer().then(o => p.setLocalDescription(o))"), { waitForSignal: "done" });
    equal(await sent(), before);
  }

  async test_inline_resources_work() {
    const svg = "%3Csvg xmlns='http://www.w3.org/2000/svg' width='96' height='96'%3E%3Crect width='96' height='96' fill='blue'/%3E%3C/svg%3E";
    const html = '<!DOCTYPE html><title>x</title><link rel="stylesheet" href="data:text/css,body{background:%230f0}">' +
      `<img src="data:image/svg+xml,${svg}"><iframe src="data:text/html,framed"></iframe><script>` +
      "fetch(URL.createObjectURL(new Blob(['blob']))).then(r => r.text()).then(t => fetch('data:,data')" +
      ".then(r => r.text()).then(d => { document.title = t + ' ' + d; done(); }))</script>";
    const document = await this.server.pdf(html, { waitForSignal: "done" });
    equal([document.title, document.text], ["blob data", "framed"]);
    const colors = document.page.colors;
    includes(colors, GREEN);
    includes(colors, BLUE);
  }

  async test_a_request_cannot_change_the_policy() {
    const body = { html: `<img src="${ASSETS}/image.svg">`, options: { network: { mode: "Unrestricted" } },
      network: "Unrestricted" };
    equal((await this.server.post(body)).status, 422);
    equal(await this.reached(), []);
  }
}

const ALLOW_LIST: Env = {
  ReportsEngine__Network__Mode: "AllowList", ReportsEngine__Network__AllowedOrigins__0: ASSETS,
};

export class AllowListTests extends NetworkCase {
  override readonly settings = ALLOW_LIST;

  async test_the_listed_origin_is_fetched() {
    const document = await this.server.pdf(`<!DOCTYPE html><link rel="stylesheet" href="${ASSETS}/style.css"><img src="${ASSETS}/image.svg">` +
        `<script src="${ASSETS}/script.js"></script>`);
    equal(document.title, "script ran");
    const colors = document.page.colors;
    includes(colors, GREEN);
    includes(colors, BLUE);
    equal([...await this.reached()].sort(), ["GET /image.svg", "GET /script.js", "GET /style.css"]);
  }

  async test_what_takes_longer_than_chromium_waits_is_waited_for() {
    const images = `<img src="${ASSETS}/late.svg">`;
    await this.each({
      "an image": images,
      "an image in a frame": `<iframe srcdoc='${images}'></iframe>`,
      "a style that a script sets late": `<p id=p>x</p><script>onload = () => p.style.content = 'url(${ASSETS}/late.svg)'</script>`,
      // Nothing asks for it before the print does.
      "a picture only for print": `<style>@media print{p::before{content:url(${ASSETS}/late.svg)}}</style><p>x`,
    }, async (html) => {
      const document = await this.server.pdf("<!DOCTYPE html>" + html);
      const colors = document.page.colors;
      either({ rust: includes, dotnet: excludes, because: "What is missing from a PDF, nobody is told." })(colors, BLUE);
      equal(await this.reached(), ["GET /late.svg"]);
    });
  }

  @only("rust", "The .NET server refuses the document, although it got nothing it may not have.")
  async test_an_asset_that_the_page_no_longer_wants_is_no_violation() {
    const [late, stay] = [`${ASSETS}/late.svg`, 'setTimeout(() => document.title = "stayed", 3500)'];
    const documents = {
      "another picture": `<img id=i src=${late}><script>setTimeout(() => i.src = '${ASSETS}/image.svg', 300); ${stay}</script>`,
      "a picture removed": `<img id=i src=${late}><script>setTimeout(() => i.remove(), 300); ${stay}</script>`,
      "a frame removed": `<iframe id=f srcdoc='<img src=${late}>'></iframe><script>setTimeout(() => f.remove(), 300); ${stay}</script>`,
      "a request aborted": `<script>const c = new AbortController; fetch('${late}', {signal: c.signal}).catch(() => 0);` +
        ` setTimeout(() => c.abort(), 300); ${stay}</script>`,
    };
    // The signal keeps the page until the asset has arrived and nobody takes it.
    const signals = Object.fromEntries(Object.entries(documents).map(([label, html]) => [label, [
      `<!DOCTYPE html><title>x</title><body>${html}<script>setTimeout(() => done(), 4000)</script>`, { waitForSignal: "done" },
    ] as const]));
    await this.each(await this.convertAll(signals), async (response) => {
      assertConverted(response);
      equal(new Pdf(response.body).title, "stayed");
    });
  }

  async test_scripts_may_read_what_is_fetched() {
    const html = `<!DOCTYPE html><title>x</title><script>fetch("${ASSETS}/data.json").then(r => r.json())` +
      ".then(j => { document.title = j.value; done(); })</script>";
    equal((await this.server.pdf(html, { waitForSignal: "done" })).title, "fetched");
  }

  async test_the_request_names_neither_browser_nor_document() {
    await this.server.pdf(`<!DOCTYPE html><img src="${ASSETS}/image.svg?a=1">`);
    await this.server.pdf(`<!DOCTYPE html><img src="${ASSETS}/image.svg?a=2">`);
    const requests = await this.assets.requests();
    equal(requests.map(({ request }) => request), ["GET /image.svg?a=1", "GET /image.svg?a=2"]);
    for (const { headers } of requests) {
      const names = headers.split(";").filter((pair) => pair.includes("=")).map((pair) => pair.split("=")[0]!.toLowerCase());
      equal(names.filter((name) => name !== "host" && name !== "accept-encoding"), [], headers);
    }
  }

  async test_every_other_origin_is_refused() {
    await this.each({
      "another host": "http://other.test/image.svg", "another port": `${ASSETS}:8080/image.svg`,
      "another scheme": "https://assets.test/image.svg", "a subdomain": "http://a.assets.test/image.svg",
      "the address itself": `http://${this.assets.address}/image.svg`,
    }, (url) => this.assertDenied(`<!DOCTYPE html><img src="${url}">`));
    // Chromium drops this one itself, without asking.
    await this.server.pdf('<!DOCTYPE html><img src="http://user:pass@assets.test/image.svg">');
    equal(await this.reached(), []);
  }

  async test_only_assets_not_documents() {
    await this.each(ESCAPES, (html) => this.assertDenied("<!DOCTYPE html>" + html));
    await this.each(SCRIPTED_ESCAPES, (code) => this.assertDenied(this.script(code), { options: { waitForSignal: "done" } }));
  }

  @deviates("workers under AllowList")
  async test_a_worker_reaches_the_listed_origin() {
    const code = `const w = new Worker(URL.createObjectURL(new Blob(['fetch("${ASSETS}/data.json")` +
      ".then(r => r.text()).then(postMessage)'])));" +
      "w.onmessage = e => { document.title = JSON.parse(e.data).value }";
    equal((await this.server.pdf(this.script(code), { waitForSignal: "done" })).title, "fetched");
    equal(await this.reached(), ["GET /data.json"]);
  }

  async test_redirects_are_authorized_again() {
    const document = await this.server.pdf(`<!DOCTYPE html><img src="${ASSETS}/to-image">`);
    includes(document.page.colors, BLUE);
    equal(await this.reached(), ["GET /to-image", "GET /image.svg"]);
    await this.assertDenied(`<img src="${ASSETS}/to-elsewhere">`, { reached: ["GET /to-elsewhere"] });
    // Five redirects are followed, so the sixth request is the last.
    await this.assertDenied(`<img src="${ASSETS}/loop">`, { reached: Array(6).fill("GET /loop") });
  }

  async test_an_asset_that_fails_fails_the_document() {
    await this.assertDenied(`<img src="${ASSETS}/missing">`, { reached: ["GET /missing"] });
  }
}

/** A listed origin is still refused when its name leads to a private address. */
export class PrivateAddressTests extends NetworkCase {
  readonly origins = [
    "http://127.0.0.1:8080", "http://localhost:8080", "http://[::1]:8080", "http://169.254.169.254",
    "http://10.0.0.1", "http://192.168.0.1", "http://172.16.0.1", "http://100.64.0.1", "http://0.0.0.0:8080",
  ];
  override readonly settings: Env = {
    ReportsEngine__Network__Mode: "AllowList",
    ...Object.fromEntries(this.origins.map((origin, n) => [`ReportsEngine__Network__AllowedOrigins__${n}`, origin])),
  };

  async test_private_addresses_are_refused() {
    for (const origin of this.origins)
      await this.part(origin, () => this.assertDenied(`<!DOCTYPE html><img src="${origin}/health/live">`));
  }
}

export class NetworkLimitTests extends NetworkCase {
  override readonly settings = {
    ...ALLOW_LIST, ReportsEngine__Network__MaxRequests: 3,
    ReportsEngine__Network__MaxResponseBytes: 1000, ReportsEngine__Network__MaxTotalResponseBytes: 1500,
    ReportsEngine__Network__RequestTimeout: "00:00:02",
  };

  /** Fetches the paths one after another, then signals. */
  fetch(...paths: string[]) {
    const steps = paths.map((path) => `await fetch("${ASSETS}${path}");`).join("");
    const html = `<!DOCTYPE html><title>x</title><script>(async () => {${steps} document.title = 'all'; done(); })()</script>`;
    return this.server.convert(html, { waitForSignal: "done", waitTimeoutSeconds: 15 });
  }

  async assertLimited(response: Response, reached: string[]) {
    equal(await this.reached(), reached);
    assertProblem(response, 422, "PolicyDenied", DENIED, REFUSED);
  }

  async test_the_size_of_one_response() {
    assertConverted(await this.fetch("/1000"));
    await this.reached();
    await this.assertLimited(await this.fetch("/1001"), ["GET /1001"]);
  }

  async test_the_size_of_all_responses() {
    await this.assertLimited(await this.fetch("/1000", "/1000"), ["GET /1000", "GET /1000"]);
    assertConverted(await this.fetch("/1000")); // counted anew for each conversion
  }

  async test_the_number_of_requests() {
    assertConverted(await this.fetch(...Array(3).fill("/data.json")));
    await this.reached();
    await this.assertLimited(await this.fetch(...Array(4).fill("/data.json")), Array(3).fill("GET /data.json"));
    // Each redirect counts.
    await this.assertLimited(await this.fetch("/data.json", "/to-image", "/data.json"),
      ["GET /data.json", "GET /to-image", "GET /image.svg"]);
  }

  async test_the_duration_of_a_request() {
    await this.assertLimited(await this.fetch("/hang"), ["GET /hang"]);
  }
}

/** Shows that the assets are within reach, so that the refusals above mean something. */
export class UnrestrictedTests extends NetworkCase {
  override readonly settings = { ReportsEngine__Network__Mode: "Unrestricted" };

  async test_everything_is_reachable() {
    for (const [html, target] of [
      [`<!DOCTYPE html><img src="${ASSETS}/image.svg">`, "GET /image.svg"],
      [`<!DOCTYPE html><img src="http://${this.assets.address}/image.svg">`, "GET /image.svg"],
      ['<!DOCTYPE html><img src="http://other.test/image.svg">', "GET /image.svg"],
    ] as const)
      await this.part(html, async () => {
        const document = await this.server.pdf(html);
        includes(document.page.colors, BLUE);
        equal(await this.reached(), [target]);
      });
  }

  async test_a_web_socket() {
    const document = await this.server.pdf(this.script(SCRIPTED_ESCAPES["a web socket"]), { waitForSignal: "done" });
    equal(document.title, "original");
    equal(await this.reached(), ["GET /socket"]);
  }

  async test_navigation() {
    const document = await this.server.pdf(`<script>location = "${ASSETS}/next"</script>`, { waitForSignal: "done" });
    equal(document.title, "next");
    equal(await this.reached(), ["GET /next"]);
  }

  async test_a_missing_asset_is_left_out() {
    assertConverted(await this.server.convert(`<!DOCTYPE html><img src="${ASSETS}/missing">`));
  }
}
