/** Limits before a conversion reaches the engine, and the request's deadline. */

import { atLeast, atMost, below, equal, ok, throws } from "./assert.ts";
import { apiKeys, assertConverted, assertProblem, BUSY, Case, CONVERT, either, key, LATE, REFUSAL_CLOSES } from "./case.ts";
import { Gate, UNRESTRICTED } from "./gate.ts";
import { type Headers, type Response, TimedOut } from "./http.ts";
import { encode, jsonHeaders, Server } from "./server.ts";
import { noise } from "./test_convert.ts";
import { clock, range, sleep, waitFor } from "./tools.ts";

const CAPACITY = "Conversion capacity is exhausted.";
const IN_FLIGHT = "The in-flight request limit was reached. Retry later.";
const DEADLINE = "The request exceeded the caller's time limit.";

class LimitCase extends Case {
  assertCallerBusy(response: Response) {
    assertProblem(response, 429, "Busy", CAPACITY, IN_FLIGHT, { retryAfter: 1 });
  }

  assertServerBusy(response: Response) {
    assertProblem(response, 503, "Busy", CAPACITY, IN_FLIGHT, { retryAfter: 1 });
  }

  async hold(server: Server, held: Gate, name: string, headers: Headers = []) {
    const connection = this.start(server, held.document(name), {}, headers);
    await held.waitStarted(name);
    return connection;
  }

  /** Waits for a free slot: a blank document is refused only once admitted. */
  async waitAdmitted(server: Server, headers: Headers = []) {
    await waitFor("a free slot", async () => (await server.convert(" ", {}, headers)).status === 400);
  }
}

export class CallerLimitTests extends LimitCase {
  override env = {
    ...UNRESTRICTED,
    ...apiKeys(
      ["a", "first", [CONVERT]], ["a2", "first", [CONVERT]], ["b", "second", [CONVERT]],
      ["one", "single", [CONVERT]],
    ),
    ReportsServer__Callers__0__CallerId: "single",
    ReportsServer__Callers__0__Limits__MaxConcurrentRequestsPerCaller: 1,
    ReportsServer__MaxConcurrentRequests: 6,
    ReportsEngine__Concurrency__MaxConcurrentConversions: 10,
  };

  async test_the_default_of_four_per_caller() {
    const held = this.openGate();
    const names = ["1", "2", "3", "4"];
    // Two keys of one caller share its limit.
    const connections = await Promise.all(names.map((name) => this.hold(this.server, held, name, key("12".includes(name) ? "a" : "a2"))));
    for (const identifier of ["a", "a2"]) this.assertCallerBusy(await this.server.convert("<p>x", {}, key(identifier)));
    // Neither a header nor the body selects another caller.
    const headers: Headers = [...key("a"), ["X-Reports-Tenant", "second"], ["X-Caller-Id", "second"]];
    this.assertCallerBusy(await this.server.convert("<p>x", {}, headers));
    // Another caller has its own.
    assertConverted(await this.server.convert("<p>x", {}, key("b")));
    // Admission comes before the body.
    this.assertCallerBusy(await this.server.post("not json", key("a")));
    // Authentication comes before admission.
    equal((await this.server.convert("<p>x")).status, 401);
    held.release("1");
    assertConverted(await connections[0]!.readResponse());
    await this.waitAdmitted(this.server, key("a"));
    assertConverted(await this.server.convert("<p>x", {}, key("a")));
    held.release(...names);
    for (const connection of connections.slice(1)) assertConverted(await connection.readResponse());
  }

  async test_a_callers_own_limit() {
    const held = this.openGate();
    const connection = await this.hold(this.server, held, "only", key("one"));
    this.assertCallerBusy(await this.server.convert("<p>x", {}, key("one")));
    held.release("only");
    assertConverted(await connection.readResponse());
    await this.waitAdmitted(this.server, key("one"));
  }

  async test_whether_a_refusal_ends_the_connection() {
    const held = this.openGate();
    await this.hold(this.server, held, "only", key("one"));
    const connection = this.closing(this.server.connect());
    connection.sendRequest("POST", "/convert", jsonHeaders(key("one")), encode({ html: "x" }));
    this.assertCallerBusy(await connection.readResponse());
    if (REFUSAL_CLOSES) ok(await connection.closedByServer());
    else {
      connection.sendRequest("GET", "/health/live");
      equal((await connection.readResponse()).status, 200);
    }
    connection.close();
    held.release("only");
  }

  async test_the_servers_limit_across_callers() {
    const held = this.openGate();
    const connections = await Promise.all(range(4).map((n) => this.hold(this.server, held, `a${n}`, key("a"))));
    connections.push(...await Promise.all(range(2).map((n) => this.hold(this.server, held, `b${n}`, key("b")))));
    this.assertServerBusy(await this.server.convert("<p>x", {}, key("b")));
    this.assertServerBusy(await this.server.convert("<p>x", {}, key("one")));
    // The caller's own limit is checked first.
    this.assertCallerBusy(await this.server.convert("<p>x", {}, key("a")));
    // Only conversions are counted.
    equal((await this.server.get("/health/ready")).status, 200);
    held.release("a0");
    assertConverted(await connections[0]!.readResponse());
    await this.waitAdmitted(this.server, key("one"));
    assertConverted(await this.server.convert("<p>x", {}, key("one")));
  }

  async test_an_upload_holds_a_slot() {
    const connection = this.closing(this.server.connect());
    const headers: Headers = jsonHeaders([...key("one"), ["Content-Length", "100"], ["Expect", "100-continue"]]);
    connection.sendHead("POST", "/convert", headers);
    equal(await connection.line(), "HTTP/1.1 100 Continue"); // the server reads the body
    this.assertCallerBusy(await this.server.convert("<p>x", {}, key("one")));
    connection.close();
    await this.waitAdmitted(this.server, key("one"));
  }

  async test_a_client_that_leaves_frees_its_slot() {
    for (const leave of ["close", "abort"] as const)
      await this.part(leave, async () => {
        const held = this.openGate();
        const connection = await this.hold(this.server, held, "left", key("one"));
        connection[leave]();
        const started = clock();
        await this.waitAdmitted(this.server, key("one"));
        below(clock() - started, 5);
      });
  }

  async test_refused_requests_free_their_slot() {
    const outOfRange = either({ rust: 400, dotnet: 500, because: "An impossible option is the caller's mistake." });
    for (const _ of range(3)) {
      for (const [body, status] of [["{", 400], ['{"html":" "}', 400], ['{"html":"x","options":{"scale":9}}', outOfRange]] as const)
        equal((await this.server.post(body, key("one"))).status, status);
    }
    assertConverted(await this.server.convert("<p>x", {}, key("one")));
  }
}

export class AdmittedBodyTests extends LimitCase {
  override env = {
    ...apiKeys(["a", "first", [CONVERT]], ["s", "small", [CONVERT]], ["l", "large", [CONVERT]]),
    ReportsServer__Callers__0__CallerId: "small",
    ReportsServer__Callers__0__Limits__MaxRequestBodyBytes: 300,
    ReportsServer__Callers__1__CallerId: "large",
    ReportsServer__Callers__1__Limits__MaxRequestBodyBytes: 40_000_000,
  };

  assertTooLarge(response: Response) {
    assertProblem(response, 413, "InvalidRequest", "Content Too Large", "The request body is larger than the server accepts.");
  }

  body(size: number) {
    const frame = '{"html":"<!---->"}';
    return encode(frame.replaceAll("---->", "--" + "x".repeat(size - frame.length) + "-->"));
  }

  async test_ten_mebibytes_by_default() {
    const limit = 10 * 1024 * 1024;
    equal(this.body(limit).length, limit);
    assertConverted(await this.server.post(this.body(limit), key("a")));
    this.assertTooLarge(await this.server.post(this.body(limit + 1), key("a")));
  }

  async test_a_callers_own_limit() {
    assertConverted(await this.server.post(this.body(300), key("s")));
    this.assertTooLarge(await this.server.post(this.body(301), key("s")));
    const connection = this.closing(this.server.connect());
    const headers: Headers = jsonHeaders([...key("s"), ["Transfer-Encoding", "chunked"]]);
    connection.sendHead("POST", "/convert", headers);
    for (const start of range(0, 600, 100)) connection.sendChunk(this.body(600).slice(start, start + 100));
    connection.endChunks();
    this.assertTooLarge(await connection.readResponse());
    connection.close();
  }

  async test_the_transports_limit_still_applies_to_a_larger_one() {
    assertConverted(await this.server.post(this.body(11 * 1024 * 1024), key("l")));
    const connection = this.closing(this.server.connect()); // Kestrel's default is 30,000,000 bytes
    connection.sendHead("POST", "/convert", jsonHeaders([...key("l"), ["Content-Length", "30000001"]]));
    this.assertTooLarge(await connection.readResponse());
    connection.close();
  }
}

export class DeadlineTests extends LimitCase {
  override cost = 8;
  override env = {
    ...apiKeys(["a", "first", [CONVERT]], ["s", "short", [CONVERT]], ["stream", "streaming", [CONVERT]]),
    ReportsServer__Limits__RequestTimeout: "00:00:20",
    ReportsServer__Callers__0__CallerId: "short",
    ReportsServer__Callers__0__Limits__RequestTimeout: "00:00:02",
    ReportsServer__Callers__0__Limits__MaxConcurrentRequestsPerCaller: 1,
    ReportsServer__Callers__1__CallerId: "streaming",
    ReportsServer__Callers__1__Limits__RequestTimeout: "00:00:06",
  };

  async test_a_deadline_before_the_first_byte() {
    const started = clock();
    const response = await this.server.convert("<p>x", { waitForSignal: "never", waitTimeoutSeconds: -0.001 }, key("s"));
    const elapsed = clock() - started;
    assertProblem(response, 504, "Timeout", LATE, DEADLINE);
    ok(2 <= elapsed && elapsed < 15, elapsed);
    assertConverted(await this.server.convert("<p>x", {}, key("s"))); // its slot is free again
    // The other caller has more time.
    const html = "<script>setTimeout(() => done(), 2500)</script>";
    assertConverted(await this.server.convert(html, { waitForSignal: "done" }, key("a")));
  }

  async test_a_deadline_while_the_body_stalls() {
    const connection = this.closing(this.server.connect());
    connection.sendHead("POST", "/convert", jsonHeaders([...key("s"), ["Content-Length", "100"]]));
    connection.send('{"html":');
    assertProblem(await connection.readResponse(), 504, "Timeout", LATE, DEADLINE);
    connection.close();
  }

  async test_a_steady_upload() {
    const connection = this.closing(this.server.connect(5));
    connection.sendHead("POST", "/convert", jsonHeaders([...key("s"), ["Content-Length", "1000000"]]));
    connection.send('{"html":"');
    const upload = setInterval(() => connection.send("x".repeat(100)), 50);
    this.cleanup(() => clearInterval(upload));

    const isStopped = async () => {
      connection.timeout = 15;
      assertProblem(await connection.readResponse(), 504, "Timeout", LATE, DEADLINE);
    };

    const goesOn = async () => {
      await throws(TimedOut, () => connection.readResponse());
      this.assertCallerBusy(await this.server.convert("<p>x", {}, key("s")));
    };

    await either({
      rust: isStopped, dotnet: goesOn,
      because: "The deadline is documented to cover the upload, which else holds its slot for hours.",
    })();
    clearInterval(upload);
    connection.close();
    await this.waitAdmitted(this.server, key("s"));
  }

  async test_a_deadline_after_the_first_byte_breaks_the_response() {
    const connection = this.start(this.server, noise(5), {}, key("stream"));
    const response = await connection.readHead();
    equal(response.status, 200);
    // Until the deadline, which runs since before the response began, do not read. The buffers on
    // the way, Docker's forwarding included, were seen to take 18 MB; this PDF has 38.
    await sleep(6.5);
    await connection.readBody(response);
    ok(!response.complete, "a PDF cut short must not look complete");
    assertConverted(await this.server.convert("<p>x", {}, key("stream")));
  }
}

/** The engine's own limits, which end in the same status with another message. */
export class ConversionTimeoutTests extends Case {
  async test_the_conversion_timeout() {
    const server = await this.serve({ ReportsEngine__ConversionTimeout: "00:00:02.5" });
    const response = await server.convert("<p>x", { waitForSignal: "never" });
    const detail = "The conversion did not finish within the conversion timeout of 2.5s.";
    assertProblem(response, 504, "Timeout", LATE, detail);
    assertConverted(await server.convert("<p>x"));
  }

  async test_the_command_timeout() {
    const held = this.openGate();
    const server = await this.serve({ ...UNRESTRICTED, ReportsEngine__Browser__CommandTimeout: "00:00:02" });
    const response = await server.convert(held.document("held"));
    const detail = "Failed waiting for the page: " + either({ rust: "The document did not finish loading within 2s.", dotnet: "The browser did not answer Runtime.evaluate within 2s.",
      because: "It is not the browser that does not answer." });
    assertProblem(response, 504, "Timeout", LATE, detail);
  }
}

/** The engine's queue: one conversion at a time, so what waits is known. */
export class QueueTests extends Case {
  readonly ENV = { ...UNRESTRICTED, ReportsEngine__Concurrency__MaxConcurrentConversions: 1,
    ReportsServer__Limits__MaxConcurrentRequestsPerCaller: 50 };

  async test_a_full_queue() {
    const held = this.openGate();
    const server = await this.serve({ ...this.ENV, ReportsEngine__Concurrency__MaxQueueLength: 2 });
    const running = this.start(server, held.document("running"));
    await held.waitStarted("running");
    // Five at once for two places: three are refused at once, whichever they are.
    const rest = range(5).map(() => ({ answer: this.start(server, "<p>x").readResponse(), refusal: undefined as Response | undefined }));
    for (const each of rest) each.answer.then((response) => (each.refusal = response), () => {});
    await waitFor("three refusals", () => rest.filter(({ refusal }) => refusal).length === 3);
    const detail = "The engine is busy: 1 conversions are running and 2 are waiting, the most allowed.";
    for (const { refusal } of rest) if (refusal) assertProblem(refusal, 503, "Busy", BUSY, detail, { retryAfter: 1 });
    const waiting = rest.filter(({ refusal }) => !refusal);
    held.release("running");
    assertConverted(await running.readResponse());
    for (const { answer } of waiting) assertConverted(await answer);
  }

  async test_no_queue() {
    const held = this.openGate();
    const server = await this.serve({ ...this.ENV, ReportsEngine__Concurrency__MaxQueueLength: 0 });
    const running = this.start(server, held.document("running"));
    await held.waitStarted("running");
    const detail = "The engine is busy: 1 conversions are running and 0 are waiting, the most allowed.";
    assertProblem(await server.convert("<p>x"), 503, "Busy", BUSY, detail, { retryAfter: 1 });
    running.close();
    await waitFor("the slot", async () => (await server.convert("<p>x")).status === 200);
    equal((await server.get("/health/ready")).status, 200);
  }

  async test_a_turn_that_does_not_come() {
    const held = this.openGate();
    const server = await this.serve({ ...this.ENV, ReportsEngine__Concurrency__QueueTimeout: "00:00:01" });
    const running = this.start(server, held.document("running"));
    await held.waitStarted("running");
    const started = clock();
    const response = await server.convert("<p>x");
    atLeast(clock() - started, 0.95);
    const detail = "The engine is busy: the conversion waited 1s for a turn.";
    assertProblem(response, 503, "Busy", BUSY, detail, { retryAfter: 1 });
    held.release("running");
    assertConverted(await running.readResponse());
  }

  async test_turns_come_in_order_of_arrival() {
    const held = this.openGate();
    const server = await this.serve(this.ENV);
    const names = ["first", "second", "third", "fourth", "fifth"];
    const connections = [];
    for (const name of names) {
      connections.push(this.start(server, held.document(name)));
      await sleep(0.4); // nothing outside shows that a request waits, so let it arrive
    }
    equal(held.started, ["first"]);
    // One that leaves the queue does not hold up the rest.
    connections[2]!.close();
    for (const name of names) {
      if (name !== "third") {
        await held.waitStarted(name);
        held.release(name);
      }
    }
    equal(held.started, ["first", "second", "fourth", "fifth"]);
    for (const connection of (connections.toSpliced(2, 1))) assertConverted(await connection.readResponse());
  }

  async test_a_caller_with_many_conversions_does_not_hold_up_another() {
    const held = this.openGate();
    const server = await this.serve({ ...this.ENV, ...apiKeys(["many", "many", [CONVERT]], ["one", "one", [CONVERT]]) });
    const crowd = range(8).map((n) => `crowd-${n}`);
    const connections = [];
    for (const name of crowd) {
      connections.push(this.start(server, held.document(name), {}, key("many")));
      await sleep(0.2);
    }
    connections.push(this.start(server, held.document("other"), {}, key("one")));
    await sleep(0.4); // as above: let it arrive
    for (const turn of range(9)) {
      await waitFor(`turn ${turn}`, () => held.started.length > turn);
      held.release(held.started[turn]!);
    }
    for (const connection of connections) assertConverted(await connection.readResponse());
    // The first runs when the other caller arrives, and the next may have been chosen already.
    const latest = either({ rust: 2, dotnet: 8, because: "Callers take turns, so that none can fill the queue for all." });
    atMost(held.started.indexOf("other"), latest, String(held.started));
    equal(held.started.filter((name) => name !== "other"), crowd);
    if (latest === 8) equal(held.started.at(-1), "other");
  }

  async test_conversions_run_side_by_side_up_to_the_limit() {
    const held = this.openGate();
    const server = await this.serve({ ...this.ENV, ReportsEngine__Concurrency__MaxConcurrentConversions: 3 });
    const names = range(5).map((n) => String(n));
    const connections = names.map((name) => this.start(server, held.document(name)));
    await waitFor("three conversions at once", () => held.started.length === 3);
    await sleep(0.5);
    equal(held.started.length, 3);
    held.release(...names);
    for (const connection of connections) assertConverted(await connection.readResponse());
  }
}
