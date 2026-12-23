/** Health endpoints, a browser that fails, and shutdown. */

import { above, below, differs, equal, excludes, includes, matches, ok } from "./assert.ts";
import { assertConverted, assertInvalid, assertProblem, Case, either, FAILED, LATE, only, REFUSAL_CLOSES, UNAVAILABLE } from "./case.ts";
import { UNRESTRICTED } from "./gate.ts";
import type { Response } from "./http.ts";
import { Pdf } from "./pdf.ts";
import { docker, type Env, LABEL, type Options, type Process, RUN, Server, target } from "./server.ts";
import { noise } from "./test_convert.ts";
import { clock, range, sleep, waitFor } from "./tools.ts";

const FALSE = target.inDocker ? "/bin/false" : Bun.which("false"); // a "browser" that exits at once
// Whether the connection or its reader notices first is a race.
const CONNECTION_LOST = /^Failed waiting for the page: The DevTools connection (was closed|to the browser was lost)\.$/;

async function details(server: Server) {
  return (await server.get("/health/details")).json();
}

export class HealthTests extends Case {
  override env = {};

  async test_probes() {
    for (const path of ["/health/live", "/health/ready"])
      await this.part(path, async () => {
        const response = await this.server.get(path);
        equal([response.status, response.body], [200, Buffer.from('{"status":"Healthy"}', "latin1")]);
        equal(response.mediaType, "application/json");
        matches(response.header("cache-control"), /no-store/);
      });
  }

  async test_details() {
    const server = await this.serve({});
    const report = await details(server);
    equal(Object.keys(report).sort(), ["checks", "status"]);
    equal(report.status, "Healthy");
    equal(Object.keys(report.checks).sort(), ["browser", "conversion_health"]);
    const browser = report.checks.browser;
    equal(browser.status, "Healthy");
    matches(browser.description, /^Browser 1 is running \(process \d+\)\.$/);
    equal(report.checks.conversion_health, { status: "Healthy", description: "No conversions yet." });
    await server.convert("<p>x");
    equal((await details(server)).checks.conversion_health.description, "1/1 succeeded (100 %)");
  }

  @only("dotnet", "A document's failure does not count on the Rust server: see BadDocumentTests.")
  async test_failed_conversions_make_the_server_unready_until_enough_succeed() {
    const server = await this.serve({});

    const health = async () => {
      const check = (await details(server)).checks.conversion_health;
      return [(await server.get("/health/ready")).status, check.status, check.description];
    };

    // Neither an invalid request nor a refused resource says anything about the engine.
    await server.convert(" ");
    await server.convert('<img src="http://example.test/x.png">');
    equal(await health(), [200, "Healthy", "No conversions yet."]);
    for (const [failures, status] of [[1, [200, "Healthy"]], [2, [200, "Healthy"]], [3, [503, "Unhealthy"]]] as const) {
      await server.convert("<p>x", { scale: 9 });
      const description = `0/${failures} succeeded (0 %) — ${failures} consecutive failure(s)`;
      equal(await health(), [...status, description]);
    }
    const response = await server.get("/health/ready");
    equal([response.mediaType, response.json()], ["application/json", { status: "Unhealthy" }]);
    equal((await server.get("/health/details")).status, 503);
    equal((await server.get("/health/live")).status, 200);
    await server.convert("<p>x");
    await server.convert("<p>x");
    equal(await health(), [503, "Unhealthy", "2/5 succeeded (40 %)"]);
    await server.convert("<p>x");
    equal(await health(), [200, "Healthy", "3/6 succeeded (50 %)"]);
  }

  @only("dotnet", "Whether the next browser works is what counts on the Rust server: see BrowserChecksTests.")
  async test_failures_of_the_browser_make_the_server_unready_until_enough_succeed() {
    const held = this.openGate();
    const server = await this.serve(UNRESTRICTED);
    const connections = [..."abc"].map((name) => this.start(server, held.document(name)));
    await held.waitStarted(..."abc");
    await server.kill(await server.browserId());
    for (const connection of connections) equal((await connection.readResponse()).status, 503);
    const check = (await details(server)).checks.conversion_health;
    equal(check, {
      status: "Unhealthy", description: "0/3 succeeded (0 %) — 3 consecutive failure(s)" });
    const response = await server.get("/health/ready");
    equal([response.status, response.json()], [503, { status: "Unhealthy" }]);
    equal(response.header("connection"), REFUSAL_CLOSES);
    equal((await server.get("/health/live")).status, 200);
    for (const _ of range(3)) assertConverted(await server.convert("<p>x"));
    equal((await server.get("/health/ready")).status, 200);
  }

  async test_whether_signals_that_never_come_speak_against_the_server() {
    const server = await this.serve({});
    for (const _ of range(3)) await server.convert("<p>x", { waitForSignal: "done", waitTimeoutSeconds: 0 });
    equal((await details(server)).checks.conversion_health, {
      status: either({ rust: "Healthy", dotnet: "Unhealthy", because: "They say something about the documents alone." }),
      description: "0/3 succeeded (0 %) — 3 consecutive failure(s)",
    });
  }
}

/** Ready is a server whose browser opens pages. It finds that out by itself. */
@only("rust", "The .NET server counts failed conversions, whoever caused them, and checks nothing by itself.")
export class BrowserChecksTests extends Case {
  override cost = 25;

  async test_documents_that_take_the_browser_along_leave_the_server_ready() {
    const held = this.openGate();
    const server = await this.serve({ ...UNRESTRICTED, ReportsEngine__Concurrency__MaxConcurrentConversions: 2 });
    for (const round of range(3)) {
      const before = await server.browserId();
      const names = range(2).map((n) => `${round}-${n}`);
      const connections = names.map((name) => this.start(server, held.document(name)));
      await held.waitStarted(...names);
      await server.kill(before);
      for (const connection of connections) equal((await connection.readResponse()).status, 503);
      equal((await server.get("/health/ready")).status, 200);
      // The next browser is there before anybody asks for it.
      await waitFor("another browser", async () => ![undefined, before].includes(await server.browserId()));
    }
    equal((await server.get("/health/ready")).status, 200);
    equal(
      (await details(server)).checks.conversion_health.description, "0/6 succeeded (0 %) — 6 consecutive failure(s)");
    assertConverted(await server.convert("<p>x"));
  }

  async test_a_browser_that_opens_no_page_makes_the_server_unready_until_it_does() {
    this.needsDocker();
    // Without another process a page crashes, or it hangs until the command timeout.
    const server = await this.serve({ ReportsEngine__Browser__CommandTimeout: "00:00:03" });
    assertConverted(await server.convert("<p>x"));
    await killPages(server);
    await sleep(1);
    // Enough for the processes that are left, and not for those of another page.
    await docker(["update", "--pids-limit", (await server.shell("cat /sys/fs/cgroup/pids.current")).trim(), server.name]);
    for (const _ of range(2)) differs((await server.convert("<p>x")).status, 200);
    equal((await server.get("/health/ready")).status, 503);
    const check = (await details(server)).checks.browser;
    matches(check.description, /^The browser (does not open a page|failed to start) \(\d+ failed /);
    equal((await server.get("/health/live")).status, 200);
    // Without another conversion, as in Kubernetes, which sends an unready pod none.
    await docker(["update", "--pids-limit", "-1", server.name]);
    await waitFor("a ready server", async () => (await server.get("/health/ready")).status === 200, { timeout: 40 });
    assertConverted(await server.convert("<p>x"));
  }
}

/** Twenty bad documents in a row, of each kind: whether the server still counts as ready. */
export class BadDocumentTests extends Case {
  override cost = 14;
  readonly READY = either({ rust: 200, dotnet: 503, because: "One caller's documents must not take the server from all others." });

  override serve(env: Env = {}) {
    return super.serve({
      ReportsEngine__Concurrency__MaxConcurrentConversions: 4, ReportsEngine__ConversionTimeout: "00:00:01.5", ...env,
    });
  }

  /** `convert` takes the numbers of four documents and returns their responses. */
  async assertHarmless(server: Server, convert: (numbers: number[]) => Promise<Response[]>, ...expected: [status: number, kind: string]) {
    const browser = await server.browserId();
    const ready = new Set<number>();
    for (const batch of range(5)) {
      for (const response of (await convert(range(4 * batch, 4 * batch + 4))))
        equal([response.status, response.json().kind], expected, response);
      ready.add((await server.get("/health/ready")).status);
    }
    // The .NET server is ready until the third failure in a row.
    equal(new Set([...ready].filter((status) => status !== this.READY)), new Set(), "readiness along the way");
    equal((await server.pdf("<title>good</title>")).title, "good");
    equal((await server.get("/health/live")).status, 200);
    equal(await server.browserId(), browser, "the browser was replaced for nothing");
  }

  async check(html: string, options: Options, ...expected: [status: number, kind: string]) {
    const server = await this.serve();
    await this.assertHarmless(server, (numbers) => this.convertMany(numbers.map(() => [html, options]), server), ...expected);
  }

  async test_impossible_options() {
    const expected = either<[number, string]>({
      rust: [400, "InvalidRequest"], dotnet: [500, "RenderFailed"], because: "It is the caller's mistake.",
    });
    await this.check("<p>x", { scale: 9 }, ...expected);
  }

  async test_pages_that_do_not_exist() {
    await this.check("<p>x", { pageRanges: "7" }, 500, "RenderFailed");
  }

  async test_a_signal_that_never_comes() {
    await this.check("<p>x", { waitForSignal: "never", waitTimeoutSeconds: 0.05 }, 422, "SignalTimeout");
  }

  async test_a_script_without_end() {
    await this.check("<p>x<script>for (;;);</script>", {}, 504, "Timeout");
  }

  async test_a_document_that_closes_its_window() {
    await this.check("<p>x<script>window.close()</script>", {}, 500, "RenderFailed");
  }

  async test_a_page_that_crashes() {
    this.needsDocker();
    const held = this.openGate();
    const server = await this.serve({ ...UNRESTRICTED, ReportsEngine__ConversionTimeout: "00:01:00" });

    // Their memory tells the documents' processes from those that wait for the next document.
    const ballast = "<script>const ballast = new Uint8Array(150e6).fill(1)</script>";

    const crash = async (numbers: number[]) => {
      const names = numbers.map((n) => `crash-${n}`);
      const connections = names.map((name) => this.start(server, ballast + held.document(name)));
      await held.waitStarted(...names);
      const pages = (await server.renderers()).map(({ pid }) => pid);
      await server.shell(
        `for pid in ${pages.join(" ")}; do ` +
          "awk '/^RssAnon/ && $2 > 120000 { exit 1 }' /proc/$pid/status || kill -KILL $pid; done");
      return Promise.all(connections.map((connection) => connection.readResponse()));
    };

    await this.assertHarmless(server, crash, 500, "RenderFailed");
  }
}

@only("rust", "The .NET server never replaces a browser that hangs: NOTES.md, a browser that hangs.")
export class FrozenBrowserTests extends Case {
  override cost = 20;

  async test_a_browser_that_hangs_is_replaced() {
    const server = await this.serve({ ReportsEngine__Browser__CommandTimeout: "00:00:02" });
    const frozen = await server.browserId();
    await server.kill(frozen, "STOP");
    const started = clock();
    const response = await server.convert("<p>x");
    includes([200, 503, 504], response.status, response);
    await waitFor("a conversion that succeeds", async () => (await server.convert("<p>x")).status === 200, { timeout: 45, interval: 0.3 });
    below(clock() - started, 40);
    differs(await server.browserId(), frozen);
    await waitFor("the end of the frozen one", async () => !(await runs(server, frozen)));
    await waitFor("a ready server", async () => (await server.get("/health/ready")).status === 200);
    await waitFor("one profile directory", async () => (await server.profiles()).length === 1);
  }

  async test_a_conversion_out_of_time_does_not_wait_for_the_browser() {
    const server = await this.serve({ ReportsEngine__ConversionTimeout: "00:00:02" });
    assertConverted(await server.convert("<p>x"));
    await sleep(0.5);
    await server.kill(await server.browserId(), "STOP");
    const started = clock();
    const response = await server.convert("<p>x");
    below(clock() - started, 6);
    const detail = "The conversion did not finish within the conversion timeout of 2s.";
    assertProblem(response, 504, "Timeout", LATE, detail);
  }
}

export class MissingBrowserTests extends Case {
  async test_an_executable_that_does_not_exist() {
    const server = await this.serve({ ReportsEngine__Browser__ExecutablePath: "/nowhere/chrome" }, { ready: false });
    const missing = "The browser executable '/nowhere/chrome' does not exist.";
    await waitFor("an unready server", async () => (await server.get("/health/ready")).status === 503);
    equal((await server.get("/health/ready")).json(), { status: "Unhealthy" });
    equal((await server.get("/health/live")).json(), { status: "Healthy" });
    const report = await details(server);
    equal(report.status, "Unhealthy");
    equal(report.checks.conversion_health.status, "Healthy");
    matches(report.checks.browser.description, new RegExp("^The browser failed to start \\(\\d+ failed launch\\(es\\) in a row\\); retrying in the background\\. " + RegExp.escape(missing) + "$"));
    const response = await server.convert("<p>x");
    const detail = `Failed to open a browser page: ${missing}`;
    assertProblem(response, 503, "BrowserUnavailable", UNAVAILABLE, detail, { retryAfter: 5 });
    assertInvalid(await server.convert(" "), "HTML content is required.");
  }

  async test_without_warm_up_readiness_looks_for_the_executable() {
    const cold = { ReportsEngine__Browser__WarmUpOnStartup: "false" };
    let server = await this.serve(cold);
    equal(await server.browser(), null);
    matches((await details(server)).checks.browser.description, /^Not running; the next conversion starts \/.+\.$/);
    assertConverted(await server.convert("<p>x"));
    ok(await server.browser() !== null);
    server = await this.serve({ ...cold, ReportsEngine__Browser__ExecutablePath: "/nowhere/chrome" }, { ready: false });
    equal((await server.get("/health/ready")).status, 503);
    equal(
      (await details(server)).checks.browser.description,
      "The browser executable '/nowhere/chrome' does not exist.",
    );
  }

  async test_a_browser_that_exits_at_once() {
    const server = await this.serve({ ReportsEngine__Browser__ExecutablePath: FALSE }, { ready: false });
    const exited = "The browser exited with code 1 before it reported its DevTools endpoint\\.";
    await waitFor("an unready server", async () => (await server.get("/health/ready")).status === 503);
    matches((await details(server)).checks.browser.description, new RegExp(exited));
    const response = await server.convert("<p>x");
    equal([response.status, response.json().kind], [503, "BrowserUnavailable"]);
    matches(response.json().detail, new RegExp("^Failed to open a browser page: " + exited));
    // The launch is retried in the background, after 1 s and then 2 s.
    const first = await attempts(server);
    await waitFor("another launch", async () => (await attempts(server)) > first, { timeout: 15 });
  }
}

async function attempts(server: Server) {
  return Number(/\((\d+)/.exec((await details(server)).checks.browser.description)![1]);
}

export class BrowserFailureTests extends Case {
  override env = UNRESTRICTED;
  override cost = 8;

  async test_a_browser_killed_during_a_conversion() {
    const held = this.openGate();
    const connections = ["a", "b"].map((name) => this.start(this.server, held.document(name)));
    await held.waitStarted("a", "b");
    const before = await this.server.browserId();
    await this.server.kill(before);
    for (const connection of connections)
      assertProblem(
        await connection.readResponse(), 503, "BrowserUnavailable", UNAVAILABLE,
        CONNECTION_LOST, { retryAfter: 5 }
      );
    equal((await this.server.pdf("<title>after</title>")).title, "after");
    const after = await this.server.browserId();
    differs(after, before);
    // The dead browser leaves neither processes nor its profile behind.
    await waitFor("one profile directory", async () => (await this.server.profiles()).length === 1);
    await waitFor("no zombies", async () => {
      const processes = await this.server.processes();
      const parentOf = ({ parent }: Process) => processes.find(({ pid }) => pid === parent)?.command ?? "";
      return !processes.some((each) => each.state === "Z" && each.parent !== after && !parentOf(each).includes("zygote"));
    });
  }

  async test_a_browser_killed_between_conversions() {
    await this.server.pdf("<p>x");
    for (const _ of range(3)) {
      const killed = await this.server.browserId();
      await this.server.kill(killed);
      // A conversion that still gets hold of the dying browser may fail with it.
      await waitFor("its end", async () => !(await runs(this.server, killed)));
      await sleep(0.2);
      assertConverted(await this.server.convert("<p>x"));
    }
  }

  async test_a_page_that_crashes() {
    // Spinning tells the page's process from the spare one Chromium keeps.
    const connection = this.start(this.server, "<script>setInterval(() => { const end = Date.now() + 50; while (Date.now() < end); }, 0)</script>", { waitForSignal: "never" });
    const page = await waitFor("a busy renderer", () => busiestRenderer(this.server));
    const browser = await this.server.browserId();
    await this.server.kill(page);
    const detail = "Failed waiting for the page: The page crashed or was closed while it was rendering.";
    assertProblem(await connection.readResponse(), 500, "RenderFailed", FAILED, detail);
    equal((await this.server.pdf("<title>after</title>")).title, "after");
    equal(await this.server.browserId(), browser);
  }

  @only("rust", "The .NET server gives the next document the dead page.")
  async test_a_page_that_crashes_before_it_gets_a_document() {
    await this.server.pdf("<p>x");
    for (const _ of range(3)) {
      await sleep(0.5);
      await killPages(this.server);
      await sleep(0.3);
      assertConverted(await this.server.convert("<p>x"));
    }
  }

  async test_a_document_cannot_crash_its_page_by_navigation() {
    const document = await this.server.pdf("<title>x</title><script>location = 'chrome://crash'</script>");
    equal(document.pages.length, 1);
  }

  async test_a_browser_killed_while_the_pdf_streams() {
    const connection = this.start(this.server, noise(4));
    const response = await connection.readHead();
    equal(response.status, 200);
    await this.server.kill(await this.server.browserId());
    await connection.readBody(response);
    ok(!response.complete, "a PDF cut short must not look complete");
    above(response.body.length, 0);
    equal((await this.server.pdf("<title>after</title>")).title, "after");
  }
}

/** Kills the documents' processes, also those that have ended by themselves meanwhile. */
async function killPages(server: Server) {
  for (const { pid } of await server.renderers()) await server.shell(`kill -KILL ${pid}`, { check: false });
}

async function runs(server: Server, pid: number | undefined) {
  return (await server.processes()).some((process) => process.pid === pid && process.state !== "Z");
}

/** The renderer that has used far more processor time than any other, or null yet. */
async function busiestRenderer(server: Server) {
  const used = await Promise.all((await server.renderers()).map(async ({ pid }) => ({ pid, seconds: await processorTime(server, pid) })));
  const [first, second] = used.sort((a, b) => b.seconds - a.seconds);
  return first && first.seconds > 0.4 + (second?.seconds ?? 0) ? first.pid : null;
}

async function processorTime(server: Server, pid: number) {
  if (target.inDocker) {
    const stat = (await server.shell(`cat /proc/${pid}/stat`, { check: false })).split(")").at(-1)!.trim().split(" ");
    return (Number(stat[11] ?? 0) + Number(stat[12] ?? 0)) / 100;
  }
  const [seconds = 0, minutes = 0] = (await server.shell(`ps -o time= -p ${pid}`, { check: false })).trim().split(":").map(Number).reverse();
  return 60 * minutes + seconds;
}

@only("rust", "The .NET server leaves such directories behind.")
export class LeftoverProfileTests extends Case {
  override cost = 25;
  readonly VOLUME = `${RUN}-tmp`;

  async test_only_profiles_that_no_container_uses_are_deleted() {
    this.needsDocker();
    await docker(["volume", "create", "--label", `${LABEL}=${RUN}`, this.VOLUME]);
    this.cleanup(() => docker(["volume", "rm", "--force", this.VOLUME], { check: false }));
    const first = await this.serve({}, { volume: this.VOLUME });
    const [used] = await first.profiles();
    const others = ["atli-reports-renderer-1", "atli-reports-old", "something"];
    await first.shell("cd /tmp && mkdir reports-engine-profile-old " + others.join(" ") + " && touch -d '1 hour ago' *");
    const second = await this.serve({}, { volume: this.VOLUME });
    await waitFor("the end of what was left behind", async () => !(await second.profiles()).includes("reports-engine-profile-old"));
    for (const name of [used, ...others]) includes(await first.profiles(), name);
    assertConverted(await first.convert("<p>x"));

    await first.shell(`kill -KILL ${(await first.process()).pid}`, { check: false });
    await first.waitForExit();
    await second.shell(`touch -d '1 hour ago' /tmp/${used}`);
    const third = await this.serve({}, { volume: this.VOLUME });
    await waitFor("the end of a killed server's profile", async () => !(await third.profiles()).includes(used!));
    for (const name of others) includes(await third.profiles(), name);
    assertConverted(await second.convert("<p>x"));
  }
}

export class RecyclingTests extends Case {
  async test_the_browser_is_replaced_after_its_maximum_conversions() {
    const server = await this.serve({ ReportsEngine__Browser__MaxConversionsPerProcess: 3 });
    const first = await server.browserId();
    for (const _ of range(3)) assertConverted(await server.convert("<p>x"));
    assertConverted(await server.convert("<p>x"));
    await waitFor("another browser", async () => ![undefined, first].includes(await server.browserId()));
    await waitFor("one profile directory", async () => (await server.profiles()).length === 1);
  }

  async test_an_idle_browser_closes() {
    const server = await this.serve({ ReportsEngine__Browser__IdleTimeout: "00:00:01" });
    assertConverted(await server.convert("<p>x"));
    await waitFor("no browser", async () => (await server.browser()) === null);
    equal((await server.get("/health/ready")).status, 200);
    assertConverted(await server.convert("<p>x"));
  }
}

/** What the browser is started with. */
export class BrowserProcessTests extends Case {
  // Without NO_PROXY the .NET server cannot reach its own browser: see NOTES.md.
  override env = { SECRET_CANARY: "canary-value", HTTP_PROXY: "http://proxy.invalid:1", NO_PROXY: "127.0.0.1" };

  async test_the_environment_carries_no_settings() {
    this.needsDocker();
    const browser = await this.server.browserId();
    const environment = await this.server.shell(`tr '\\0' '\\n' < /proc/${browser}/environ`);
    includes(environment, "PATH=");
    for (const name of ["CANARY", "canary", "ReportsServer", "ReportsEngine", "PROXY", "HOME="]) excludes(environment, name);
  }

  async test_the_sandbox_is_on() {
    await this.server.convert("<p>x");
    const commands = (await this.server.processes()).map((process) => process.command);
    ok(commands.some((command) => command.includes("--type=renderer")));
    ok(!commands.some((command) => command.includes("--no-sandbox")));
  }
}

export class ShutdownTests extends Case {
  override cost = 7;

  async assertNothingLeft(server: Server) {
    equal(await server.profiles(), []);
    if (!target.inDocker) { // a container takes its processes with it
      equal(await server.processes(), []);
    }
  }

  async test_a_running_conversion_finishes() {
    const held = this.openGate();
    const server = await this.serve(UNRESTRICTED);
    const idle = this.closing(server.connect());
    idle.sendRequest("GET", "/health/live");
    equal((await idle.readResponse()).status, 200);
    const connection = this.start(server, held.document("drained", noise(1)));
    await held.waitStarted("drained");
    await server.terminate();
    // An idle connection closes, and new ones are refused or dropped.
    ok(await idle.closedByServer());

    const refused = async () => {
      try {
        return (await server.convert("<p>x")).status !== 200;
      } catch {
        return true;
      }
    };

    await waitFor("new requests refused", refused);
    equal(await server.exitCode(), null);
    held.release("drained");
    const response = await connection.readResponse();
    assertConverted(response);
    equal(new Pdf(response.body).title, "drained");
    equal(await server.waitForExit(30), 0);
    await this.assertNothingLeft(server);
  }

  async test_an_idle_server_stops_at_once() {
    const server = await this.serve({});
    await server.convert("<p>x");
    const started = clock();
    await server.terminate();
    equal(await server.waitForExit(30), 0);
    below(clock() - started, 10);
    await this.assertNothingLeft(server);
  }

  async test_a_conversion_beyond_the_drain_time_is_cut_off() {
    const held = this.openGate();
    const server = await this.serve({
      ...UNRESTRICTED, ReportsEngine__Browser__ShutdownTimeout: "00:00:01", HostOptions__ShutdownTimeout: "00:00:03",
    });
    const connection = this.start(server, held.document("stuck"));
    await held.waitStarted("stuck");
    const started = clock();
    await server.terminate();
    await server.waitForExit(30);
    below(clock() - started, 15);
    try {
      differs((await connection.readResponse()).status, 200);
    } catch {
    }
    await this.assertNothingLeft(server);
  }

  async test_a_stop_during_failed_launches() {
    const server = await this.serve({ ReportsEngine__Browser__ExecutablePath: FALSE }, { ready: false });
    await waitFor("an unready server", async () => (await server.get("/health/ready")).status === 503);
    const started = clock();
    await server.terminate();
    equal(await server.waitForExit(30), 0);
    below(clock() - started, 10);
    await this.assertNothingLeft(server);
  }
}
