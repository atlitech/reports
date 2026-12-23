/** Gateway mode: which renderer gets a conversion, with what, and what its answer becomes. */

import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { atLeast, below, equal, excludes, includes, matches, ok } from "./assert.ts";
import { apiKeys, assertConverted, assertForbidden, assertInvalid, assertProblem, assertUnauthorized, BUSY, Case, CONVERT, DENIED, deviates, DIAGNOSTICS, FAILED, INVALID, key, LATE, NO_SIGNAL, NOT_A_REQUEST, TENANTS, UNAVAILABLE } from "./case.ts";
import { type Headers, NoResponse, type Response } from "./http.ts";
import { chunk, CHUNKED, FakeRenderer, LAST_CHUNK, PDF, pdfHead, pdfInChunks, pdfReply, problem, reply, type Request } from "./renderer.ts";
import { bindAddress, type Env, type Options, RUN, Server, target } from "./server.ts";
import { clock, range, sleep, waitFor } from "./tools.ts";

const GATEWAY = "ReportsServer__Gateway__";
const TENANT = "X-Reports-Tenant";
const NOT_A_PDF = "The tenant's renderer did not answer with a PDF.";
const DOWN = "The tenant's renderer is unavailable.";
const UNREACHED = "The tenant's renderer could not be reached.";
const NO_RENDERER = "The tenant has no renderer.";
const NO_DIRECTORY = "The renderer directory is unavailable.";
const CROWDED = "The tenant's in-flight conversion limit was reached. Retry later.";

/**
 * A gateway's settings. `renderers` maps tenants to the settings of their renderers, or is a Records directory.
 * `callers` maps caller IDs, which are their keys' IDs too, to their tenants and (with a final hyphen) prefixes.
 */
export function gatewayEnv(renderers: Record<string, Env> | Records, callers: Record<string, string[]>, settings: Env = {}, permissions = [CONVERT]): Env {
  const env: Env = { AllowHttpRenderers: "true", ...settings };
  for (const [member, [caller, tenants]] of Object.entries(callers).filter(([, tenants]) => tenants.length).entries()) {
    env[`Tenants__${member}__CallerId`] = caller;
    for (const [index, tenant] of tenants.entries())
      env[`Tenants__${member}__${tenant.endsWith("-") ? "TenantPrefixes" : "Tenants"}__${index}`] = tenant;
  }
  if (renderers instanceof Records) {
    Object.assign(env, { Records__Store: "File", Records__Path: renderers.path });
  } else {
    env.Records__Store = "Configuration";
    for (const [index, [tenant, details]] of Object.entries(renderers).entries())
      for (const [name, value] of Object.entries({ TenantId: tenant, ApiKey: secret(tenant), ...details }))
      env[`Records__Renderers__${index}__${name}`] = value;
  }
  return {
    ...apiKeys(...Object.keys(callers).map((caller) => [caller, caller, permissions] as [string, string, string[]])),
    ReportsServer__Mode: "Gateway", ReportsServer__Limits__MaxConcurrentRequestsPerCaller: 64,
    ...Object.fromEntries(Object.entries(env).map(([name, value]) => [GATEWAY + name, value])),
  };
}

/** The credential a tenant's renderer expects of the gateway. */
function secret(tenant: string) {
  return `gateway.${tenant}-secret`;
}

/**
 * The directory of a gateway's File store, written the way another process would.
 *
 * In a container it is the server's own user that writes, inside the container: a file on a volume
 * shared with the host may show its old content for a moment.
 */
export class Records {
  readonly path = target.inDocker ? "/tmp/records" : mkdtempSync(join(tmpdir(), `${RUN}-records-`));
  /** Set once it runs. */
  server!: Server;

  async run(script: string, input = "") {
    await this.server.shell(`mkdir -p -m 700 ${this.path} && cd ${this.path} && ${script}`, { input });
  }

  put(name: string, url: string, changes: Options = {}) {
    return this.write(name, JSON.stringify({ tenantId: name, url, apiKey: secret(name), ...changes }));
  }

  write(name: string, text: string) {
    return this.run(`cat > .${name}.tmp && mv .${name}.tmp ${name}.json`, text);
  }

  remove(name: string) {
    return this.run(`rm -f ${name}.json`);
  }

  close() {
    if (!target.inDocker) rmSync(this.path, { recursive: true, force: true });
  }
}

const tenant = (name: string): Headers => [[TENANT, name]];

type Sent = { headers?: Headers; caller?: string; html?: string; options?: Options };

class GatewayCase extends Case {
  /** The tenants, with more settings of their renderers. */
  readonly renderers: Record<string, Env> = { acme: {} };
  readonly callers: Record<string, string[]> = { app: ["acme"] };
  readonly settings: Env = {};
  renderer!: FakeRenderer;

  override async setUp() {
    this.renderer = await FakeRenderer.open();
    this.cleanup(() => this.renderer.close());
    const records = Object.fromEntries(
      Object.entries(this.renderers).map(([name, more]) => [name, { Url: this.renderer.url(name), ...more }]));
    this.server = await this.serve(gatewayEnv(records, this.callers, this.settings));
  }

  override beforeEach() {
    this.renderer.forget();
  }

  convert({ headers = [], caller = "app", html = "<p>x</p>", options }: Sent = {}) {
    return this.server.convert(html, options, [...key(caller), ...headers]);
  }

  assertRelayed(response: Response, body = PDF) {
    assertConverted(response);
    ok(response.body.equals(body), response);
  }

  assertBusy(response: Response, detail: string) {
    assertProblem(response, 503, "Busy", BUSY, detail, { retryAfter: 1 });
  }
}

function assertUnavailable(response: Response, detail: string) {
  assertProblem(response, 503, "BrowserUnavailable", UNAVAILABLE, detail, { retryAfter: 5 });
}

export class RoutingTests extends GatewayCase {
  override readonly renderers = { acme: {}, beta: {}, solo: {}, "my-one": {} };
  override readonly callers = { app: ["acme"], multi: ["acme", "beta", "lost"], maker: ["my-", "solo"], nobody: [] };

  async test_the_pdf_is_relayed_as_the_servers_own() {
    const response = await this.convert();
    this.assertRelayed(response);
    equal(response.header("content-disposition"), "attachment; filename=output.pdf; filename*=UTF-8''output.pdf");
    equal(response.header("transfer-encoding"), "chunked");
  }

  async test_the_renderer_gets_the_gateways_credential_and_nothing_of_the_callers() {
    const extra: Headers = [
      ["Cookie", "a=b"], ["Authorization", "Bearer caller"], ["X-Custom", "1"], ["Accept-Language", "es"],
      ["User-Agent", "caller/1"], ["baggage", "secret=1"], ["tracestate", "a=b"], ["X-Forwarded-For", "1.2.3.4"],
      ["traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"],
    ];
    this.assertRelayed(await this.convert({ headers: [...extra, ...tenant("acme")] }));
    const request = this.renderer.requests[0]!;
    equal([request.method, request.path], ["POST", "/acme/convert"]);
    equal(request.header("x-reports-api-key"), secret("acme"));
    equal(request.header("content-type")?.split(";")[0], "application/json");
    equal(request.header("host"), `${target.host}:${this.renderer.port}`);
    const names = request.headers.map(([name]) => name.toLowerCase()).filter((name) => !["transfer-encoding", "content-length"].includes(name));
    equal(names.sort(), ["content-type", "host", "x-reports-api-key"]);
  }

  async test_a_renderers_headers_do_not_reach_the_caller() {
    this.renderer.on.acme = reply(200, PDF, "application/pdf", [
      ["Set-Cookie", "a=b"], ["X-Internal", "1"], ["Content-Disposition", "inline; filename=evil.html"],
    ] as const);
    const response = await this.convert();
    this.assertRelayed(response);
    const own = ["content-type", "content-disposition", "transfer-encoding", "date", "server"];
    equal(response.headers.filter(([name]) => !own.includes(name.toLowerCase())), []);
    excludes(response.header("content-disposition")!, "evil");
  }

  async wire(options?: Options) {
    this.assertRelayed(await this.convert({ html: '<p>\u00e9 \u{1f600} "</p>', options: options }));
    const body = JSON.parse(String(this.renderer.requests.at(-1)!.body));
    equal(body.html, '<p>\u00e9 \u{1f600} "</p>');
    equal(Object.keys(body).sort(), ["html", "options"]);
    return body.options;
  }

  async test_the_options_are_spelled_out() {
    const defaults = {
      orientation: "portrait", paperSize: "letter", printBackground: true, scale: 1,
      margins: { top: 0.4, bottom: 0.4, left: 0.4, right: 0.4 }, displayHeaderFooter: false,
      preferCSSPageSize: false, generateTaggedPdf: true, waitTimeoutSeconds: 30,
    };
    equal(await this.wire(), defaults);
    equal(
      await this.wire(
        { orientation: "LANDSCAPE", paperWidth: 5, paperHeight: 7.25, margins: { top: 1 }, printBackground: false,
          scale: 1.5, headerTemplate: "<b>h</b>", footerTemplate: "f", displayHeaderFooter: true, pageRanges: "1-2",
          preferCSSPageSize: true, generateTaggedPdf: false, waitForSignal: "done", waitTimeoutSeconds: -0.001 }
      ),
      {
        orientation: "landscape", paperWidth: 5, paperHeight: 7.25, printBackground: false, scale: 1.5,
        margins: { top: 1, bottom: 0.4, left: 0.4, right: 0.4 }, headerTemplate: "<b>h</b>",
        footerTemplate: "f", displayHeaderFooter: true, pageRanges: "1-2", preferCSSPageSize: true,
        generateTaggedPdf: false, waitForSignal: "done", waitTimeoutSeconds: -0.001,
      },
    );
    equal(await this.wire({ paperSize: "A3", waitTimeoutSeconds: 0.25 }),
      { ...defaults, paperSize: "a3", waitTimeoutSeconds: 0.25 });
    // A custom size that is a named one travels by its name.
    equal(await this.wire({ paperWidth: 8.5, paperHeight: 14 }), { ...defaults, paperSize: "legal" });
  }

  async test_which_tenant_a_header_selects() {
    const [missing, repeated] = [`Name the product tenant in the ${TENANT} header.`, `Send the ${TENANT} header once.`];
    const other = "The caller does not belong to the requested product tenant.";
    for (const [caller, headers, expected] of [
      ["app", [], "acme"], ["app", tenant("acme"), "acme"], ["app", tenant(""), "acme"],
      ["app", tenant("beta"), other], ["app", tenant("ACME"), other], ["app", tenant("acme,beta"), other],
      ["app", [...tenant("acme"), ...tenant("acme")], repeated],
      ["multi", tenant("acme"), "acme"], ["multi", tenant("beta"), "beta"], ["multi", tenant("solo"), other],
      ["multi", [], missing], ["multi", tenant(""), missing], ["multi", [...tenant("acme"), ...tenant("beta")], repeated],
      ["maker", tenant("solo"), "solo"], ["maker", tenant("my-one"), "my-one"], ["maker", tenant("my-"), other],
      ["maker", tenant("my-One"), other], ["maker", tenant("my-" + "a".repeat(61)), other], ["maker", tenant("myx"), other],
      ["maker", tenant("acme"), other], ["maker", [], missing],
      ["nobody", [], "The caller does not belong to any product tenant."],
      ["nobody", tenant("acme"), "The caller does not belong to any product tenant."],
    ] as const)
      await this.part({ caller, headers: headers.map(([_, value]) => value) }, async () => {
        this.renderer.requests = [];
        const response = await this.convert({ headers, caller });
        const selects = !expected.includes(" ");
        if (selects) this.assertRelayed(response);
        else if (expected === missing || expected === repeated) assertInvalid(response, expected);
        else assertForbidden(response, expected);
        equal(this.renderer.requests.map(({ path }) => path), selects ? [`/${expected}/convert`] : []);
      });
  }

  async test_a_tenant_without_a_renderer() {
    assertUnavailable(await this.convert({ headers: tenant("lost"), caller: "multi" }), NO_RENDERER);
    assertUnavailable(await this.convert({ headers: tenant("my-other"), caller: "maker" }), NO_RENDERER);
  }

  async test_requests_are_checked_before_they_are_sent() {
    assertInvalid(await this.convert({ html: " " }), "HTML content is required.");
    assertInvalid(await this.convert({ options: { orientation: "x" } }), "Unknown orientation 'x'. Use portrait or landscape.");
    const response = await this.server.post("{", key("app"));
    equal([response.status, response.json().detail], [400, NOT_A_REQUEST]);
    equal((await this.server.convert("<p>x")).status, 401);
    equal((await this.server.post("{}", key("app"), { type: "text/plain" })).status, 415);
    equal(this.renderer.requests, []);
  }

  @deviates("signal checks in a gateway")
  async test_signal_options_are_left_to_the_renderer() {
    for (const options of [{ waitForSignal: " " }, { waitForSignal: "x", waitTimeoutSeconds: -5 }])
      await this.part(options, async () => this.assertRelayed(await this.convert({ options: options })));
  }

  async test_the_tenant_is_resolved_before_the_body() {
    equal((await this.server.post("{", key("nobody"))).status, 403);
    const response = await this.server.post("{", key("multi"));
    equal(response.json().detail, `Name the product tenant in the ${TENANT} header.`);
  }

  async test_it_starts_no_browser() {
    await this.convert();
    equal(await this.server.browser(), null);
    equal((await this.server.processes()).filter((p) => p.command.includes("chrome")), []);
  }

  async test_there_are_no_tenant_endpoints_without_provisioning() {
    const response = await this.server.request("DELETE", "/tenants/my-one", { headers: key("maker") });
    assertProblem(response, 404, "InvalidRequest", "Not Found");
  }
}

export class AnswerTests extends GatewayCase {
  override readonly settings = { MaxPdfBytes: 200_000, RendererTimeout: "00:00:15" };
  override cost = 12;

  async test_a_large_pdf_streams_through() {
    const body = Buffer.concat([Buffer.from("%PDF-"), randomBytes(150_000)]);
    this.renderer.on.acme = pdfInChunks(...range(0, body.length, 7000).map((start) => body.subarray(start, start + 7000)));
    this.assertRelayed(await this.convert(), body);
  }

  async test_the_pdf_is_relayed_as_it_arrives() {
    const more = Promise.withResolvers<void>();
    this.renderer.on.acme = async (_, peer) => {
      peer.send(pdfHead(...CHUNKED), chunk(PDF));
      await more.promise;
      return Buffer.concat([chunk("rest"), LAST_CHUNK]);
    };
    const connection = this.start(this.server, "<p>x", {}, key("app"));
    const response = await connection.readHead(); // before the renderer has finished
    more.resolve();
    equal(response.status, 200);
    equal(String((await connection.readBody(response)).body), `${PDF}rest`);
  }

  async test_a_first_chunk_shorter_than_the_signature() {
    this.renderer.on.acme = pdfInChunks(...PDF.toString("latin1"));
    this.assertRelayed(await this.convert());
  }

  async test_a_200_that_is_not_a_pdf() {
    await this.each({
      HTML: reply(200, "<h1>hi</h1>", "text/html"),
      "a PDF under another type": reply(200, PDF, "application/octet-stream"),
      "a PDF without a type": reply(200, PDF, null),
      "something else under its type": pdfReply("<h1>not a pdf</h1>"),
      "too short": pdfReply("%PDF"),
      empty: pdfReply(""),
      "an empty chunked body": pdfInChunks(),
      "no framing": Buffer.concat([pdfHead(), PDF]),
    }, async (answer) => {
      this.renderer.on.acme = answer;
      assertProblem(await this.convert(), 500, "RenderFailed", FAILED, NOT_A_PDF);
    });
  }

  async test_the_type_may_have_parameters() {
    this.renderer.on.acme = reply(200, PDF, "Application/PDF; x=y");
    this.assertRelayed(await this.convert());
  }

  async test_a_pdf_over_the_limit() {
    const body = Buffer.from(`%PDF-${"x".repeat(199_995)}`);
    this.renderer.on.acme = pdfReply(body);
    this.assertRelayed(await this.convert(), body);
    this.renderer.on.acme = pdfReply(`${body}x`);
    const detail = "The PDF is larger than the gateway relays.";
    assertProblem(await this.convert(), 500, "RenderFailed", FAILED, detail);
    // Found out only on the way, it breaks the response.
    this.renderer.on.acme = pdfInChunks(body, "x".repeat(100));
    await this.assertBroken();
  }

  /** The caller sees a 200 that breaks off, or no response at all, but never a whole one. */
  async assertBroken() {
    const response = await this.convert().catch((error) => {
      if (!(error instanceof NoResponse)) throw error;
    });
    if (!response) return;
    equal(response.status, 200);
    ok(!response.complete, "a PDF cut short must not look complete");
  }

  async test_a_pdf_cut_short() {
    const large = Buffer.from(PDF.toString().repeat(2000));
    await this.each({
      "between chunks": Buffer.concat([pdfHead(...CHUNKED), chunk(large)]),
      "within a chunk": Buffer.concat([pdfHead(...CHUNKED), chunk(PDF), Buffer.from("ffff\r\nabc")]),
      "before its length": Buffer.concat([pdfHead("Content-Length", "90000"), large]),
    }, async (answer) => {
      this.renderer.on.acme = answer;
      await this.assertBroken();
    });
  }

  async test_a_pdf_cut_short_before_its_signature() {
    this.renderer.on.acme = Buffer.concat([pdfHead("Content-Length", "900"), Buffer.from("%P")]);
    assertUnavailable(await this.convert(), "The tenant's renderer broke off the PDF.");
  }

  async test_errors_of_the_renderer() {
    const rejected = "The tenant's renderer rejected the request.";
    const failed = "The tenant's renderer could not convert the document.";
    const late = "The tenant's renderer did not finish the conversion in time.";
    const large = "The document is larger than the tenant's renderer accepts once encoded for it. Emoji and other characters " +
      "outside the Basic Multilingual Plane count up to three times their size; send a smaller document.";
    const [invalid, signal, denied] = [[400, "InvalidRequest", INVALID], [422, "SignalTimeout", NO_SIGNAL], [422, "PolicyDenied", DENIED]] as const;
    const [down, broken] = [[503, "BrowserUnavailable", UNAVAILABLE], [500, "RenderFailed", FAILED]] as const;
    const proxy = "application/json; charset=utf-8";
    for (const [answer, [status, kind, title], detail] of [
      [problem(400, "InvalidRequest", "Bad 'x'."), invalid, "Bad 'x'."],
      [problem(422, "SignalTimeout", "Never called."), signal, "Never called."],
      [problem(422, "PolicyDenied", "An asset."), denied, "An asset."],
      [problem(400, "InvalidRequest"), invalid, rejected],
      [problem(422, "SignalTimeout"), signal, "The document did not signal that it was ready."],
      [problem(422, "PolicyDenied"), denied, "The document violates the rendering policy."],
      [problem(500, "RenderFailed", "/opt/internal"), broken, failed],
      [problem(503, "BrowserUnavailable", "internal"), down, DOWN],
      [problem(504, "Timeout", "internal"), [504, "Timeout", LATE], late],
      [problem(401, "Unauthorized", "internal"), down, DOWN], [problem(403, "Forbidden"), down, DOWN],
      [problem(403), down, DOWN], [reply(401, "", "text/plain"), down, DOWN],
      [problem(400, "Unauthorized"), down, DOWN],
      [problem(400, "Canceled", "x"), broken, failed], [problem(400, "Bogus", "x"), broken, failed],
      [problem(400, "invalidrequest", "x"), broken, failed], [problem(400, 1), broken, failed],
      [reply(400, "not json"), broken, failed], [reply(400, "[]"), broken, failed],
      [reply(502, "upstream", "text/plain"), down, DOWN], [reply(500, "", null), down, DOWN],
      [problem(503), down, DOWN],
      [reply(404, "<h1>", "text/html"), broken, failed], [reply(204, "", null), broken, failed],
      [problem(413, "InvalidRequest", "internal"), invalid, large], [reply(413, "", null), invalid, large],
      // Under another type, a problem is not believed.
      [reply(400, { kind: "InvalidRequest", detail: "x" }, "application/json"), broken, failed],
      // The sandbox platform's own answers.
      [reply(403, { error: "Sandbox is not running" }, proxy), down, "The tenant's renderer is not running."],
      [reply(404, { error: "Not found" }, proxy), down, DOWN],
      [reply(403, { error: "x", errorCode: "IpAccessDenied" }, proxy), down, DOWN],
      [reply(403, { error: "other" }, proxy), broken, failed],
      [reply(404, { error: "Not found" }), broken, failed],
    ] as const)
      await this.part(answer.toString(), async () => {
        this.renderer.requests = [];
        this.renderer.on.acme = Buffer.from(answer.toString("latin1").replace("\r\n\r\n", "\r\nRetry-After: 3600\r\n\r\n"), "latin1");
        const retryAfter = kind === "BrowserUnavailable" ? 5 : undefined;
        assertProblem(await this.convert(), status, kind, title, detail, { retryAfter });
        equal(this.renderer.requests.length, 1);
      });
  }

  async test_a_detail_is_cleaned_and_cut() {
    for (const [detail, expected] of [
      ["a\0b\x1b[31mc\r\nd", "ab[31mcd"], ["  \u202eleft\u200b ", "left"], ["x".repeat(600), "x".repeat(512)],
      ["x".repeat(511) + "\u{1f600}", "x".repeat(511)], ["\n\t", "The tenant's renderer rejected the request."],
      ["\u00e9 \u{1f600}", "\u00e9 \u{1f600}"],
    ] as const)
      await this.part(JSON.stringify(detail.slice(0, 20)), async () => {
        this.renderer.on.acme = problem(400, "InvalidRequest", detail);
        assertInvalid(await this.convert(), expected);
      });
  }

  async test_text_that_is_not_valid_counts_as_missing() {
    const rejected = "The tenant's renderer rejected the request.";
    this.renderer.on.acme = reply(400, '{"kind":"InvalidRequest","detail":"\\ud800"}');
    assertInvalid(await this.convert(), rejected);
    this.renderer.on.acme = reply(400, Buffer.from('{"kind":"InvalidRequest","detail":"\u00ff\u00fe"}', "latin1"));
    includes([400, 500], (await this.convert()).status);
    this.renderer.on.acme = reply(400, '{"kind":"\\ud800","detail":"x"}');
    equal((await this.convert()).status, 500);
  }

  async test_an_error_body_is_read_up_to_sixteen_kibibytes() {
    const padded = (size: number) => {
      const start = '{"kind":"InvalidRequest","detail":"kept","x":"', end = '"}';
      return reply(400, start + "x".repeat(size - start.length - end.length) + end);
    };

    this.renderer.on.acme = padded(16384);
    assertInvalid(await this.convert(), "kept");
    this.renderer.on.acme = padded(16385);
    equal((await this.convert()).status, 500);
  }

  async test_a_redirect_is_not_followed() {
    for (const status of [301, 302, 307, 308])
      await this.part(status, async () => {
        this.renderer.requests = [];
        const headers: Headers = [["Location", this.renderer.url("elsewhere")]];
        this.renderer.on.acme = reply(status, "", null, headers);
        equal((await this.convert()).json().kind, "RenderFailed");
        equal(this.renderer.requests.map((r) => r.path), ["/acme/convert"]);
      });
  }

  async test_a_renderer_that_hangs_up() {
    this.renderer.on.acme = () => {};
    assertUnavailable(await this.convert(), UNREACHED);
    equal(this.renderer.requests.length, 1);
  }

  async test_a_busy_renderer_is_asked_again() {
    for (const busy of [problem(503, "Busy"), problem(429, "Busy"), reply(429, "slow down", "text/plain")])
      await this.part(busy.toString(), async () => {
        this.renderer.requests = [];
        this.renderer.on.acme = [busy, busy, pdfReply()];
        const started = clock();
        this.assertRelayed(await this.convert());
        atLeast(clock() - started, 0.2); // two pauses of 100 to 500 ms
        equal(this.renderer.requests.length, 3);
        equal(new Set(this.renderer.requests.map(({ body }) => String(body))).size, 1);
      });
  }

  async test_a_renderer_that_stays_busy() {
    this.renderer.on.acme = problem(503, "Busy", "internal");
    this.assertBusy(await this.convert(), "The tenant's renderer is busy. Retry later.");
    equal(this.renderer.requests.length, 9);
  }

  async test_a_caller_that_leaves_cancels_the_renderers_request() {
    const canceled: boolean[] = [];
    this.renderer.on.acme = async (_, peer) => void canceled.push(await peer.closedWithin(10));
    const connection = this.start(this.server, "<p>x", {}, key("app"));
    await this.renderer.waitFor("acme");
    connection.close();
    await waitFor("the end of the renderer's request", () => canceled.length);
    equal(canceled, [true]);
  }
}

export class RendererTimeoutTests extends GatewayCase {
  override readonly settings = { RendererTimeout: "00:00:02" };

  async test_before_the_first_byte() {
    this.renderer.on.acme = async (_, peer) => void (await peer.closedWithin(10));
    const started = clock();
    const response = await this.convert();
    const elapsed = clock() - started;
    atLeast(elapsed, 2);
    below(elapsed, 15);
    const detail = "The tenant's renderer did not finish the conversion in time.";
    assertProblem(response, 504, "Timeout", LATE, detail);
  }

  async test_after_the_first_byte() {
    this.renderer.on.acme = async (_, peer) => {
      peer.send(pdfHead(...CHUNKED), chunk(PDF.toString().repeat(100)));
      await peer.closedWithin(10);
    };
    const response = await this.convert();
    equal([response.status, response.complete], [200, false]);
  }

  async test_a_busy_renderer_past_the_deadline() {
    this.renderer.on.acme = async () => {
      await sleep(0.6);
      return problem(503, "Busy");
    };
    equal((await this.convert()).status, 504);
  }
}

export class UnreachableRendererTests extends Case {
  override cost = 12;

  async test_a_refused_connection_and_a_stalled_handshake() {
    const silent = net.createServer(() => {}).listen(0, bindAddress());
    this.cleanup(() => silent.close());
    await once(silent, "listening");
    const renderers = {
      refused: { Url: "http://127.0.0.1:9" }, unknown: { Url: "http://nowhere.invalid" },
      stalled: { Url: `https://${target.host}:${(silent.address() as net.AddressInfo).port}` },
    };
    const server = await this.serve(gatewayEnv(renderers, { app: Object.keys(renderers) }));
    for (const [name, least] of [["refused", 0], ["unknown", 0], ["stalled", 9]] as const)
      await this.part(name, async () => {
        const started = clock();
        const response = await server.convert("<p>x", {}, [...key("app"), ...tenant(name)]);
        atLeast(clock() - started, least);
        assertUnavailable(response, UNREACHED);
      });
  }
}

export class TenantLimitTests extends GatewayCase {
  override readonly renderers = { wide: {}, narrow: { MaxConcurrentRequests: 4 }, single: { MaxConcurrentRequests: 1 } };
  override readonly callers = { app: ["wide", "narrow", "single"], other: ["wide"], few: ["wide", "narrow"] };
  override readonly settings = { MaxConcurrentRequestsPerTenant: 3, Replicas: 2 };

  /** Fills the tenant's limit, checks that one more is refused, and frees it again. */
  async fill(name: string, count: number, callers = ["app"]) {
    const release = Promise.withResolvers<void>();
    this.renderer.on[name] = async () => {
      await release.promise;
      return pdfReply();
    };
    const connections = range(count).map((n) =>
        this.start(this.server, "<p>x", {}, [...key(callers[n % callers.length]!), ...tenant(name)]));
    try {
      await this.renderer.waitFor(name, count);
      for (const caller of callers) this.assertBusy(await this.convert({ headers: tenant(name), caller }), CROWDED);
      equal(this.renderer.to(name).length, count);
    } finally {
      release.resolve();
    }
    for (const connection of connections) this.assertRelayed(await connection.readResponse());
    await waitFor("a free slot", async () => (await this.convert({ headers: tenant(name) })).status === 200);
  }

  async test_the_gateways_limit_holds_across_callers() {
    await this.fill("wide", 3, ["app", "other"]);
  }

  async test_a_replica_admits_its_share_of_what_the_renderer_does() {
    await this.fill("narrow", 2);
  }

  async test_the_share_is_at_least_one() {
    await this.fill("single", 1);
  }
}

/** Records read from files, which other processes write. */
export class FileRecordTests extends Case {
  override cost = 14;

  renderer!: FakeRenderer;
  readonly records = new Records();

  async open(settings: Env) {
    this.renderer = await FakeRenderer.open();
    this.cleanup(() => this.renderer.close());
    this.cleanup(() => this.records.close());
    const callers = { app: ["acme", "beta", "gone"], maker: ["my-"] };
    this.records.server = await this.serve(gatewayEnv(this.records, callers, settings, [CONVERT, DIAGNOSTICS]));
    return this.records.server;
  }

  async convert(server: Server, name: string, caller: string = "app") {
    return await server.convert("<p>x", {}, [...key(caller), ...tenant(name)]);
  }

  async test_records_are_read_when_needed() {
    const server = await this.open({ Records__CacheDuration: "00:00:00" });
    assertUnavailable(await this.convert(server, "acme"), NO_RENDERER);
    await this.records.put("acme", this.renderer.url("first"));
    assertConverted(await this.convert(server, "acme"));
    equal(this.renderer.requests.at(-1)!.header("x-reports-api-key"), secret("acme"));
    await this.records.put("acme", this.renderer.url("second") + "/", { sandboxId: "s-1", maxConcurrentRequests: 8 });
    assertConverted(await this.convert(server, "acme"));
    equal(this.renderer.requests.map((r) => r.path), ["/first/convert", "/second/convert"]);
    await this.records.put("my-app", this.renderer.url("third"));
    assertConverted(await this.convert(server, "my-app", "maker"));
    await this.records.remove("acme");
    assertUnavailable(await this.convert(server, "acme"), NO_RENDERER);
  }

  async test_a_damaged_record_fails_only_its_tenant() {
    const server = await this.open({ Records__CacheDuration: "00:00:00" });
    await this.records.put("beta", this.renderer.url("beta"));
    const good = { tenantId: "acme", url: "https://renderer.test", apiKey: "a.b" };
    await this.each({
      "no JSON": "{", empty: "", null: "null", "nothing in it": "{}",
      "another tenant's": JSON.stringify({ ...good, tenantId: "beta" }),
      "a file URL": JSON.stringify({ ...good, url: "file:///etc/passwd" }),
      "no key": JSON.stringify({ ...good, apiKey: "" }),
      "no concurrency": JSON.stringify({ ...good, maxConcurrentRequests: 0 }),
    }, async (text) => {
      await this.records.write("acme", text);
      assertUnavailable(await this.convert(server, "acme"), NO_DIRECTORY);
      equal((await server.get("/health/ready")).status, 200);
    });
    await this.each({ "a query": { url: "http://renderer.test?x" }, "a key with a space": { apiKey: "a b" } }, async (changes) => {
      await this.records.write("acme", JSON.stringify({ ...good, ...changes }));
      assertUnavailable(await this.convert(server, "acme"), DOWN);
    });
    assertConverted(await this.convert(server, "beta"));
  }

  async test_records_are_cached() {
    const server = await this.open({ Records__CacheDuration: "00:10:00" });
    await this.records.put("acme", this.renderer.url("old"));
    assertConverted(await this.convert(server, "acme"));
    await this.records.put("acme", this.renderer.url("new"));
    assertConverted(await this.convert(server, "acme"));
    equal(this.renderer.requests.map((r) => r.path), ["/old/convert", "/old/convert"]);
    // A renderer that rejects the credential, or that the platform no longer finds, is looked up again.
    for (const refusal of [problem(401, "Unauthorized"), reply(404, { error: "Not found" }, "application/json")])
      await this.part(refusal.toString(), async () => {
        this.renderer.on.old = refusal;
        await this.records.put("acme", this.renderer.url("old"));
        await waitFor("the refusal", async () => (await this.convert(server, "acme")).status === 503);
        await this.records.put("acme", this.renderer.url("new"));
        assertConverted(await this.convert(server, "acme"));
        this.renderer.on.new = [problem(401, "Unauthorized"), pdfReply()];
        await this.records.put("acme", this.renderer.url("old"));
        equal((await this.convert(server, "acme")).status, 503);
        this.renderer.on = {};
      });
  }

  async test_a_missing_record_is_remembered_for_five_seconds() {
    const server = await this.open({ Records__CacheDuration: "00:10:00" });
    const started = clock();
    assertUnavailable(await this.convert(server, "gone"), NO_RENDERER);
    await this.records.put("gone", this.renderer.url("gone"));
    assertUnavailable(await this.convert(server, "gone"), NO_RENDERER);
    await waitFor("the new record", async () => (await this.convert(server, "gone")).status === 200, { timeout: 15 });
    atLeast(clock() - started, 4.5);
  }

  async test_new_tenants_have_a_budget() {
    const server = await this.open({ MaxNewTenantLookupsPerCallerPerSecond: 2 });
    await this.records.put("my-known", this.renderer.url("known"));
    assertConverted(await this.convert(server, "my-known", "maker"));
    const connections = range(12).map((n) => this.start(server, "<p>x", {}, [...key("maker"), ...tenant(`my-new-${n}`)]));
    const details = await Promise.all(connections.map((connection) => connection.readResponse()));
    const spent = details.filter((r) => r.json().kind === "Busy");
    atLeast(spent.length, 6);
    below(spent.length, 12);
    const detail = "The caller named more new tenants than the gateway looks up per second. Retry later.";
    assertProblem(spent[0]!, 503, "Busy", BUSY, detail, { retryAfter: 1 });
    // Known tenants and other callers' listed ones cost nothing.
    assertConverted(await this.convert(server, "my-known", "maker"));
    assertUnavailable(await this.convert(server, "gone"), NO_RENDERER);
  }

  async test_a_directory_others_may_write_to_is_refused() {
    const server = await this.open({ Records__CacheDuration: "00:00:00" });
    await this.records.put("acme", this.renderer.url("acme"));
    assertConverted(await this.convert(server, "acme"));
    await this.records.run("chmod 777 .");
    assertUnavailable(await this.convert(server, "acme"), NO_DIRECTORY);
    const env = gatewayEnv(this.records, { app: ["acme"] }, {}, [CONVERT, DIAGNOSTICS]);
    const fresh = this.records.server = await this.serve(env, { ready: false });
    await this.records.run("chmod 777 .");
    equal((await fresh.get("/health/ready")).status, 503);
    equal((await fresh.get("/health/live")).status, 200);
    const report = await fresh.get("/health/details", key("app"));
    equal(report.status, 503);
    const check = report.json().checks.renderer_records;
    equal(check.status, "Unhealthy");
    matches(check.description, /^The renderer record store did not answer \(\w+\)\.$/);
  }
}

export class GatewayHealthTests extends Case {
  async test_the_configuration_store_is_always_ready() {
    const server = await this.serve(gatewayEnv({ acme: { Url: "http://renderer.test" } }, { app: ["acme"] }, {}, [CONVERT, DIAGNOSTICS]));
    for (const path of ["/health/live", "/health/ready"]) equal((await server.get(path)).json(), { status: "Healthy" });
    equal((await server.get("/health/details")).status, 401);
    equal((await server.get("/health/details", key("app"))).json(), {
      status: "Healthy",
      checks: { renderer_records: {
        status: "Healthy", description: "The renderers are listed in configuration.",
      } },
    });
  }

  async test_a_renderers_failures_do_not_make_the_gateway_unready() {
    const renderer = await FakeRenderer.open();
    this.cleanup(() => renderer.close());
    renderer.on.acme = problem(500, "RenderFailed");
    const server = await this.serve(gatewayEnv({ acme: { Url: renderer.url("acme") } }, { app: ["acme"] }));
    for (const _ of range(5)) equal((await server.convert("<p>x", {}, key("app"))).status, 500);
    equal((await server.get("/health/ready")).status, 200);
  }
}

export function provisioningEnv(url: string): Env {
  const settings = { Mode: "OnDemand", Url: url, ApiKey: "gateway.provisioning-secret" };
  return Object.fromEntries(Object.entries(settings).map(([name, value]) => [`${GATEWAY}Provisioning__${name}`, value]));
}

/** The provisioning service's refusal, with the seconds to wait. */
const limit = (seconds: number) => reply(429, { kind: "RateLimited" }, undefined, [["Retry-After", String(seconds)]]);

/** Renderers created and deleted on demand, through a fake provisioning service. */
export class ProvisioningTests extends Case {
  override cost = 8;

  /** Also the provisioning service, under /tenants. */
  fake!: FakeRenderer;
  readonly records = new Records();

  override async setUp() {
    this.fake = await FakeRenderer.open();
    this.cleanup(() => this.fake.close());
    this.cleanup(() => this.records.close());
    const callers = { app: ["my-", "listed"], plain: ["your-"] };
    this.server = await this.serve({
      ...gatewayEnv(this.records, callers, { Records__CacheDuration: "00:10:00" }, [CONVERT, TENANTS]),
      ...provisioningEnv(this.fake.url("").slice(0, -1)),
      ReportsServer__Authentication__ApiKeys__1__Permissions__1: null,
    });
    this.records.server = this.server;
  }

  override beforeEach() {
    this.fake.forget();
    this.fake.on.tenants = this.create;
  }

  readonly create = async (request: Request) => {
    const name = request.path.split("/")[2]!;
    await this.records.put(name, this.fake.url(name));
    return reply(201, { tenantId: name, created: true }, "application/json");
  };

  async convert(name: string) {
    return await this.server.convert("<p>x", {}, [...key("app"), ...tenant(name)]);
  }

  async delete(name: string, caller: string = "app") {
    return await this.server.request("DELETE", `/tenants/${name}`, { headers: key(caller) });
  }

  calls() {
    return this.fake.to("tenants").map((r) => [r.method, r.path]);
  }

  async test_the_first_conversion_creates_the_renderer() {
    assertConverted(await this.convert("my-first"));
    equal(this.calls(), [["PUT", "/tenants/my-first/renderer"]]);
    const call = this.fake.to("tenants")[0]!;
    equal(call.header("x-reports-api-key"), "gateway.provisioning-secret");
    equal(call.header("traceparent"), null);
    assertConverted(await this.convert("my-first"));
    equal(this.calls().length, 1);
  }

  async test_conversions_at_once_share_the_creation() {
    const hold = Promise.withResolvers<void>();
    this.fake.on.tenants = async (request) => {
      await hold.promise;
      return this.create(request);
    };
    const connections = range(4).map((_) => this.start(this.server, "<p>x", {}, [...key("app"), ...tenant("my-shared")]));
    await this.fake.waitFor("tenants");
    await sleep(0.3);
    hold.resolve();
    for (const connection of connections) assertConverted(await connection.readResponse());
    equal(this.calls().length, 1);
  }

  async test_a_renderer_the_platform_lost_is_replaced_once() {
    await this.records.put("my-lost", this.fake.url("old"));
    this.fake.on.old = reply(404, { error: "Not found" }, "application/json");
    assertConverted(await this.convert("my-lost"));
    equal(this.calls(), [["PUT", "/tenants/my-lost/renderer"]]);
    await this.records.put("my-lost2", this.fake.url("old"));
    this.fake.on.tenants = reply(200, { tenantId: "my-lost2", created: false }, "application/json");
    assertProblem(await this.convert("my-lost2"), 503, "BrowserUnavailable", UNAVAILABLE, DOWN, { retryAfter: 5 });
    equal(this.calls().length, 2);
  }

  async test_a_listed_tenant_is_never_created() {
    assertProblem(await this.convert("listed"), 503, "BrowserUnavailable", UNAVAILABLE, NO_RENDERER, { retryAfter: 5 });
    equal(this.calls(), []);
  }

  async test_refused_creations() {
    const quota = "The renderer quota of the tenant's prefix is full. Delete tenants that are no longer used, " +
      "or ask the operator to raise the quota.";
    const failed = "The tenant's renderer could not be created.";
    const limited = "The provisioning service is at its rate limit. Retry later.";
    for (const [number, [answer, kind, detail, retryAfter]] of ([
      [problem(403, "NotAllowed"), "BrowserUnavailable", DOWN, 5],
      [problem(409, "QuotaExceeded"), "BrowserUnavailable", quota, 5],
      [problem(409, "Disabled"), "BrowserUnavailable", "The tenant's renderer is not running.", 5],
      [problem(500, "Failed", "internal"), "BrowserUnavailable", failed, 5],
      [problem(418, "Other"), "BrowserUnavailable", failed, 5],
      [reply(200, "hello", "text/plain"), "BrowserUnavailable", failed, 5],
      [reply(200, { tenantId: "my-another" }, "application/json"), "BrowserUnavailable", failed, 5],
      [reply(302, "", null, [["Location", this.fake.url("elsewhere")]]), "BrowserUnavailable", failed, 5],
      [limit(7), "Busy", limited, 7],
      [limit(600), "Busy", limited, 60],
      [limit(0), "Busy", limited, 1],
      [problem(429, "RateLimited"), "Busy", limited, 1],
    ] as const).entries())
      await this.part(answer.toString(), async () => {
        this.fake.on.tenants = answer;
        const title = kind === "Busy" ? BUSY : UNAVAILABLE;
        assertProblem(await this.convert(`my-no-${number}`), 503, kind, title, detail, { retryAfter });
      });
    equal(this.fake.to("elsewhere"), []);
  }

  async test_deleting_a_tenant() {
    assertConverted(await this.convert("my-leaving"));
    await this.records.remove("my-leaving");
    this.fake.on.tenants = reply(204, "", null);
    const response = await this.delete("my-leaving");
    equal([response.status, String(response.body)], [204, ""]);
    equal(this.calls().at(-1)!, ["DELETE", "/tenants/my-leaving/renderer"]);
    // The record is forgotten: the next conversion creates a renderer again.
    this.fake.on.tenants = this.create;
    assertConverted(await this.convert("my-leaving"));
    equal(this.calls().at(-1)!, ["PUT", "/tenants/my-leaving/renderer"]);
  }

  async test_who_may_delete_what() {
    assertUnauthorized(await this.server.request("DELETE", "/tenants/my-x"), "ReportsApiKey");
    assertForbidden(await this.delete("your-x", "plain"));
    assertForbidden(await this.delete("listed"), (
      "The tenant is listed in the gateway's configuration, so the operator manages its renderer. " +
        "Only tenants under the caller's tenant prefixes can be deleted."
    ));
    for (const name of ["your-x", "my-", "other"])
      await this.part(name, async () => {
        assertForbidden(await this.delete(name), "The tenant is not under one of the caller's tenant prefixes.");
      });
    for (const name of ["UPPER", "a_b", "x".repeat(64), "-a"])
      await this.part(name, async () => {
        assertProblem(
          await this.delete(name), 400, "InvalidRequest", "The tenant ID is invalid.",
          "A tenant ID is 1 to 63 lowercase letters, digits, and hyphens, starting with a letter or digit.",
        );
      });
    const response = await this.server.get("/tenants/my-x", key("app"));
    assertProblem(response, 405, "InvalidRequest", "Method Not Allowed");
    equal(this.calls(), []);
  }

  async test_refused_deletions() {
    const title = "The tenant's renderer could not be deleted.";
    for (const [answer, status, kind, detail, retryAfter] of [
      [problem(409, "Disabled"), 409, "InvalidRequest", "The operator disabled the tenant's renderer. The operator must " +
          "enable or delete it before the tenant can be deleted.", undefined],
      [problem(403, "NotAllowed"), 503, "BrowserUnavailable", DOWN, 5],
      [problem(500, "Failed"), 503, "BrowserUnavailable", title, 5],
      [limit(9), 503, "Busy",
        "The provisioning service is at its rate limit. Retry later.", 9],
    ] as const)
      await this.part(answer.toString(), async () => {
        this.fake.on.tenants = answer;
        assertProblem(await this.delete("my-x"), status, kind, title, detail, { retryAfter });
      });
  }

  async test_deletions_at_once_are_limited() {
    const hold = Promise.withResolvers<void>();
    this.fake.on.tenants = async () => {
      await hold.promise;
      return reply(204, "", null);
    };
    const connections = ["my-a", "my-b"].map((name) => {
      const connection = this.closing(this.server.connect());
      connection.sendRequest("DELETE", `/tenants/${name}`, key("app"));
      return connection;
    });
    await this.fake.waitFor("tenants", 2);
    assertProblem(
      await this.delete("my-c"), 503, "Busy", "The tenant's renderer could not be deleted.",
      "The caller's in-flight deletion limit was reached. Retry later.", { retryAfter: 1 }
    );
    hold.resolve();
    for (const connection of connections) equal((await connection.readResponse()).status, 204);
  }
}
