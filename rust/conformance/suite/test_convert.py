"""POST /convert: the success response, and how the request may travel."""

import base64
import random
import re
import struct
import time

from . import gate, pdf
from .case import FAILED, LATE, UNAVAILABLE, Case, deviates, either, only
from .server import Target, docker, encode, json_headers

# Noise does not compress, so each canvas adds about 7.7 MB to the PDF.
NOISE = """<!DOCTYPE html><title>noise</title><script>
addEventListener('DOMContentLoaded', () => {
  for (let page = 0; page < %d; page++) {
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
</script><body>"""


def sections(count, words=0):
    body = "".join(
        f"<section>page{n}marker {'lorem ' * words}</section>" for n in range(1, count + 1)
    )
    return f"<!DOCTYPE html><style>section{{break-after:page}}</style>{body}"


class SuccessTests(Case):
    env = {}

    def test_answers_the_pdf_as_an_attachment(self):
        response = self.server.convert("<!DOCTYPE html><title>Hi</title><h1>Hello, PDF</h1>")
        self.assert_converted(response)
        self.assertEqual(response.header("content-type"), "application/pdf")
        self.assertEqual(
            response.header("content-disposition"),
            "attachment; filename=output.pdf; filename*=UTF-8''output.pdf",
        )
        self.assertIsNone(response.header("retry-after"))
        document = pdf.Pdf(response.body)  # checks %PDF- and %%EOF
        self.assertEqual((document.title, document.text, len(document.pages)), ("Hi", "Hello,PDF", 1))

    def test_streams_with_chunked_encoding_and_no_length(self):
        response = self.server.convert("<p>x")
        self.assert_converted(response)
        self.assertEqual(response.header("transfer-encoding"), "chunked")
        self.assertIsNone(response.header("content-length"))

    def test_a_large_pdf_arrives_in_many_chunks(self):
        response = self.server.convert(NOISE % 2)
        self.assert_converted(response)
        self.assertGreater(len(response.body), 10_000_000)
        self.assertGreater(len(response.chunks), 5)
        self.assertLess(max(response.chunks), len(response.body) // 2)
        self.assertEqual(len(pdf.Pdf(response.body).pages), 2)

    def test_a_document_of_many_pages(self):
        document = self.server.pdf(sections(150, words=60))
        self.assertEqual(len(document.pages), 150)
        self.assertTrue(document.pages[149].text.startswith("page150marker"))

    def test_html_larger_than_a_megabyte(self):
        filler = "".join(random.Random(1).choices("abcdefghij", k=1_500_000))
        document = self.server.pdf(
            f"<!DOCTYPE html><title>big</title><!--{filler}--><p>after</p><script>"
            "document.title = document.documentElement.previousSibling === null ? 'none' :"
            " document.querySelector('p').textContent</script>"
        )
        self.assertEqual(document.text, "after")

    def test_text_keeps_its_characters(self):
        text = "Grüße–€5·naïve«ok»"
        document = self.server.pdf(f"<!DOCTYPE html><title>{text}\U0001f600</title><p>{text}</p>")
        self.assertEqual((document.title, document.text), (text + "\U0001f600", text))

    def test_the_rendering_mode_is_the_documents(self):
        script = "<script>document.title = document.compatMode</script>"
        self.assertEqual(self.server.pdf("<!DOCTYPE html><title>x</title>" + script).title, "CSS1Compat")
        self.assertEqual(self.server.pdf("<title>x</title>" + script).title, "BackCompat")

    def test_scripts_see_a_blank_address(self):
        document = self.server.pdf("<!DOCTYPE html><title>x</title><script>document.title = location.href</script>")
        self.assertEqual(document.title, "about:blank")

    def test_a_script_error_does_not_fail_the_conversion(self):
        document = self.server.pdf("<!DOCTYPE html><title>ok</title><script>throw new Error('x')</script>")
        self.assertEqual(document.title, "ok")

    def test_accept_does_not_change_a_success(self):
        for accept in ("application/pdf", "application/json", "text/html"):
            with self.subTest(accept):
                self.assert_converted(self.server.convert("<p>x", headers=[("Accept", accept)]))

    def test_many_conversions_at_once_keep_their_documents(self):
        # Four per caller are admitted, so four at a time; each answer must match its request.
        for batch in range(3):
            names = [f"document-{batch}-{n}" for n in range(4)]
            connections = [self.start(self.server, f"<title>{name}</title>") for name in names]
            for name, connection in zip(names, connections):
                response = connection.read_response()
                self.assert_converted(response)
                self.assertEqual(pdf.Pdf(response.body).title, name)


class TransportTests(Case):
    env = {}
    cost = 8
    body = encode({"html": "<!DOCTYPE html><title>sent</title>"})

    def assert_sent(self, response):
        self.assert_converted(response)
        self.assertEqual(pdf.Pdf(response.body).title, "sent")

    def test_a_connection_serves_several_requests(self):
        with self.server.connect() as connection:
            for _ in range(3):
                connection.send_request("POST", "/convert", json_headers("application/json", []), self.body)
                self.assert_sent(connection.read_response())
            connection.send_request("POST", "/convert", json_headers("application/json", []), b"{")
            self.assertEqual(connection.read_response().status, 400)
            connection.send_request("POST", "/convert", json_headers("application/json", []), self.body)
            self.assert_sent(connection.read_response())

    def test_pipelined_requests_are_answered_in_order(self):
        with self.server.connect() as connection:
            for name in ("one", "two", "three"):
                connection.send_request(
                    "POST", "/convert", json_headers("application/json", []), encode({"html": f"<title>{name}</title>"})
                )
            titles = [pdf.Pdf(connection.read_response().body).title for _ in range(3)]
        self.assertEqual(titles, ["one", "two", "three"])

    def test_connection_close_is_honored(self):
        with self.server.connect() as connection:
            headers = json_headers("application/json", [("Connection", "close")])
            connection.send_request("POST", "/convert", headers, self.body)
            response = connection.read_response()
            self.assert_sent(response)
            self.assertEqual(response.header("connection"), "close")
            self.assertTrue(connection.closed_by_server())

    def test_http_1_0_gets_a_body_that_ends_with_the_connection(self):
        with self.server.connect() as connection:
            connection.send(
                b"POST /convert HTTP/1.0\r\nContent-Type: application/json\r\nContent-Length: %d\r\n\r\n%s"
                % (len(self.body), self.body)
            )
            response = connection.read_response()
        self.assertIsNone(response.header("transfer-encoding"))
        self.assert_sent(response)

    def test_a_chunked_body(self):
        with self.server.connect() as connection:
            headers = json_headers("application/json", [("Transfer-Encoding", "chunked")])
            connection.send_head("POST", "/convert", headers)
            for start in range(0, len(self.body), 7):
                connection.send_chunk(self.body[start:start + 7])
            connection.end_chunks()
            self.assert_sent(connection.read_response())

    def test_a_body_that_arrives_slowly(self):
        with self.server.connect() as connection:
            headers = json_headers("application/json", [("Content-Length", str(len(self.body)))])
            connection.send_head("POST", "/convert", headers)
            for byte in range(0, len(self.body), 5):
                connection.send(self.body[byte:byte + 5])
                time.sleep(0.05)
            self.assert_sent(connection.read_response())

    def test_expect_100_continue(self):
        with self.server.connect() as connection:
            headers = json_headers(
                "application/json", [("Content-Length", str(len(self.body))), ("Expect", "100-continue")]
            )
            connection.send_head("POST", "/convert", headers)
            line = connection._line()
            self.assertEqual(line, b"HTTP/1.1 100 Continue")
            self.assertEqual(connection._line(), b"")
            connection.send(self.body)
            self.assert_sent(connection.read_response())

    def test_a_body_that_stalls_times_out(self):
        with self.server.connect() as connection:
            headers = json_headers("application/json", [("Content-Length", "1000")])
            connection.send_head("POST", "/convert", headers)
            connection.send(b'{"html":')
            started = time.monotonic()
            response = connection.read_response()
        self.assert_problem(response, 408, "Timeout", "Request Timeout")
        self.assertGreater(time.monotonic() - started, 4)

    def test_malformed_http_is_refused_without_a_body(self):
        for label, request in {
            "no request line": b"NONSENSE\r\n\r\n",
            "no host": b"GET /health/live HTTP/1.1\r\n\r\n",
            "a length that is no number": b"POST /convert HTTP/1.1\r\nHost: a\r\nContent-Length: x\r\n\r\n",
        }.items():
            with self.subTest(label), self.server.connect() as connection:
                connection.send(request)
                response = connection.read_response()
                self.assertEqual((response.status, response.body), (400, b""))
                self.assertTrue(connection.closed_by_server())

    def test_malformed_chunks_are_a_bad_request(self):
        with self.server.connect() as connection:
            headers = json_headers("application/json", [("Transfer-Encoding", "chunked")])
            connection.send_head("POST", "/convert", headers)
            connection.send(b"zz\r\n")
            self.assertEqual(connection.read_response().status, 400)


class LoadingTests(Case):
    """What the engine waits for before it prints."""

    env = gate.ENV

    def setUp(self):
        self.gate = self.open_gate()

    def hold(self, name, html, seconds):
        """Converts `html` while the listener holds back `name`; returns the PDF."""
        connection = self.start(self.server, html)
        self.gate.wait_started(name)
        connection.socket.settimeout(seconds)
        with self.assertRaises(TimeoutError, msg=f"printed without waiting for {name}"):
            connection.read_head()
        connection.socket.settimeout(60)
        self.gate.release(name)
        return pdf.Pdf(connection.read_response().body)

    def test_waits_for_scripts(self):
        html = self.gate.document("script", "<p>after</p><script>onload = () => document.title = 'loaded'</script>")
        document = self.hold("script", html, 2.5)
        self.assertEqual((document.title, document.text), ("loaded", "after"))

    def test_waits_for_images(self):
        html = f'<!DOCTYPE html><title>x</title><img src="{self.gate.url}/image">' \
               "<script>onload = () => document.title = 'loaded'</script>"
        document = self.hold("image", html, 0.7)
        self.assertEqual(document.title, "loaded")
        self.assertIn((0, 0, 1), [color for color, _ in document.pages[0].fills])

    def test_does_not_wait_for_what_starts_after_load(self):
        document = self.server.pdf(
            "<!DOCTYPE html><title>early</title><script>"
            "onload = () => setTimeout(() => document.title = 'late', 3000)</script>"
        )
        self.assertEqual(document.title, "early")

    def test_waits_for_images_in_data_urls(self):
        image = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='96' height='96'%3E" \
                "%3Crect width='96' height='96' fill='%23f00'/%3E%3C/svg%3E"
        document = self.server.pdf(f'<!DOCTYPE html><img src="{image}">')
        self.assertIn((1, 0, 0), [color for color, _ in document.pages[0].fills])

    def test_waits_for_web_fonts(self):
        html = (
            "<!DOCTYPE html><title>pending</title><p id=p>text</p><script>"
            "const font = new FontFace('held', `url(" + self.gate.url + "/font)`); document.fonts.add(font);"
            "p.style.fontFamily = 'held'; document.fonts.ready.then(() => document.title = 'fonts settled');"
            "</script>"
        )
        self.assertEqual(self.hold("font", html, 2.5).title, "fonts settled")

    def test_a_document_that_navigates(self):
        self.gate.pages["second"] = ("text/html", "<!DOCTYPE html><title>second</title><p>second page</p>")
        document = self.server.pdf(f"<title>first</title><script>location = '{self.gate.url}/second'</script>")
        self.assertIn(document.title, either(
            rust=["second"], dotnet=["first", "second"], because="A document that is about to be replaced has not loaded."))

    def test_a_signal_survives_navigation(self):
        self.gate.pages["second"] = (
            "text/html", "<!DOCTYPE html><title>second</title><script>window.done()</script>",
        )
        document = self.server.pdf(
            f"<title>first</title><script>location = '{self.gate.url}/second'</script>", waitForSignal="done"
        )
        self.assertEqual(document.title, "second")

    def test_a_signal_replaces_the_wait_for_load(self):
        # The image arrives late, and the signal comes before it.
        html = f'<!DOCTYPE html><title>signaled</title><img src="{self.gate.url}/image-late"><script>done()</script>'
        self.assertEqual(self.server.pdf(html, waitForSignal="done").title, "signaled")


class SlowLoadingTests(Case):
    """Resources that take longer than the two seconds Chromium waits for when it prints."""

    env = {
        **gate.ENV, "ReportsEngine__Concurrency__MaxConcurrentConversions": 8,
        "ReportsServer__Limits__MaxConcurrentRequestsPerCaller": 9,
    }
    DONE = "document.title = 'complete'"
    # What each asks the listener for is named after it.
    DOCUMENTS = {
        "image": '<img src="{}" onload="{done}">',
        "image-lazy": '<div style="height:200in"></div><img loading=lazy src="{}" onload="{done}">',
        "image-in-a-frame": '<iframe srcdoc="<img src={} onload=&quot;parent.{done}&quot;>"></iframe>',
        "image-added": "<script>onload = () => {{ const i = new Image; i.src = '{}'; i.onload = () => {done}; document.body.append(i) }}</script>",
        # What arrives is no style sheet, but it has arrived.
        "style": '<link rel=stylesheet href="{}" onload="{done}" onerror="{done}">',
        "script": '<script async src="{}" onload="{done}"></script>',
        "frame": '<iframe src="{}" onload="{done}"></iframe>',
        "frame-added": "<script>onload = () => {{ const f = document.createElement('iframe'); f.src = '{}'; f.onload = () => {done};"
                       " document.body.append(f) }}</script>",
    }

    @deviates("waiting for load")
    def test_what_is_slow_is_waited_for(self):
        listener = self.open_gate()
        started = {}
        # .NET waits for the fonts of a style sheet in the body, for as long as it takes. So it gets that right.
        for name, html in self.DOCUMENTS.items():
            if name in either(rust=[], dotnet=["style"], because="It waits, if for another reason."):
                continue
            html = "<!DOCTYPE html><title>incomplete</title><body>" + html.format(f"{listener.url}/{name}", done=self.DONE)
            started[name] = self.start(self.server, html)
        for name in started:
            listener.wait_started(name)

        def waits():
            deadline = time.monotonic() + 3.5
            for name, connection in started.items():
                connection.socket.settimeout(max(deadline - time.monotonic(), 0.05))
                with self.assertRaises(TimeoutError, msg=f"printed without waiting for {name}"):
                    connection.read_head()
                connection.socket.settimeout(60)
            listener.release(*started)
            return "complete"

        expected = either(
            rust=waits, dotnet=lambda: "incomplete", because="A PDF without its images is wrong, and nothing in the answer says so.")()
        for name, connection in started.items():
            with self.subTest(name):
                self.assertEqual(pdf.Pdf(connection.read_response().body).title, expected)

    @deviates("waiting for load")
    def test_what_never_arrives(self):
        listener = self.open_gate()
        server = self.serve({**gate.ENV, "ReportsEngine__Browser__CommandTimeout": "00:00:04"})
        response = server.convert(f'<!DOCTYPE html><img src="{listener.url}/image">')
        detail = "Failed waiting for the page: The document did not finish loading within 4s."
        either(
            rust=lambda: self.assert_problem(response, 504, "Timeout", LATE, detail),
            dotnet=lambda: self.assert_converted(response),
            because="A PDF without its images is wrong, and nothing in the answer says so.",
        )()


def noise_image(number, side=1000):
    """An uncompressed picture of 3 MB as a URL. No two are the same, or the browser would load only one."""
    pixels = bytes((number * 37 + n * n) % 256 for n in range(997)) * (side * side * 3 // 997 + 1)
    header = b"BM" + struct.pack("<IIIIiiHHIIiiII", 54 + side * side * 3, 0, 54, 40, side, side, 1, 24, 0, 0, 0, 0, 0, 0)
    return "data:image/bmp;base64," + base64.b64encode(header + pixels[: side * side * 3]).decode()


@only("rust", because="The .NET server waits for the load event of no document, or for ever: NOTES.md.")
class LoadEventTests(Case):
    """Scripts can keep the load event from coming. Without networking, that must not keep the PDF from coming."""

    env = {}
    cost = 12

    def test_a_load_event_that_never_comes(self):
        documents = {
            "a page that stops": "<p>shown</p><script>window.stop()</script>",
            "a frame left open": "<p>shown</p><iframe id=f></iframe><script>const d = f.contentDocument; d.open(); d.write('<p>in')</script>",
            "a frame that loads for ever": "<p>shown</p><iframe srcdoc='' onload='this.srcdoc = `<!--${Math.random()}-->`'></iframe>",
            "a page left open": "<script>onload = () => { document.open(); document.write('<p>shown') }</script>",
        }
        started = time.monotonic()
        for label, response in self.convert_all({k: ("<!DOCTYPE html>" + v, {}) for k, v in documents.items()}).items():
            with self.subTest(label):
                self.assert_converted(response)
                self.assertIn("shown", pdf.Pdf(response.body).text)
        self.assertLess(time.monotonic() - started, 20)

    def test_a_page_that_only_takes_long_is_waited_for(self):
        if not Target.in_docker():
            self.skipTest("limits the processor")
        server = self.serve({"ReportsServer__Limits__MaxRequestBodyBytes": 40_000_000})
        self.assert_converted(server.convert("<p>x"))
        docker("update", "--cpus", "0.2", server.name)
        images = "".join(f'<img src="{noise_image(n)}">' for n in range(6))
        started = time.monotonic()
        document = server.pdf(
            f"<!DOCTYPE html><title>incomplete</title>{images}<script>onload = () => document.title = 'complete '"
            " + [...document.images].filter(image => image.naturalWidth == 1000).length</script>")
        self.assertEqual(document.title, "complete 6")
        self.assertGreater(time.monotonic() - started, 4, "too fast to show anything")


class LargePdfTests(Case):
    """Chromium keeps a PDF in its temporary directory until it has been read."""

    cost = 8

    def setUp(self):
        if not Target.in_docker():
            self.skipTest("needs a small temporary directory")

    def test_a_pdf_larger_than_the_directory_is_the_documents_fault(self):
        server = self.serve({}, tmpfs="/tmp:size=40m")
        response = server.convert(NOISE % 7)
        detail = either(
            rust=re.compile(r"PDF generation failed: The PDF is too large: the browser's temporary directory has room for \d+ MiB\.\Z"),
            dotnet="PDF generation failed: IO.read failed: Read failed (-32000)",
            because="The message says what to do about it.")
        self.assert_problem(response, 500, "RenderFailed", FAILED, detail)
        self.assertEqual(server.get("/health/ready").status, 200)
        self.assert_converted(server.convert(NOISE % 1))

    @only("rust", because="The .NET server blames the document for a full disk.")
    def test_in_a_full_directory_another_server_may_do_better(self):
        server = self.serve({}, tmpfs="/tmp:size=40m")
        server.shell("head -c 30m /dev/zero > /tmp/other")
        response = server.convert(NOISE % 3)
        detail = "PDF generation failed: The browser could not store the PDF. Its temporary directory is full."
        self.assert_problem(response, 503, "BrowserUnavailable", UNAVAILABLE, detail, retry_after=5)
        server.shell("rm /tmp/other")
        self.assert_converted(server.convert(NOISE % 3))


class IsolationTests(Case):
    """Nothing one conversion stores is visible to another."""

    env = gate.ENV
    PAGE = """<!DOCTYPE html><title>pending</title><script>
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
    </script>"""

    def setUp(self):
        self.gate = self.open_gate()
        self.gate.pages["storage"] = ("text/html", self.PAGE)

    def visit(self, query=""):
        return f"<script>location = '{self.gate.url}/storage?{query}'</script>"

    def test_storage_does_not_reach_the_next_conversion(self):
        first = self.server.pdf(self.visit("one"), waitForSignal="done").title
        self.assertEqual(first, "||| then k=one|one|one|one")
        second = self.server.pdf(self.visit(), waitForSignal="done").title
        self.assertEqual(second, "||| then |||")

    def test_storage_does_not_reach_a_concurrent_conversion(self):
        first = self.start(self.server, self.visit("hold-a"), waitForSignal="done")
        self.gate.wait_started("hold-a")  # it has stored everything and still runs
        second = self.start(self.server, self.visit("hold-b"), waitForSignal="done")
        self.gate.wait_started("hold-b")
        self.assertEqual(self.server.pdf(self.visit(), waitForSignal="done").title, "||| then |||")
        self.gate.release("hold-a", "hold-b")
        for name, connection in (("hold-a", first), ("hold-b", second)):
            title = pdf.Pdf(connection.read_response().body).title
            self.assertEqual(title, f"||| then k={name}|{name}|{name}|{name}")

    def test_the_http_cache_is_not_shared(self):
        self.gate.pages["cached.css"] = ("text/css", "p{color:red}", ("Cache-Control", "public, max-age=3600"))
        self.gate.pages["cached"] = (
            "text/html", '<!DOCTYPE html><link rel="stylesheet" href="/cached.css"><script>onload = () => done()</script>',
        )
        for _ in range(2):
            self.server.pdf(f"<script>location = '{self.gate.url}/cached'</script>", waitForSignal="done")
        self.assertEqual(self.gate.started.count("cached.css"), 2)
