"""What one document can do to the others in the same browser, and to the server they share."""

import time

from . import gate, pdf
from .case import FAILED, LATE, UNAVAILABLE, Case, either, only
from .server import Target
from .test_convert import NOISE

WEB_SOCKET, PIPE = ({"ReportsEngine__Browser__Transport": name} for name in ("WebSocket", "Pipe"))
UNBOUNDED = "Messages of any size reach the .NET server, and the kernel ends what outgrows its container: NOTES.md."


def needs_docker(test):
    if not Target.in_docker():
        test.skipTest("reads /proc and limits memory")


@only("rust", because=UNBOUNDED)
class LargeMessageTests(Case):
    """The browser reports every request to the server, with its URL, over the connection all documents share."""

    cost = 22

    def assert_fails_alone(self, code):
        needs_docker(self)
        server = self.serve({"ReportsEngine__Concurrency__MaxConcurrentConversions": 4}, regardless=PIPE)
        self.assert_converted(server.convert("<p>x"))
        browser, before = server.browser().pid, server.peak_memory()
        # It runs as long as the other one does, and longer.
        neighbour = self.start(
            server, "<title>neighbour</title><script>setTimeout(() => done(), 9000)</script>", waitForSignal="done")
        time.sleep(0.3)
        response = server.convert(f"<!DOCTYPE html><script>{code}</script><p>x")
        self.assertIn(response.status, (422, 500), response)
        answer = neighbour.read_response()
        self.assert_converted(answer)
        self.assertEqual(pdf.Pdf(answer.body).title, "neighbour")
        self.assertEqual(server.pdf("<title>after</title>").title, "after")
        self.assertEqual(server.browser().pid, browser)
        self.assertLess(server.peak_memory() - before, 150, "megabytes more at the peak")
        self.assertEqual(server.get("/health/ready").status, 200)

    def test_a_large_data_url_again_and_again(self):
        self.assert_fails_alone("const url = 'data:,' + 'x'.repeat(200e6); for (let i = 0; i < 3; i++) fetch(url)")

    def test_over_a_web_socket_it_takes_everybody_along(self):
        # The price of that setting: such a message can only be skipped on a pipe. The browser is replaced.
        needs_docker(self)
        server = self.serve({"ReportsEngine__Concurrency__MaxConcurrentConversions": 4}, regardless=WEB_SOCKET)
        self.assert_converted(server.convert("<p>x"))
        browser, before = server.browser().pid, server.peak_memory()
        neighbour = self.start(server, "<p>x", waitForSignal="never")
        response = server.convert("<!DOCTYPE html><script>setTimeout(() => fetch('data:,' + 'x'.repeat(80e6)), 500)</script>",
                                  waitForSignal="never")
        detail = "Failed waiting for the page: The DevTools connection to the browser was lost."
        for answer in (response, neighbour.read_response()):
            self.assert_problem(answer, 503, "BrowserUnavailable", UNAVAILABLE, detail, retry_after=5)
        self.assertEqual(server.pdf("<title>after</title>").title, "after")
        self.assertNotEqual(server.browser().pid, browser)
        self.assertLess(server.peak_memory() - before, 150, "megabytes more at the peak")

    def test_one_message_over_half_a_gigabyte(self):
        # A WebSocket does not even carry it: the browser drops messages above 256 MiB. Each quotation mark takes two bytes in the message.
        self.assert_fails_alone("fetch('data:,' + '\"'.repeat(275e6))")


@only("rust", because=UNBOUNDED)
class MemoryTests(Case):
    """Documents that take all the memory they can get, in a container that has 1 GiB."""

    cost = 20
    BOMBS = {
        "typed arrays": "const kept = []; for (;;) kept.push(new Uint8Array(3e7).fill(1))",
        "small typed arrays": "const kept = []; for (;;) kept.push(new Uint8Array(1e6).fill(1))",
        "script objects": "const kept = []; for (let i = 0;; i++) kept.push(new Array(1e6).fill(i + 0.5))",
        "elements": "for (;;) { const e = document.createElement('div'); e.innerHTML = '<p>x</p>'.repeat(1e4); document.body.append(e) }",
        "canvases": "for (;;) { const c = document.createElement('canvas'); c.width = c.height = 4000;"
                    " c.getContext('2d').fillRect(0, 0, 4000, 4000); document.body.append(c) }",
    }

    def test_a_memory_bomb_ends_alone(self):
        needs_docker(self)
        held = self.open_gate()
        server = self.serve({
            **gate.ENV, "ReportsEngine__Concurrency__MaxConcurrentConversions": 2, "ReportsEngine__ConversionTimeout": "00:01:00",
        }, memory="1g")
        browser = server.browser().pid
        for number, (label, code) in enumerate(self.BOMBS.items()):
            with self.subTest(label):
                name, killed = f"neighbour-{number}", oom_kills(server)
                neighbour = self.start(server, held.document(name))
                held.wait_started(name)
                started = time.monotonic()
                # A script may survive that it gets no more memory, and its page is then printed.
                response = server.convert(f"<!DOCTYPE html><body><script>{code}</script>")
                self.assertIn(response.status, (200, 500), response)
                # On a machine that dumps the memory of crashed processes, a page took half a minute to end.
                self.assertLess(time.monotonic() - started, 15)
                held.release(name)
                self.assert_converted(neighbour.read_response())
                self.assertEqual(oom_kills(server) - killed, 0, "processes killed by the kernel")
                self.assertEqual(server.browser().pid, browser)
                self.assertEqual(server.get("/health/ready").status, 200)
                self.assert_converted(server.convert("<p>x"))


    def test_a_document_that_fills_the_browser_ends_no_more_than_that(self):
        # Blobs, and what a page remembers of its history, are in the process that all documents share.
        needs_docker(self)
        server = self.serve({"ReportsEngine__Concurrency__MaxConcurrentConversions": 1}, memory="1g")
        for label, code in {
            "blobs": "window.kept = []; for (let i = 0; i < 200; i++) kept.push(new Blob([new Uint8Array(1e7).fill(i)]))",
            "history": "for (let i = 0; i < 60; i++) history.pushState(i + 'x'.repeat(15e6), '')",
        }.items():
            with self.subTest(label):
                response = server.convert(f"<!DOCTYPE html><body><script>{code}</script>")
                self.assertIn(response.status, (500, 503), response)
                self.assertEqual(oom_kills(server), 0, "processes killed by the kernel")
                self.assertEqual(server.get("/health/ready").status, 200)
                self.assert_converted(server.convert("<p>x"))

    def test_a_large_pdf_fits_into_the_browser(self):
        # 100 MB is what DIFFERENCES.md promises for 1 GiB: it needs 700 MiB, and 150 MB need nearly all.
        needs_docker(self)
        # Some machines allow twice the usual 8 MiB, which counts in full for each of the browser's threads.
        server = self.serve(
            {"ReportsEngine__Concurrency__MaxConcurrentConversions": 1}, memory="1g", stack=16 << 20)
        browser = server.browser().pid
        response = server.convert(NOISE % 13)
        self.assert_converted(response)
        self.assertGreater(len(response.body), 99e6)
        self.assertEqual((server.browser().pid, oom_kills(server)), (browser, 0))


def oom_kills(server):
    """How often the kernel killed a process of the container for want of memory."""
    events = dict(line.split() for line in server.shell("cat /sys/fs/cgroup/memory.events").splitlines())
    return int(events["oom_kill"])


class DialogTests(Case):
    """Nobody answers a dialog."""

    env = {"ReportsEngine__Browser__CommandTimeout": "00:00:05"}

    def test_a_dialog_does_not_block(self):
        documents = {
            label: (f"<!DOCTYPE html><title>t</title><script>{code}</script><p>after", {})
            for label, code in {"alert": "alert(1)", "confirm": "confirm(1)", "prompt": "prompt(1)"}.items()
        }

        def assert_printed(response):
            self.assert_converted(response)
            self.assertEqual(pdf.Pdf(response.body).text, "after")

        def assert_stuck(response):
            detail = "Failed to set HTML content: The browser did not answer Page.setDocumentContent within 5s."
            self.assert_problem(response, 504, "Timeout", LATE, detail)

        expected = either(
            rust=assert_printed, dotnet=assert_stuck, because="The content after it is what the caller wants.")
        for label, response in self.convert_all(documents).items():
            with self.subTest(label):
                expected(response)

    def test_other_requests_for_attention_do_nothing(self):
        for code in ("print()", "onbeforeunload = event => { event.preventDefault(); return 'x' }"):
            with self.subTest(code):
                self.assertEqual(self.server.pdf(f"<!DOCTYPE html><script>{code}</script><p>after").text, "after")

    def test_a_window_that_closes(self):
        response = self.server.convert("<p>x<script>window.close()</script>")
        detail = "Failed waiting for the page: The page crashed or was closed while it was rendering."
        self.assert_problem(response, 500, "RenderFailed", FAILED, detail)


class PortTests(Case):
    """Who listens in the server's container. What listens there can be reached by a document's requests."""

    def listeners(self, server):
        """The server's process, and the others, as the ports each listens on."""
        script = (
            "cat /proc/net/tcp /proc/net/tcp6 | awk '$4 == \"0A\" { print $2, $10 }' | while read address inode; do "
            f"if ls -l /proc/{server.process().pid}/fd | grep -qF \"socket:[$inode]\"; then echo own $address; "
            "else echo other $address; fi; done"
        )
        found = {"own": [], "other": []}
        for line in server.shell(script, root=True).splitlines():
            owner, address = line.split()
            host, port = address.split(":")
            found[owner].append(int(port, 16) if int(host, 16) == 0 else "loopback")
        return found

    def check(self, transport, others):
        needs_docker(self)
        server = self.serve({}, regardless=transport)
        self.assert_converted(server.convert("<p>x"))
        found = self.listeners(server)
        # The server's second port is the proxy that refuses the browser what the policy does not allow.
        self.assertEqual((sorted(map(str, found["own"])), found["other"]), (["8080", "loopback"], others))

    def test_the_browser_listens_on_loopback_at_most(self):
        self.check(WEB_SOCKET, ["loopback"])

    @only("rust", because="The .NET server has no such setting.")
    def test_with_the_pipe_the_browser_listens_nowhere(self):
        self.check(PIPE, [])
