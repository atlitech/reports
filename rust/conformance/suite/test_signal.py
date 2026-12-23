"""waitForSignal and waitTimeoutSeconds."""

import re
import time

from .case import NO_SIGNAL, Case, either, only

RANGE = (
    "waitTimeoutSeconds must be between 0 and 4294967 seconds (about 49 days), "
    "or -0.001 to wait until the request is canceled."
)


class SignalTests(Case):
    env = {}

    def assert_timeout(self, response, name, seconds):
        self.assert_problem(
            response, 422, "SignalTimeout", NO_SIGNAL, f"Timed out waiting for signal '{name}' after {seconds}s"
        )

    def test_prints_once_called(self):
        html = "<!DOCTYPE html><title>called</title><p>text</p><script>window.pdfReady()</script>"
        document = self.server.pdf(html, waitForSignal="pdfReady")
        self.assertEqual((document.title, document.text), ("called", "text"))

    def test_waits_until_it_is_called(self):
        started = time.monotonic()
        document = self.server.pdf(
            "<!DOCTYPE html><title>early</title><script>"
            "setTimeout(() => { document.title = 'late'; document.body.append('added'); done() }, 1000)</script>",
            waitForSignal="done",
        )
        self.assertGreaterEqual(time.monotonic() - started, 1)
        self.assertEqual((document.title, document.text), ("late", "added"))

    def test_never_called(self):
        for seconds in (0.5, 0.25, 1):
            with self.subTest(seconds):
                started = time.monotonic()
                response = self.server.convert("<p>x", waitForSignal="pdfReady", waitTimeoutSeconds=seconds)
                self.assertGreaterEqual(time.monotonic() - started, seconds)
                self.assert_timeout(response, "pdfReady", seconds)

    def test_called_after_the_timeout(self):
        html = "<script>setTimeout(() => done(), 1500)</script>"
        self.assert_timeout(self.server.convert(html, waitForSignal="done", waitTimeoutSeconds=0.5), "done", "0.5")

    def test_a_timeout_of_zero(self):
        self.assert_timeout(self.server.convert("<p>x", waitForSignal="done", waitTimeoutSeconds=0), "done", 0)

    def test_another_function_is_not_the_signal(self):
        html = "<script>window.other = () => {}; other(); try { Done() } catch {}</script>"
        self.assert_timeout(self.server.convert(html, waitForSignal="done", waitTimeoutSeconds=0.5), "done", "0.5")

    def test_an_infinite_timeout_waits(self):
        html = "<!DOCTYPE html><title>t</title><script>setTimeout(() => done(), 700)</script>"
        self.assertEqual(self.server.pdf(html, waitForSignal="done", waitTimeoutSeconds=-0.001).title, "t")

    def test_the_longest_timeout_is_accepted(self):
        html = "<!DOCTYPE html><title>t</title><script>done()</script>"
        self.assertEqual(self.server.pdf(html, waitForSignal="done", waitTimeoutSeconds=4294967).title, "t")

    def test_a_blank_name(self):
        for name in ("", " ", "\t\n", "\u00a0"):
            with self.subTest(repr(name)):
                self.assert_invalid(self.server.convert("<p>x", waitForSignal=name), "The signal name must not be blank.")

    def test_a_long_name(self):
        def document(name):
            return f"<!DOCTYPE html><title>t</title><script>window['{name}']()</script>"

        for name in ("s" * 256, "é" * 256):
            with self.subTest(name[0]):
                self.assertEqual(self.server.pdf(document(name), waitForSignal=name).title, "t")
        response = self.server.convert(document("s" * 257), waitForSignal="s" * 257)
        either(
            rust=lambda: self.assert_invalid(response, re.compile("signal", re.I)),
            dotnet=lambda: self.assert_converted(response),
            because="The name goes into error messages and logs; no real one is this long.",
        )()

    def test_a_negative_timeout(self):
        for seconds in (-1, -0.002, -0.0004, -4294967):
            with self.subTest(seconds):
                self.assert_invalid(
                    self.server.convert("<p>x", waitForSignal="done", waitTimeoutSeconds=seconds),
                    "The signal wait timeout must not be negative.",
                )

    def test_a_timeout_out_of_range(self):
        for seconds in ("4294967.001", "-4294967.5", "1e999", "-1e999", '"NaN"', '"Infinity"', '"-Infinity"'):
            for signal in ("", '"waitForSignal":"done",'):
                with self.subTest(seconds + signal):
                    body = '{"html":"<p>x","options":{%s"waitTimeoutSeconds":%s}}' % (signal, seconds)
                    self.assert_invalid(self.server.post(body), RANGE)

    def test_without_a_signal_a_negative_timeout_does_not_matter(self):
        for seconds in (-1, -0.001, 0, -4294967):
            with self.subTest(seconds):
                self.assert_converted(self.server.convert("<p>x", waitTimeoutSeconds=seconds))

    def test_the_document_stays_in_standards_mode(self):
        html = "<!DOCTYPE html><title>x</title><script>document.title = document.compatMode; done()</script>"
        self.assertEqual(self.server.pdf(html, waitForSignal="done").title, "CSS1Compat")

    def test_the_document_is_not_altered(self):
        html = (
            "<!DOCTYPE html><html><head><title>x</title></head><body><script>"
            "document.title = [document.childNodes.length, document.head.children.length,"
            " document.scripts.length].join(); done()</script></body></html>"
        )
        self.assertEqual(self.server.pdf(html, waitForSignal="done").title, "2,1,1")

    def test_it_exists_before_the_documents_first_script(self):
        html = "<!DOCTYPE html><script>const kind = typeof window.done + done.length</script><title>x</title>" \
               "<script>document.title = kind; done()</script>"
        self.assertEqual(self.server.pdf(html, waitForSignal="done").title, "function0")

    def test_names_are_not_code(self):
        for name in ("my-signal.ready", "a\"b'c\\", "</script>", "prêt", "\U0001f600", "a b"):
            with self.subTest(name):
                encoded = "".join(f"\\u{unit:04x}" for unit in utf16(name))
                html = f"<!DOCTYPE html><title>t</title><script>window['{encoded}']()</script>"
                self.assertEqual(self.server.pdf(html, waitForSignal=name, waitTimeoutSeconds=5).title, "t")

    def test_calling_it_twice_is_harmless(self):
        html = "<!DOCTYPE html><title>t</title><script>done(); done(1, 2)</script>"
        self.assertEqual(self.server.pdf(html, waitForSignal="done").title, "t")

    def test_a_frame_may_signal(self):
        html = "<!DOCTYPE html><title>t</title><iframe srcdoc='<script>window.done()</script>'></iframe>"
        self.assertEqual(self.server.pdf(html, waitForSignal="done", waitTimeoutSeconds=10).title, "t")

    def test_without_the_option_there_is_no_such_function(self):
        self.server.pdf("<script>done()</script>", waitForSignal="done")
        document = self.server.pdf("<!DOCTYPE html><title>x</title><script>document.title = typeof window.done</script>")
        self.assertEqual(document.title, "undefined")


class DefaultTimeoutTests(Case):
    env = {}
    cost = 31

    def test_the_default_is_thirty_seconds(self):
        started = time.monotonic()
        response = self.server.convert("<p>x", waitForSignal="done")
        self.assertGreaterEqual(time.monotonic() - started, 30)
        self.assert_problem(
            response, 422, "SignalTimeout", NO_SIGNAL, "Timed out waiting for signal 'done' after 30s"
        )


@only("rust", because="The .NET server has no ReportsEngine:MaxSignalWait.")
class LongestWaitTests(Case):
    env = {"ReportsEngine__MaxSignalWait": "00:00:01"}

    def test_a_longer_wait_is_cut_short_and_not_refused(self):
        for options, ending in (({}, "1s, the longest this server waits"), ({"waitTimeoutSeconds": -0.001}, "1s, the longest this server waits"),
                                ({"waitTimeoutSeconds": 1}, "1s"), ({"waitTimeoutSeconds": 0.5}, "0.5s")):
            with self.subTest(options):
                started = time.monotonic()
                response = self.server.convert("<p>x", waitForSignal="done", **options)
                self.assertLess(time.monotonic() - started, 10)
                self.assert_problem(
                    response, 422, "SignalTimeout", NO_SIGNAL, f"Timed out waiting for signal 'done' after {ending}")
        html = "<!DOCTYPE html><title>t</title><script>setTimeout(() => done(), 300)</script>"
        self.assertEqual(self.server.pdf(html, waitForSignal="done", waitTimeoutSeconds=60).title, "t")


def utf16(text):
    data = text.encode("utf-16-be")
    return [int.from_bytes(data[i:i + 2], "big") for i in range(0, len(data), 2)]
