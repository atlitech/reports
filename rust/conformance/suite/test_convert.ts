/** POST /convert: the success response, and how the request may travel. */

import { above, below, equal, includes, ok, throws } from "./assert.ts";
import { assertConverted, assertProblem, Case, deviates, type Document, either, FAILED, LATE, only, UNAVAILABLE } from "./case.ts";
import { Gate, UNRESTRICTED } from "./gate.ts";
import { type Headers, type Response, TimedOut } from "./http.ts";
import { Pdf } from "./pdf.ts";
import { docker, encode, jsonHeaders } from "./server.ts";
import { clock, range, sleep } from "./tools.ts";

/** Pages of noise. It does not compress, so each adds about 7.7 MB to the PDF. */
export const noise = (pages: number) => `<!DOCTYPE html><title>noise</title><script>
addEventListener('DOMContentLoaded', () => {
  for (let page = 0; page < ${pages}; page++) {
    const canvas = document.createElement('canvas');
    canvas.width = canvas.height = 1600;
    canvas.style = 'width:7in;display:block;break-after:page';
    const context = canvas.getContext('2d'), image = context.createImageData(1600, 1600);
    const bytes = new Uint8Array(image.data.buffer);
    for (let i = 0; i < bytes.length; i += 65536) crypto.getRandomValues(bytes.subarray(i, i + 65536));
    for (let i = 3; i < bytes.length; i += 4) bytes[i] = 255;
    context.putImageData(image, 0, 0);
    document.body.append(canvas);
  }
});
</script><body>`;

function sections(count: number, words: number = 0) {
  const body = range(1, count + 1).map((n) => `<section>page${n}marker ${"lorem ".repeat(words)}</section>`).join("");
  return `<!DOCTYPE html><style>section{break-after:page}</style>${body}`;
}

export class SuccessTests extends Case {
  override env = {};

  async test_answers_the_pdf_as_an_attachment() {
    const response = await this.server.convert("<!DOCTYPE html><title>Hi</title><h1>Hello, PDF</h1>");
    assertConverted(response);
    equal(response.header("content-type"), "application/pdf");
    equal(
      response.header("content-disposition"),
      "attachment; filename=output.pdf; filename*=UTF-8''output.pdf",
    );
    equal(response.header("retry-after"), null);
    const document = new Pdf(response.body); // checks %PDF- and %%EOF
    equal([document.title, document.text, document.pages.length], ["Hi", "Hello,PDF", 1]);
  }

  async test_streams_with_chunked_encoding_and_no_length() {
    const response = await this.server.convert("<p>x");
    assertConverted(response);
    equal(response.header("transfer-encoding"), "chunked");
    equal(response.header("content-length"), null);
  }

  async test_a_large_pdf_arrives_in_many_chunks() {
    const response = await this.server.convert(noise(2));
    assertConverted(response);
    above(response.body.length, 10_000_000);
    above(response.chunks.length, 5);
    below(Math.max(...response.chunks), response.body.length / 2);
    equal(new Pdf(response.body).pages.length, 2);
  }

  async test_a_document_of_many_pages() {
    const document = await this.server.pdf(sections(150, 60));
    equal(document.pages.length, 150);
    ok(document.pages[149]!.text.startsWith("page150marker"));
  }

  async test_html_larger_than_a_megabyte() {
    const filler = Array.from({ length: 1_500_000 }, () => "abcdefghij"[Math.floor(Math.random() * 10)]).join("");
    const document = await this.server.pdf(`<!DOCTYPE html><title>big</title><!--${filler}--><p>after</p><script>` +
        "document.title = document.documentElement.previousSibling === null ? 'none' :" +
        " document.querySelector('p').textContent</script>");
    equal(document.text, "after");
  }

  async test_text_keeps_its_characters() {
    const text = "Grüße–€5·naïve«ok»";
    const document = await this.server.pdf(`<!DOCTYPE html><title>${text}\u{1f600}</title><p>${text}</p>`);
    equal([document.title, document.text], [text + "\u{1f600}", text]);
  }

  async test_the_rendering_mode_is_the_documents() {
    const script = "<script>document.title = document.compatMode</script>";
    equal((await this.server.pdf("<!DOCTYPE html><title>x</title>" + script)).title, "CSS1Compat");
    equal((await this.server.pdf("<title>x</title>" + script)).title, "BackCompat");
  }

  async test_scripts_see_a_blank_address() {
    const document = await this.server.pdf("<!DOCTYPE html><title>x</title><script>document.title = location.href</script>");
    equal(document.title, "about:blank");
  }

  async test_a_script_error_does_not_fail_the_conversion() {
    const document = await this.server.pdf("<!DOCTYPE html><title>ok</title><script>throw new Error('x')</script>");
    equal(document.title, "ok");
  }

  async test_accept_does_not_change_a_success() {
    for (const accept of ["application/pdf", "application/json", "text/html"])
      await this.part(accept, async () => assertConverted(await this.server.convert("<p>x", {}, [["Accept", accept]])));
  }

  async test_many_conversions_at_once_keep_their_documents() {
    // Four per caller are admitted, so four at a time; each answer must match its request.
    for (const batch of range(3)) {
      const names = range(4).map((n) => `document-${batch}-${n}`);
      const connections = names.map((name) => this.start(this.server, `<title>${name}</title>`));
      for (const [n, name] of names.entries()) {
        const response = await connections[n]!.readResponse();
        assertConverted(response);
        equal(new Pdf(response.body).title, name);
      }
    }
  }
}

export class TransportTests extends Case {
  override env = {};
  override cost = 8;
  readonly body = encode({ html: "<!DOCTYPE html><title>sent</title>" });

  assertSent(response: Response) {
    assertConverted(response);
    equal(new Pdf(response.body).title, "sent");
  }

  async test_a_connection_serves_several_requests() {
    const connection = this.closing(this.server.connect());
    for (const _ of range(3)) {
      connection.sendRequest("POST", "/convert", jsonHeaders(), this.body);
      this.assertSent(await connection.readResponse());
    }
    connection.sendRequest("POST", "/convert", jsonHeaders(), Buffer.from("{"));
    equal((await connection.readResponse()).status, 400);
    connection.sendRequest("POST", "/convert", jsonHeaders(), this.body);
    this.assertSent(await connection.readResponse());
    connection.close();
  }

  async test_pipelined_requests_are_answered_in_order() {
    const connection = this.closing(this.server.connect());
    for (const name of ["one", "two", "three"])
      connection.sendRequest("POST", "/convert", jsonHeaders(), encode({ html: `<title>${name}</title>` }));
    const titles = [];
    while (titles.length < 3) titles.push(new Pdf((await connection.readResponse()).body).title);
    connection.close();
    equal(titles, ["one", "two", "three"]);
  }

  async test_connection_close_is_honored() {
    const connection = this.closing(this.server.connect());
    const headers: Headers = jsonHeaders([["Connection", "close"]]);
    connection.sendRequest("POST", "/convert", headers, this.body);
    const response = await connection.readResponse();
    this.assertSent(response);
    equal(response.header("connection"), "close");
    ok(await connection.closedByServer());
    connection.close();
  }

  async test_http_1_0_gets_a_body_that_ends_with_the_connection() {
    const connection = this.closing(this.server.connect());
    connection.send(`POST /convert HTTP/1.0\r\nContent-Type: application/json\r\nContent-Length: ${this.body.length}\r\n\r\n`);
    connection.send(this.body);
    const response = await connection.readResponse();
    connection.close();
    equal(response.header("transfer-encoding"), null);
    this.assertSent(response);
  }

  async test_a_chunked_body() {
    const connection = this.closing(this.server.connect());
    const headers: Headers = jsonHeaders([["Transfer-Encoding", "chunked"]]);
    connection.sendHead("POST", "/convert", headers);
    for (const start of range(0, this.body.length, 7)) connection.sendChunk(this.body.slice(start, start + 7));
    connection.endChunks();
    this.assertSent(await connection.readResponse());
    connection.close();
  }

  async test_a_body_that_arrives_slowly() {
    const connection = this.closing(this.server.connect());
    const headers: Headers = jsonHeaders([["Content-Length", String(this.body.length)]]);
    connection.sendHead("POST", "/convert", headers);
    for (const byte of range(0, this.body.length, 5)) {
      connection.send(this.body.slice(byte, byte + 5));
      await sleep(0.05);
    }
    this.assertSent(await connection.readResponse());
    connection.close();
  }

  async test_expect_100_continue() {
    const connection = this.closing(this.server.connect());
    const headers: Headers = jsonHeaders([["Content-Length", String(this.body.length)], ["Expect", "100-continue"]]);
    connection.sendHead("POST", "/convert", headers);
    equal(await connection.line(), "HTTP/1.1 100 Continue");
    equal(await connection.line(), "");
    connection.send(this.body);
    this.assertSent(await connection.readResponse());
    connection.close();
  }

  async test_a_body_that_stalls_times_out() {
    const connection = this.closing(this.server.connect());
    const headers: Headers = jsonHeaders([["Content-Length", "1000"]]);
    connection.sendHead("POST", "/convert", headers);
    connection.send('{"html":');
    const started = clock();
    const response = await connection.readResponse();
    connection.close();
    assertProblem(response, 408, "Timeout", "Request Timeout");
    above(clock() - started, 4);
  }

  async test_malformed_http_is_refused_without_a_body() {
    await this.each({
      "no request line": "NONSENSE\r\n\r\n",
      "no host": "GET /health/live HTTP/1.1\r\n\r\n",
      "a length that is no number": "POST /convert HTTP/1.1\r\nHost: a\r\nContent-Length: x\r\n\r\n",
    }, async (request) => {
      const connection = this.closing(this.server.connect());
      connection.send(request);
      const response = await connection.readResponse();
      equal([response.status, String(response.body)], [400, ""]);
      ok(await connection.closedByServer());
    });
  }

  async test_malformed_chunks_are_a_bad_request() {
    const connection = this.closing(this.server.connect());
    const headers: Headers = jsonHeaders([["Transfer-Encoding", "chunked"]]);
    connection.sendHead("POST", "/convert", headers);
    connection.send("zz\r\n");
    equal((await connection.readResponse()).status, 400);
    connection.close();
  }
}

/** What the engine waits for before it prints. */
export class LoadingTests extends Case {
  override env = UNRESTRICTED;

  gate!: Gate;

  override beforeEach() {
    this.gate = this.openGate();
  }

  /** Converts `html` while the listener holds back `name`; returns the PDF. */
  async hold(name: string, html: string, seconds: number) {
    const connection = this.start(this.server, html);
    await this.gate.waitStarted(name);
    await throws(TimedOut, () => connection.more(seconds), `printed without waiting for ${name}`);
    this.gate.release(name);
    return new Pdf((await connection.readResponse()).body);
  }

  async test_waits_for_scripts() {
    const html = this.gate.document("script", "<p>after</p><script>onload = () => document.title = 'loaded'</script>");
    const document = await this.hold("script", html, 2.5);
    equal([document.title, document.text], ["loaded", "after"]);
  }

  async test_waits_for_images() {
    const html = `<!DOCTYPE html><title>x</title><img src="${this.gate.url}/image">` +
      "<script>onload = () => document.title = 'loaded'</script>";
    const document = await this.hold("image", html, 0.7);
    equal(document.title, "loaded");
    includes(document.page.colors, "0 0 1");
  }

  async test_does_not_wait_for_what_starts_after_load() {
    const document = await this.server.pdf("<!DOCTYPE html><title>early</title><script>" +
        "onload = () => setTimeout(() => document.title = 'late', 3000)</script>");
    equal(document.title, "early");
  }

  async test_waits_for_images_in_data_urls() {
    const image = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='96' height='96'%3E" +
      "%3Crect width='96' height='96' fill='%23f00'/%3E%3C/svg%3E";
    const document = await this.server.pdf(`<!DOCTYPE html><img src="${image}">`);
    includes(document.page.colors, "1 0 0");
  }

  async test_waits_for_web_fonts() {
    const html = "<!DOCTYPE html><title>pending</title><p id=p>text</p><script>" +
      "const font = new FontFace('held', `url(" + this.gate.url + "/font)`); document.fonts.add(font);" +
      "p.style.fontFamily = 'held'; document.fonts.ready.then(() => document.title = 'fonts settled');" +
      "</script>";
    equal((await this.hold("font", html, 2.5)).title, "fonts settled");
  }

  async test_a_document_that_navigates() {
    this.gate.pages.second = { type: "text/html", body: "<!DOCTYPE html><title>second</title><p>second page</p>" };
    const document = await this.server.pdf(`<title>first</title><script>location = '${this.gate.url}/second'</script>`);
    includes(either({ rust: ["second"], dotnet: ["first", "second"], because: "A document that is about to be replaced has not loaded." }), document.title);
  }

  async test_a_signal_survives_navigation() {
    this.gate.pages.second = { type: "text/html", body: "<!DOCTYPE html><title>second</title><script>window.done()</script>" };
    const document = await this.server.pdf(`<title>first</title><script>location = '${this.gate.url}/second'</script>`, { waitForSignal: "done" });
    equal(document.title, "second");
  }

  async test_a_signal_replaces_the_wait_for_load() {
    // The image arrives late, and the signal comes before it.
    const html = `<!DOCTYPE html><title>signaled</title><img src="${this.gate.url}/image-late"><script>done()</script>`;
    equal((await this.server.pdf(html, { waitForSignal: "done" })).title, "signaled");
  }
}

/** Resources that take longer than the two seconds Chromium waits for when it prints. */
export class SlowLoadingTests extends Case {
  override env = {
    ...UNRESTRICTED, ReportsEngine__Concurrency__MaxConcurrentConversions: 8,
    ReportsServer__Limits__MaxConcurrentRequestsPerCaller: 9,
  };
  // Each is named after what it asks the listener for.
  readonly documents: Record<string, (url: string, done: string) => string> = {
    image: (url, done) => `<img src="${url}" onload="${done}">`,
    "image-lazy": (url, done) => `<div style="height:200in"></div><img loading=lazy src="${url}" onload="${done}">`,
    "image-in-a-frame": (url, done) => `<iframe srcdoc="<img src=${url} onload=&quot;parent.${done}&quot;>"></iframe>`,
    "image-added": (url, done) =>
      `<script>onload = () => { const i = new Image; i.src = '${url}'; i.onload = () => ${done}; document.body.append(i) }</script>`,
    // What arrives is no style sheet, but it has arrived.
    style: (url, done) => `<link rel=stylesheet href="${url}" onload="${done}" onerror="${done}">`,
    script: (url, done) => `<script async src="${url}" onload="${done}"></script>`,
    frame: (url, done) => `<iframe src="${url}" onload="${done}"></iframe>`,
    "frame-added": (url, done) =>
      `<script>onload = () => { const f = document.createElement('iframe'); f.src = '${url}'; f.onload = () => ${done};` +
      " document.body.append(f) }</script>",
  };

  @deviates("waiting for load")
  async test_what_is_slow_is_waited_for() {
    const listener = this.openGate();
    // .NET waits for the fonts of a style sheet in the body, for as long as it takes. So it gets that right.
    const right = either<string[]>({ rust: [], dotnet: ["style"], because: "It waits, if for another reason." });
    const started = Object.fromEntries(Object.entries(this.documents).filter(([name]) => !right.includes(name)).map(([name, html]) => {
      const document = html(`${listener.url}/${name}`, "document.title = 'complete'");
      return [name, this.start(this.server, `<!DOCTYPE html><title>incomplete</title><body>${document}`)];
    }));
    await listener.waitStarted(...Object.keys(started));

    const waits = async () => {
      await sleep(3.5);
      for (const [name, connection] of Object.entries(started))
        await throws(TimedOut, () => connection.more(0.05), `printed without waiting for ${name}`);
      listener.release(...Object.keys(started));
      return "complete";
    };

    const expected = await either({
      rust: waits, dotnet: async () => "incomplete", because: "A PDF without its images is wrong, and nothing in the answer says so.",
    })();
    await this.each(started, async (connection) => equal(new Pdf((await connection.readResponse()).body).title, expected));
  }

  @deviates("waiting for load")
  async test_what_never_arrives() {
    const listener = this.openGate();
    const server = await this.serve({ ...UNRESTRICTED, ReportsEngine__Browser__CommandTimeout: "00:00:04" });
    const response = await server.convert(`<!DOCTYPE html><img src="${listener.url}/image">`);
    const detail = "Failed waiting for the page: The document did not finish loading within 4s.";
    either({ rust: () => assertProblem(response, 504, "Timeout", LATE, detail),
      dotnet: () => assertConverted(response),
      because: "A PDF without its images is wrong, and nothing in the answer says so." })();
  }
}

/** An uncompressed picture of 3 MB as a URL. No two are the same, or the browser would load only one. */
function noiseImage(number: number, side = 1000) {
  const pattern = Buffer.from(range(997).map((n) => (number * 37 + n * n) % 256)), pixels = side * side * 3;
  const header = Buffer.alloc(54);
  header.write("BM");
  for (const [at, value] of [[2, 54 + pixels], [10, 54], [14, 40], [18, side], [22, side]] as const) header.writeInt32LE(value, at);
  header.writeInt16LE(1, 26); // planes
  header.writeInt16LE(24, 28); // bits per pixel
  return `data:image/bmp;base64,${Buffer.concat([header, Buffer.alloc(pixels, pattern)]).toString("base64")}`;
}

/** Scripts can keep the load event from coming. Without networking, that must not keep the PDF from coming. */
@only("rust", "The .NET server waits for the load event of no document, or for ever: NOTES.md.")
export class LoadEventTests extends Case {
  override env = {};
  override cost = 12;

  async test_a_load_event_that_never_comes() {
    const documents: Record<string, Document> = {
      "a page that stops": ["<!DOCTYPE html>" + "<p>shown</p><script>window.stop()</script>"],
      "a frame left open": ["<!DOCTYPE html>" + "<p>shown</p><iframe id=f></iframe><script>const d = f.contentDocument; d.open(); d.write('<p>in')</script>"],
      "a frame that loads for ever": ["<!DOCTYPE html>" + "<p>shown</p><iframe srcdoc='' onload='this.srcdoc = `<!--${Math.random()}-->`'></iframe>"],
      "a page left open": ["<!DOCTYPE html>" + "<script>onload = () => { document.open(); document.write('<p>shown') }</script>"],
    };
    const started = clock();
    await this.each(await this.convertAll(documents), async (response) => {
      assertConverted(response);
      includes(new Pdf(response.body).text, "shown");
    });
    below(clock() - started, 20);
  }

  async test_a_page_that_only_takes_long_is_waited_for() {
    this.needsDocker();
    const server = await this.serve({ ReportsServer__Limits__MaxRequestBodyBytes: 40_000_000 });
    assertConverted(await server.convert("<p>x"));
    await docker(["update", "--cpus", 0.2, server.name]);
    const images = range(6).map((n) => `<img src="${noiseImage(n)}">`).join("");
    const started = clock();
    const document = await server.pdf(`<!DOCTYPE html><title>incomplete</title>${images}<script>onload = () => document.title = 'complete '` +
        " + [...document.images].filter(image => image.naturalWidth == 1000).length</script>");
    equal(document.title, "complete 6");
    above(clock() - started, 4, "too fast to show anything");
  }
}

/** Chromium keeps a PDF in its temporary directory until it has been read. */
export class LargePdfTests extends Case {
  override cost = 8;

  override beforeEach() {
    this.needsDocker();
  }

  async test_a_pdf_larger_than_the_directory_is_the_documents_fault() {
    const server = await this.serve({}, { tmpfs: "/tmp:size=40m" });
    const response = await server.convert(noise(7));
    const detail = either({ rust: /PDF generation failed: The PDF is too large: the browser's temporary directory has room for \d+ MiB\.$/,
      dotnet: "PDF generation failed: IO.read failed: Read failed (-32000)",
      because: "The message says what to do about it." });
    assertProblem(response, 500, "RenderFailed", FAILED, detail);
    equal((await server.get("/health/ready")).status, 200);
    assertConverted(await server.convert(noise(1)));
  }

  @only("rust", "The .NET server blames the document for a full disk.")
  async test_in_a_full_directory_another_server_may_do_better() {
    const server = await this.serve({}, { tmpfs: "/tmp:size=40m" });
    await server.shell("head -c 30m /dev/zero > /tmp/other");
    const response = await server.convert(noise(3));
    const detail = "PDF generation failed: The browser could not store the PDF. Its temporary directory is full.";
    assertProblem(response, 503, "BrowserUnavailable", UNAVAILABLE, detail, { retryAfter: 5 });
    await server.shell("rm /tmp/other");
    assertConverted(await server.convert(noise(3)));
  }
}

/** Nothing one conversion stores is visible to another. */
export class IsolationTests extends Case {
  override env = UNRESTRICTED;
  readonly PAGE = `<!DOCTYPE html><title>pending</title><script>
    const mine = location.search.slice(1);
    const view = () => [document.cookie, localStorage.getItem('k'), sessionStorage.getItem('k')].join('|');
    const databases = () => indexedDB.databases().then(all => all.map(d => d.name).join());
    (async () => {
    const before = view() + '|' + await databases();
    if (mine) {
      document.cookie = 'k=' + mine + '; path=/; max-age=3600';
      localStorage.setItem('k', mine);
      sessionStorage.setItem('k', mine);
      await new Promise(done => { indexedDB.open(mine).onsuccess = done; });
      if (mine.startsWith('hold')) await fetch('/' + mine);
    }
    document.title = before + ' then ' + view() + '|' + await databases();
    done();
    })();
  </script>`;

  gate!: Gate;

  override beforeEach() {
    this.gate = this.openGate();
    this.gate.pages.storage = { type: "text/html", body: this.PAGE };
  }

  visit(query = "") {
    return `<script>location = '${this.gate.url}/storage?${query}'</script>`;
  }

  async test_storage_does_not_reach_the_next_conversion() {
    const first = (await this.server.pdf(this.visit("one"), { waitForSignal: "done" })).title;
    equal(first, "||| then k=one|one|one|one");
    const second = (await this.server.pdf(this.visit(), { waitForSignal: "done" })).title;
    equal(second, "||| then |||");
  }

  async test_storage_does_not_reach_a_concurrent_conversion() {
    const first = this.start(this.server, this.visit("hold-a"), { waitForSignal: "done" });
    await this.gate.waitStarted("hold-a"); // it has stored everything and still runs
    const second = this.start(this.server, this.visit("hold-b"), { waitForSignal: "done" });
    await this.gate.waitStarted("hold-b");
    equal((await this.server.pdf(this.visit(), { waitForSignal: "done" })).title, "||| then |||");
    this.gate.release("hold-a", "hold-b");
    for (const [name, connection] of [["hold-a", first], ["hold-b", second]] as const) {
      const title = (new Pdf((await connection.readResponse()).body)).title;
      equal(title, `||| then k=${name}|${name}|${name}|${name}`);
    }
  }

  async test_the_http_cache_is_not_shared() {
    this.gate.pages["cached.css"] = { type: "text/css", body: "p{color:red}", headers: { "Cache-Control": "public, max-age=3600" } };
    this.gate.pages.cached = { type: "text/html", body: '<!DOCTYPE html><link rel="stylesheet" href="/cached.css"><script>onload = () => done()</script>' };
    for (const _ of range(2))
      await this.server.pdf(`<script>location = '${this.gate.url}/cached'</script>`, { waitForSignal: "done" });
    equal(this.gate.started.filter((name) => name === "cached.css").length, 2);
  }
}
