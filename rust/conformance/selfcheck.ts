#!/usr/bin/env bun
/**
 * Checks that the suite can fail: breaks the server under test on purpose, one way at a time.
 *
 * Each line below is a defect and the tests that must notice it. The defects are put in from outside, by a proxy that
 * damages the traffic (suite/faults.ts) or by a setting that turns a feature off or changes a limit. A named test that
 * still passes is an error here. So is one that fails behind a proxy that damages nothing, since its failure would prove
 * nothing.
 *
 * What the two servers do differently is checked with --other, an image of the other server: passed off as this one, it
 * must fail every test that expects something else of it.
 */

import { join } from "node:path";
import { parseArgs } from "node:util";
import { clock, parallel } from "./suite/tools.ts";

const LIMITS = "ReportsServer__Limits__", ENGINE = "ReportsEngine__";

/** What is broken, the arguments that break it, tests that must fail, and the server if the other one is no better. */
type Defect = [what: string, options: string[], tests: string[], only?: "rust"];
const DEFECTS: Defect[] = [
  ["a 400 becomes a 422", ["--fault", "status"], ["BodyTests.test_blank_html", "SignalTests.test_a_blank_name"]],
  ["another Retry-After", ["--fault", "retry-after"],
   ["QueueTests.test_no_queue", "CallerLimitTests.test_a_callers_own_limit", "MissingBrowserTests.test_an_executable"]],
  ["no Content-Disposition", ["--fault", "disposition"], ["SuccessTests.test_answers_the_pdf"]],
  ["no WWW-Authenticate", ["--fault", "challenge"], ["ApiKeyTests.test_a_missing_key", "JwtTests.test_no_token"]],
  ["no Allow", ["--fault", "allow"], ["RouteTests.test_other_methods_on_convert"]],
  ["problems as plain JSON", ["--fault", "problem-type"], ["RouteTests.test_unknown_paths"]],
  ["a PDF without its last chunk", ["--fault", "truncate"],
   ["SuccessTests.test_answers_the_pdf", "RoutingTests.test_the_pdf_is_relayed"]],
  ["a PDF sent whole", ["--fault", "buffer"], ["SuccessTests.test_streams_with_chunked", "SuccessTests.test_a_large_pdf"]],
  ["another kind", ["--fault", "kind"], ["BodyTests.test_a_body_that_is_not_a_request"]],
  ["a malformed trace ID", ["--fault", "trace"], ["RouteTests.test_unknown_paths"]],
  ["another health status", ["--fault", "health"], ["HealthTests.test_probes", "GatewayHealthTests.test_the_configuration"]],
  ...Object.entries({
    orientation: "PdfOptionTests.test_orientation", paperSize: "PdfOptionTests.test_paper_sizes",
    paperWidth: "PdfOptionTests.test_a_custom_size", margins: "PdfOptionTests.test_margins",
    bottom: "PdfOptionTests.test_right_and_bottom", right: "PdfOptionTests.test_right_and_bottom",
    printBackground: "PdfOptionTests.test_print_background", scale: "PdfOptionTests.test_scale",
    headerTemplate: "PdfOptionTests.test_header_and_footer", footerTemplate: "PdfOptionTests.test_header_and_footer",
    displayHeaderFooter: "PdfOptionTests.test_header_and_footer", pageRanges: "PdfOptionTests.test_page_ranges",
    preferCSSPageSize: "PdfOptionTests.test_css_page_size", generateTaggedPdf: "PdfOptionTests.test_tagging",
    waitForSignal: "SignalTests.test_waits_until", waitTimeoutSeconds: "SignalTests.test_never_called",
  }).map(([option, test]): Defect => [`${option} is ignored`, ["--rewrite", `"${option}"=>"${option.slice(0, -1)}_"`], [test]]),
  ["the network policy is off", ["-e", `${ENGINE}Network__Mode=Unrestricted`],
   ["DisabledTests.test_external_resources", "DisabledTests.test_channels", "AllowListTests.test_every_other_origin",
   "NetworkLimitTests.test_the_size_of_one", "PrivateAddressTests.test_private"]],
  ["the policy allows nothing", ["-e", `${ENGINE}Network__Mode=Disabled`], ["AllowListTests.test_the_listed_origin"]],
  ["no limit per caller", ["-e", `${LIMITS}MaxConcurrentRequestsPerCaller=60`], ["CallerLimitTests.test_the_default_of_four"]],
  ["no limit across callers", ["-e", "ReportsServer__MaxConcurrentRequests=999"], ["CallerLimitTests.test_the_servers_limit"]],
  ["a longer deadline", ["-e", "ReportsServer__Callers__0__Limits__RequestTimeout=00:00:18"],
   ["DeadlineTests.test_a_deadline_before"]],
  ["a queue without end", ["-e", `${ENGINE}Concurrency__MaxQueueLength=100`], ["QueueTests.test_a_full_queue", "QueueTests.test_no_queue"]],
  ["no queueing", ["-e", `${ENGINE}Concurrency__MaxQueueLength=0`], ["QueueTests.test_turns_come"]],
  ["too many at once", ["-e", `${ENGINE}Concurrency__MaxConcurrentConversions=5`],
   ["QueueTests.test_conversions_run_side", "QueueTests.test_turns_come"]],
  ["a larger body limit", ["-e", `${LIMITS}MaxRequestBodyBytes=20000000`], ["AdmittedBodyTests.test_ten_mebibytes"]],
  ["no sandbox", ["-e", `${ENGINE}Browser__NoSandbox=true`], ["BrowserProcessTests.test_the_sandbox"]],
  ["no drain at shutdown", ["-e", `${ENGINE}Browser__ShutdownTimeout=00:00:00`, "-e", "HostOptions__ShutdownTimeout=00:00:00.1"],
   ["ShutdownTests.test_a_running_conversion"]],
  ["the engine in place of the gateway", ["-e", "ReportsServer__Mode=Integrated"],
   ["RoutingTests.test_which_tenant", "RoutingTests.test_it_starts_no_browser", "AnswerTests.test_a_pdf_cut_short"]],
  ["records cached for ever", ["-e", "ReportsServer__Gateway__Records__CacheDuration=01:00:00"], ["FileRecordTests.test_records_are_read"]],
  ...[
    ["'font-family:f'", "'font-family:g'", "test_text_and_fonts"], ["image/svg+xml", "image/svg-xml", "test_images_and_drawings"],
    ["loading=lazy", "src=x:      ", "test_images_nobody_scrolled_to"],
    ["content-visibility:auto", "display:none;x:12345678", "test_content_that_is_drawn_when_seen"],
    ["1ms forwards", "1ms paused  ", "test_animations"], ["@media print", "@media xrint", "test_style_sheets_for_print"],
    ["@page", "@pagx", "test_page_rules"], ["<thead>", "<tbody>", "test_forms_and_tables"],
    ["<noscript>", "<noscripx>", "test_scripts_count_as_enabled"], ["srcdoc", "srcdox", "test_frames_and_shadows"],
  ].map(([old, now, test]): Defect => [`${old} becomes ${now}`, ["--rewrite", `${old}=>${now}`], [`ScriptFreeTests.${test}`]]),
  ["unusual page ranges are ignored", ["--rewrite", '"pageRanges"=>"pageRange_"'], ["PdfOptionTests.test_unusual_page_ranges"]],
  ["a scale of 2 becomes 3", ["--rewrite", '"scale":2=>"scale":3'], ["PdfOptionTests.test_the_last_values"]],
  ["page ranges are ignored", ["--rewrite", '"pageRanges"=>"pageRange_"'], ["RejectedOptionTests.test_pages_the_document"]],
  ["a window that does not close", ["--rewrite", "window.close=>window.focus"],
   ["DialogTests.test_a_window_that_closes", "BadDocumentTests.test_a_document_that_closes"]],
  ["a print that throws the content away", ["--rewrite", "print()=>stop(1)"], ["DialogTests.test_other_requests"]],
  ["a policy that lets everything out", ["-e", `${ENGINE}Network__Mode=Unrestricted`],
   ["DisguisedTests.test_a_script_in_disguise", "DisguisedTests.test_requests_without_a_script",
   "DisguisedTests.test_a_script_that_may"]],
  ["a policy that refuses web sockets", ["-e", `${ENGINE}Network__Mode=Disabled`], ["UnrestrictedTests.test_a_web_socket"]],
  ["a name to look up becomes a style sheet", ["--rewrite", "rel=dns-prefetch=>rel=stylesheet  "],
   ["DisguisedTests.test_what_asks_for_nothing"]],
  ["no header", ["--rewrite", '"headerTemplate"=>"headerTemplat_"'], ["DisguisedTests.test_scripts_in_a_header"]],
  ["what is no script is one", ["--rewrite", "text/x=>module"], ["DisguisedTests.test_what_is_no_script"]],
  ["no proxy that refuses requests", ["-e", `${ENGINE}Network__Mode=Unrestricted`], ["PortTests.test_the_browser_listens"]],
  ["lazy images that wait for somebody to scroll", ["-e", `${ENGINE}Browser__ExtraArguments__0=--blink-settings=lazyLoadEnabled=true`],
   ["SlowLoadingTests.test_what_is_slow"], "rust"],
  ["animations that end as they begin", ["--rewrite", "to{visibility:visible}=>to{visibility:hidden }"],
   ["MovingTests.test_what_ends", "MovingTests.test_after_a_signal"]],
  ["no limit per tenant", ["-e", "ReportsServer__Gateway__MaxConcurrentRequestsPerTenant=50"], ["TenantLimitTests.test_the_gateways_limit"]],
];

/** What the servers do differently on purpose, by module. */
const DIFFERENT = {
  test_admission: [
    "CallerLimitTests.test_whether_a_refusal", "CallerLimitTests.test_refused_requests", "DeadlineTests.test_a_steady_upload",
    "QueueTests.test_a_caller_with_many", "ConversionTimeoutTests.test_the_command_timeout",
  ],
  test_convert: ["SlowLoadingTests.test_what_is_slow", "SlowLoadingTests.test_what_never", "LargePdfTests.test_a_pdf_larger"],
  test_health: [
    "HealthTests.test_whether_signals", "BadDocumentTests.test_a_document_that_closes",
    "BadDocumentTests.test_a_page_that_crashes", "BadDocumentTests.test_a_script_without_end",
    "BadDocumentTests.test_a_signal_that_never", "BadDocumentTests.test_impossible_options", "BadDocumentTests.test_pages_that",
  ],
  test_neighbours: ["DialogTests.test_a_dialog"],
  test_network: ["AllowListTests.test_what_takes_longer"],
  test_options: [
    "PdfOptionTests.test_enormous_paper", "RejectedOptionTests.test_values_out", "RejectedOptionTests.test_numbers_that_are_not",
  ],
  test_routes: ["AcceptTests.test_errors_outside", "AcceptTests.test_errors_of_the_endpoint"],
  test_signal: ["SignalTests.test_a_long_name"],
  test_static: ["ScriptFreeTests.test_animations"],
  test_validation: ["ContentTypeTests.test_unknown_and_quoted"],
};
/** What only one of them has. */
const OWN = {
  rust: {
    test_convert: ["LargePdfTests.test_in_a_full", "LoadEventTests.test_a_load_event"], test_health: ["FrozenBrowserTests", "BrowserChecksTests", "LeftoverProfileTests"],
    test_moving: ["MovingTests.test_what_ends", "MovingTests.test_a_page_that_breaks", "MovingTests.test_after_a_signal", "MovingTests.test_a_canvas"],
    test_neighbours: ["LargeMessageTests", "MemoryTests.test_a_memory_bomb", "MemoryTests.test_a_document_that_fills", "PortTests.test_with_the_pipe"],
    test_network: ["DisabledTests.test_a_peer_connection", "AllowListTests.test_an_asset_that_the_page"], test_signal: ["LongestWaitTests"],
    test_startup: ["ServerSettingsTests.test_settings_of_the_rust_engine"],
    test_rollout: ["DrainTests", "ConnectionAgeTests"], test_security: ["SilentIssuerTests"],
  },
  dotnet: {test_health: ["HealthTests.test_failed_conversions_make", "HealthTests.test_failures_of_the_browser"]},
};

const { values } = parseArgs({
  options: {
    /** A Docker image of a server that passes the suite. */
    image: { type: "string" },
    server: { type: "string", default: "rust" },
    /** An image of the other server, to pass off as this one. */
    other: { type: "string" },
    /** Only defects whose description contains this. */
    k: { type: "string", short: "k", default: "" },
    workers: { type: "string", short: "j", default: "4" },
  },
});
const { image, server, other } = values;
if (!image || (server !== "rust" && server !== "dotnet")) {
  console.error("bun selfcheck.ts --image IMAGE [--server rust|dotnet] [--other IMAGE] [-k TEXT] [-j N]");
  process.exit(2);
}

/** The other server in this one's place: each test that knows them apart must notice. */
const impostors = [DIFFERENT, OWN[server]].flatMap((expectations) => Object.entries(expectations)).map(([module, tests]): Defect =>
  [`the other server, in ${module}`, ["--other"], tests]);

// Each run removes its containers itself when it is told to end.
const running = new Set<Bun.Subprocess>();
process.on("exit", () => running.forEach((child) => child.kill("SIGTERM")));
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, () => process.exit(130));

async function run(image: string, ...options: string[]) {
  const child = Bun.spawn(["bun", join(import.meta.dir, "run.ts"), "--server", server, "--image", image, ...options],
    { stdout: "pipe", stderr: "pipe", timeout: 300_000 });
  running.add(child);
  const [stdout, stderr, code] = await Promise.all([child.stdout.text(), child.stderr.text(), child.exited]);
  running.delete(child);
  return { stdout, stderr, code };
}

async function check([, options, tests]: Defect) {
  const wanted = listed.filter((id) => tests.some((test) => id.includes(test)));
  const patterns = wanted.flatMap((id) => ["-k", id]);
  const result = options[0] === "--other" ? await run(other!, "-j", "2", ...patterns) : await run(image!, "-j", "2", ...patterns, ...options);
  const failed = new Set(Array.from(result.stdout.matchAll(/^FAIL (\S+)/gm), ([, id]) => id));
  // A server that never starts would fail every test; that proves nothing.
  const broken = /^FAIL setUp|never answered 200/m.test(result.stdout) || !result.stdout;
  return { ...result, wanted, missed: wanted.filter((id) => !failed.has(id)), broken };
}

const started = clock();
const list = async (...options: string[]) => (await run(image, "--list", ...options)).stdout.trim().split("\n");
const listed = await list();
const everywhere = [...(await list("--server", "rust")), ...(await list("--server", "dotnet"))];
const all = [...DEFECTS, ...(other ? impostors : [])];
const unknown = all.flatMap(([, , tests]) => tests).filter((test) => !everywhere.some((id) => id.includes(test)));
if (unknown.length) throw new Error(`no test is named ${unknown}`);
// Some features only the other server has.
const selected = all.filter(([what, , tests, only = server]) =>
  what.includes(values.k) && only === server && tests.every((test) => listed.some((id) => id.includes(test))));
const proxied = selected.filter(([, options]) => options.includes("--fault")).flatMap(([, , tests]) => tests);
if (proxied.length) {
  const { wanted, broken, code, stdout } = await check(["nothing", ["--fault", "none"], proxied]);
  if (broken || code !== 0) {
    console.log(`the proxy alone makes tests fail:\n${stdout.slice(-3000)}`);
    process.exit(1);
  }
  console.log(`no defect: ${wanted.length} tests pass behind the proxy`);
}
const noticed = await parallel(Number(values.workers), selected, async (defect) => {
  const { missed, broken, stdout, stderr } = await check(defect);
  console.log(`${defect[0]}: ${missed.length ? `NOT NOTICED by ${missed.join(", ")}` : broken ? "INCONCLUSIVE" : "noticed"}`);
  if (missed.length || broken) console.log(stdout.slice(-1500) + stderr.slice(-1500));
  return !missed.length && !broken;
});
const count = noticed.filter(Boolean).length;
console.log(`\n${selected.length} defects, ${count} noticed, ${(clock() - started).toFixed(1)} s`);
process.exit(count === selected.length ? 0 : 1);
