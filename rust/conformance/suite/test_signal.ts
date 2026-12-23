/** waitForSignal and waitTimeoutSeconds. */

import { atLeast, below, equal } from "./assert.ts";
import { assertConverted, assertInvalid, assertProblem, Case, either, NO_SIGNAL, only } from "./case.ts";
import type { Response } from "./http.ts";
import { clock } from "./tools.ts";

const RANGE = "waitTimeoutSeconds must be between 0 and 4294967 seconds (about 49 days), " +
  "or -0.001 to wait until the request is canceled.";

export class SignalTests extends Case {
  override env = {};

  assertTimeout(response: Response, name: string, seconds: number | string) {
    assertProblem(response, 422, "SignalTimeout", NO_SIGNAL, `Timed out waiting for signal '${name}' after ${seconds}s`);
  }

  async test_prints_once_called() {
    const html = "<!DOCTYPE html><title>called</title><p>text</p><script>window.pdfReady()</script>";
    const document = await this.server.pdf(html, { waitForSignal: "pdfReady" });
    equal([document.title, document.text], ["called", "text"]);
  }

  async test_waits_until_it_is_called() {
    const started = clock();
    const document = await this.server.pdf("<!DOCTYPE html><title>early</title><script>" +
        "setTimeout(() => { document.title = 'late'; document.body.append('added'); done() }, 1000)</script>", { waitForSignal: "done" });
    atLeast(clock() - started, 1);
    equal([document.title, document.text], ["late", "added"]);
  }

  async test_never_called() {
    for (const seconds of [0.5, 0.25, 1])
      await this.part(seconds, async () => {
        const started = clock();
        const response = await this.server.convert("<p>x", { waitForSignal: "pdfReady", waitTimeoutSeconds: seconds });
        atLeast(clock() - started, seconds);
        this.assertTimeout(response, "pdfReady", seconds);
      });
  }

  async test_called_after_the_timeout() {
    const html = "<script>setTimeout(() => done(), 1500)</script>";
    this.assertTimeout(await this.server.convert(html, { waitForSignal: "done", waitTimeoutSeconds: 0.5 }), "done", "0.5");
  }

  async test_a_timeout_of_zero() {
    this.assertTimeout(await this.server.convert("<p>x", { waitForSignal: "done", waitTimeoutSeconds: 0 }), "done", 0);
  }

  async test_another_function_is_not_the_signal() {
    const html = "<script>window.other = () => {}; other(); try { Done() } catch {}</script>";
    this.assertTimeout(await this.server.convert(html, { waitForSignal: "done", waitTimeoutSeconds: 0.5 }), "done", "0.5");
  }

  async test_an_infinite_timeout_waits() {
    const html = "<!DOCTYPE html><title>t</title><script>setTimeout(() => done(), 700)</script>";
    equal((await this.server.pdf(html, { waitForSignal: "done", waitTimeoutSeconds: -0.001 })).title, "t");
  }

  async test_the_longest_timeout_is_accepted() {
    const html = "<!DOCTYPE html><title>t</title><script>done()</script>";
    equal((await this.server.pdf(html, { waitForSignal: "done", waitTimeoutSeconds: 4294967 })).title, "t");
  }

  async test_a_blank_name() {
    for (const name of ["", " ", "\t\n", "\u00a0"])
      await this.part(JSON.stringify(name), async () => {
        assertInvalid(await this.server.convert("<p>x", { waitForSignal: name }), "The signal name must not be blank.");
      });
  }

  async test_a_long_name() {
    const document = (name: string) => {
      return `<!DOCTYPE html><title>t</title><script>window['${name}']()</script>`;
    };

    for (const name of ["s".repeat(256), "é".repeat(256)])
      await this.part(name[0], async () => equal((await this.server.pdf(document(name), { waitForSignal: name })).title, "t"));
    const response = await this.server.convert(document("s".repeat(257)), { waitForSignal: "s".repeat(257) });
    either({ rust: () => assertInvalid(response, /signal/i),
      dotnet: () => assertConverted(response),
      because: "The name goes into error messages and logs; no real one is this long." })();
  }

  async test_a_negative_timeout() {
    for (const seconds of [-1, -0.002, -0.0004, -4294967])
      await this.part(seconds, async () => {
        assertInvalid(
          await this.server.convert("<p>x", { waitForSignal: "done", waitTimeoutSeconds: seconds }),
          "The signal wait timeout must not be negative.",
        );
      });
  }

  async test_a_timeout_out_of_range() {
    for (const seconds of ["4294967.001", "-4294967.5", "1e999", "-1e999", '"NaN"', '"Infinity"', '"-Infinity"']) {
      for (const signal of ["", '"waitForSignal":"done",'])
        await this.part(seconds + signal, async () => {
          const body = `{"html":"<p>x","options":{${signal}"waitTimeoutSeconds":${seconds}}}`;
          assertInvalid(await this.server.post(body), RANGE);
        });
    }
  }

  async test_without_a_signal_a_negative_timeout_does_not_matter() {
    for (const seconds of [-1, -0.001, 0, -4294967])
      await this.part(seconds, async () => assertConverted(await this.server.convert("<p>x", { waitTimeoutSeconds: seconds })));
  }

  async test_the_document_stays_in_standards_mode() {
    const html = "<!DOCTYPE html><title>x</title><script>document.title = document.compatMode; done()</script>";
    equal((await this.server.pdf(html, { waitForSignal: "done" })).title, "CSS1Compat");
  }

  async test_the_document_is_not_altered() {
    const html = "<!DOCTYPE html><html><head><title>x</title></head><body><script>" +
      "document.title = [document.childNodes.length, document.head.children.length," +
      " document.scripts.length].join(); done()</script></body></html>";
    equal((await this.server.pdf(html, { waitForSignal: "done" })).title, "2,1,1");
  }

  async test_it_exists_before_the_documents_first_script() {
    const html = "<!DOCTYPE html><script>const kind = typeof window.done + done.length</script><title>x</title>" +
      "<script>document.title = kind; done()</script>";
    equal((await this.server.pdf(html, { waitForSignal: "done" })).title, "function0");
  }

  async test_names_are_not_code() {
    for (const name of ["my-signal.ready", `a"b'c\\`, "</script>", "prêt", "\u{1f600}", "a b"])
      await this.part(name, async () => {
        const encoded = Array.from({ length: name.length }, (_, at) => `\\u${name.charCodeAt(at).toString(16).padStart(4, "0")}`).join("");
        const html = `<!DOCTYPE html><title>t</title><script>window['${encoded}']()</script>`;
        equal((await this.server.pdf(html, { waitForSignal: name, waitTimeoutSeconds: 5 })).title, "t");
      });
  }

  async test_calling_it_twice_is_harmless() {
    const html = "<!DOCTYPE html><title>t</title><script>done(); done(1, 2)</script>";
    equal((await this.server.pdf(html, { waitForSignal: "done" })).title, "t");
  }

  async test_a_frame_may_signal() {
    const html = "<!DOCTYPE html><title>t</title><iframe srcdoc='<script>window.done()</script>'></iframe>";
    equal((await this.server.pdf(html, { waitForSignal: "done", waitTimeoutSeconds: 10 })).title, "t");
  }

  async test_without_the_option_there_is_no_such_function() {
    await this.server.pdf("<script>done()</script>", { waitForSignal: "done" });
    const document = await this.server.pdf("<!DOCTYPE html><title>x</title><script>document.title = typeof window.done</script>");
    equal(document.title, "undefined");
  }
}

export class DefaultTimeoutTests extends Case {
  override env = {};
  override cost = 31;

  async test_the_default_is_thirty_seconds() {
    const started = clock();
    const response = await this.server.convert("<p>x", { waitForSignal: "done" });
    atLeast(clock() - started, 30);
    assertProblem(response, 422, "SignalTimeout", NO_SIGNAL, "Timed out waiting for signal 'done' after 30s");
  }
}

@only("rust", "The .NET server has no ReportsEngine:MaxSignalWait.")
export class LongestWaitTests extends Case {
  override env = { ReportsEngine__MaxSignalWait: "00:00:01" };

  async test_a_longer_wait_is_cut_short_and_not_refused() {
    const longest = "1s, the longest this server waits";
    for (const [options, ending] of [
      [{}, longest], [{ waitTimeoutSeconds: -0.001 }, longest], [{ waitTimeoutSeconds: 1 }, "1s"], [{ waitTimeoutSeconds: 0.5 }, "0.5s"],
    ] as const)
      await this.part(options, async () => {
        const started = clock();
        const response = await this.server.convert("<p>x", { waitForSignal: "done", ...options });
        below(clock() - started, 10);
        assertProblem(
          response, 422, "SignalTimeout", NO_SIGNAL, `Timed out waiting for signal 'done' after ${ending}`);
      });
    const html = "<!DOCTYPE html><title>t</title><script>setTimeout(() => done(), 300)</script>";
    equal((await this.server.pdf(html, { waitForSignal: "done", waitTimeoutSeconds: 60 })).title, "t");
  }
}
