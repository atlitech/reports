/** What one document can do to the others in the same browser, and to the server they share. */

import { above, below, differs, equal, includes } from "./assert.ts";
import { assertConverted, assertProblem, Case, either, FAILED, LATE, only, UNAVAILABLE } from "./case.ts";
import { UNRESTRICTED } from "./gate.ts";
import type { Response } from "./http.ts";
import { Pdf } from "./pdf.ts";
import { type Env, Server } from "./server.ts";
import { noise } from "./test_convert.ts";
import { clock, sleep } from "./tools.ts";

const WEB_SOCKET = { ReportsEngine__Browser__Transport: "WebSocket" }, PIPE = { ReportsEngine__Browser__Transport: "Pipe" };
const UNBOUNDED = "Messages of any size reach the .NET server, and the kernel ends what outgrows its container: NOTES.md.";

/** The browser reports every request to the server, with its URL, over the connection all documents share. */
@only("rust", UNBOUNDED)
export class LargeMessageTests extends Case {
  override cost = 22;

  async assertFailsAlone(code: string) {
    this.needsDocker();
    const server = await this.serve({ ReportsEngine__Concurrency__MaxConcurrentConversions: 4 }, { regardless: PIPE });
    assertConverted(await server.convert("<p>x"));
    const [browser, before] = [await server.browserId(), await server.peakMemory()];
    // It runs as long as the other one does, and longer.
    const neighbour = this.start(server, "<title>neighbour</title><script>setTimeout(() => done(), 9000)</script>", { waitForSignal: "done" });
    await sleep(0.3);
    const response = await server.convert(`<!DOCTYPE html><script>${code}</script><p>x`);
    includes([422, 500], response.status, response);
    const answer = await neighbour.readResponse();
    assertConverted(answer);
    equal(new Pdf(answer.body).title, "neighbour");
    equal((await server.pdf("<title>after</title>")).title, "after");
    equal(await server.browserId(), browser);
    below(await server.peakMemory() - before, 150, "megabytes more at the peak");
    equal((await server.get("/health/ready")).status, 200);
  }

  async test_a_large_data_url_again_and_again() {
    await this.assertFailsAlone("const url = 'data:,' + 'x'.repeat(200e6); for (let i = 0; i < 3; i++) fetch(url)");
  }

  async test_over_a_web_socket_it_takes_everybody_along() {
    // The price of that setting: such a message can only be skipped on a pipe. The browser is replaced.
    this.needsDocker();
    const server = await this.serve({ ReportsEngine__Concurrency__MaxConcurrentConversions: 4 }, { regardless: WEB_SOCKET });
    assertConverted(await server.convert("<p>x"));
    const [browser, before] = [await server.browserId(), await server.peakMemory()];
    const neighbour = this.start(server, "<p>x", { waitForSignal: "never" });
    const response = await server.convert("<!DOCTYPE html><script>setTimeout(() => fetch('data:,' + 'x'.repeat(80e6)), 500)</script>", { waitForSignal: "never" });
    const detail = "Failed waiting for the page: The DevTools connection to the browser was lost.";
    for (const answer of [response, await neighbour.readResponse()])
      assertProblem(answer, 503, "BrowserUnavailable", UNAVAILABLE, detail, { retryAfter: 5 });
    equal((await server.pdf("<title>after</title>")).title, "after");
    differs(await server.browserId(), browser);
    below(await server.peakMemory() - before, 150, "megabytes more at the peak");
  }

  async test_one_message_over_half_a_gigabyte() {
    // A WebSocket does not even carry it: the browser drops messages above 256 MiB. Each quotation mark takes two bytes in the message.
    await this.assertFailsAlone(`fetch('data:,' + '"'.repeat(275e6))`);
  }
}

/** Documents that take all the memory they can get, in a container that has 1 GiB. */
@only("rust", UNBOUNDED)
export class MemoryTests extends Case {
  override cost = 20;
  readonly BOMBS = {
    "typed arrays": "const kept = []; for (;;) kept.push(new Uint8Array(3e7).fill(1))",
    "small typed arrays": "const kept = []; for (;;) kept.push(new Uint8Array(1e6).fill(1))",
    "script objects": "const kept = []; for (let i = 0;; i++) kept.push(new Array(1e6).fill(i + 0.5))",
    elements: "for (;;) { const e = document.createElement('div'); e.innerHTML = '<p>x</p>'.repeat(1e4); document.body.append(e) }",
    canvases: "for (;;) { const c = document.createElement('canvas'); c.width = c.height = 4000;" +
      " c.getContext('2d').fillRect(0, 0, 4000, 4000); document.body.append(c) }",
  };

  async test_a_memory_bomb_ends_alone() {
    this.needsDocker();
    const held = this.openGate();
    const server = await this.serve({
      ...UNRESTRICTED, ReportsEngine__Concurrency__MaxConcurrentConversions: 2, ReportsEngine__ConversionTimeout: "00:01:00",
    }, { memory: "1g" });
    const browser = await server.browserId();
    for (const [number, [label, code]] of Object.entries(this.BOMBS).entries())
      await this.part(label, async () => {
        const [name, killed] = [`neighbour-${number}`, await oomKills(server)];
        const neighbour = this.start(server, held.document(name));
        await held.waitStarted(name);
        const started = clock();
        // A script may survive that it gets no more memory, and its page is then printed.
        const response = await server.convert(`<!DOCTYPE html><body><script>${code}</script>`);
        includes([200, 500], response.status, response);
        // On a machine that dumps the memory of crashed processes, a page took half a minute to end.
        below(clock() - started, 15);
        held.release(name);
        assertConverted(await neighbour.readResponse());
        equal(await oomKills(server) - killed, 0, "processes killed by the kernel");
        equal(await server.browserId(), browser);
        equal((await server.get("/health/ready")).status, 200);
        assertConverted(await server.convert("<p>x"));
      });
  }

  async test_a_document_that_fills_the_browser_ends_no_more_than_that() {
    // Blobs, and what a page remembers of its history, are in the process that all documents share.
    this.needsDocker();
    const server = await this.serve({ ReportsEngine__Concurrency__MaxConcurrentConversions: 1 }, { memory: "1g" });
    await this.each({
      blobs: "window.kept = []; for (let i = 0; i < 200; i++) kept.push(new Blob([new Uint8Array(1e7).fill(i)]))",
      history: "for (let i = 0; i < 60; i++) history.pushState(i + 'x'.repeat(15e6), '')",
    }, async (code) => {
      const response = await server.convert(`<!DOCTYPE html><body><script>${code}</script>`);
      includes([500, 503], response.status, response);
      equal(await oomKills(server), 0, "processes killed by the kernel");
      equal((await server.get("/health/ready")).status, 200);
      assertConverted(await server.convert("<p>x"));
    });
  }

  async test_a_large_pdf_fits_into_the_browser() {
    // 100 MB is what DIFFERENCES.md promises for 1 GiB: it needs 700 MiB, and 150 MB need nearly all.
    this.needsDocker();
    // Some machines allow twice the usual 8 MiB, which counts in full for each of the browser's threads.
    const server = await this.serve(
      { ReportsEngine__Concurrency__MaxConcurrentConversions: 1 }, { memory: "1g", stack: 16 << 20 });
    const browser = await server.browserId();
    const response = await server.convert(noise(13));
    assertConverted(response);
    above(response.body.length, 99e6);
    equal([await server.browserId(), await oomKills(server)], [browser, 0]);
  }
}

/** How often the kernel killed a process of the container for want of memory. */
async function oomKills(server: Server) {
  const events = await server.shell("cat /sys/fs/cgroup/memory.events");
  return Number(/^oom_kill (\d+)$/m.exec(events)![1]);
}

/** Nobody answers a dialog. */
export class DialogTests extends Case {
  override env = { ReportsEngine__Browser__CommandTimeout: "00:00:05" };

  async test_a_dialog_does_not_block() {
    const document = (call: string) => [`<!DOCTYPE html><title>t</title><script>${call}</script><p>after`] as const;
    const responses = await this.convertAll({ alert: document("alert(1)"), confirm: document("confirm(1)"), prompt: document("prompt(1)") });

    const assertPrinted = (response: Response) => {
      assertConverted(response);
      equal(new Pdf(response.body).text, "after");
    };

    const assertStuck = (response: Response) => {
      const detail = "Failed to set HTML content: The browser did not answer Page.setDocumentContent within 5s.";
      assertProblem(response, 504, "Timeout", LATE, detail);
    };

    const expected = either({ rust: assertPrinted, dotnet: assertStuck, because: "The content after it is what the caller wants." });
    await this.each(responses, expected);
  }

  async test_other_requests_for_attention_do_nothing() {
    for (const code of ["print()", "onbeforeunload = event => { event.preventDefault(); return 'x' }"])
      await this.part(code, async () => {
        equal((await this.server.pdf(`<!DOCTYPE html><script>${code}</script><p>after`)).text, "after");
      });
  }

  async test_a_window_that_closes() {
    const response = await this.server.convert("<p>x<script>window.close()</script>");
    const detail = "Failed waiting for the page: The page crashed or was closed while it was rendering.";
    assertProblem(response, 500, "RenderFailed", FAILED, detail);
  }
}

/** Who listens in the server's container. What listens there can be reached by a document's requests. */
export class PortTests extends Case {
  /** The server's process, and the others, as the ports each listens on. */
  async listeners(server: Server) {
    const script = `cat /proc/net/tcp /proc/net/tcp6 | awk '$4 == "0A" { print $2, $10 }' | while read address inode; do ` +
      `if ls -l /proc/${(await server.process()).pid}/fd | grep -qF "socket:[$inode]"; then echo own $address; ` +
      "else echo other $address; fi; done";
    const listeners = (await server.shell(script, { root: true })).trim().split("\n").map((line) => {
      const [, owner, host, port] = /^(\w+) (\w+):(\w+)$/.exec(line)!;
      return { owner, port: /^0+$/.test(host!) ? String(parseInt(port!, 16)) : "loopback" };
    });
    const of = (who: string) => listeners.filter(({ owner }) => owner === who).map(({ port }) => port).sort();
    return { own: of("own"), other: of("other") };
  }

  async check(transport: Env, others: string[]) {
    this.needsDocker();
    const server = await this.serve({}, { regardless: transport });
    assertConverted(await server.convert("<p>x"));
    const found = await this.listeners(server);
    // The server's second port is the proxy that refuses the browser what the policy does not allow.
    equal(found, { own: ["8080", "loopback"], other: others });
  }

  async test_the_browser_listens_on_loopback_at_most() {
    await this.check(WEB_SOCKET, ["loopback"]);
  }

  @only("rust", "The .NET server has no such setting.")
  async test_with_the_pipe_the_browser_listens_nowhere() {
    await this.check(PIPE, []);
  }
}
