"""Health endpoints, a browser that fails, and shutdown."""

import re
import shutil
import time

from . import gate, http, pdf
from .case import FAILED, LATE, REFUSAL_CLOSES, UNAVAILABLE, Case, either, only
from .server import LABEL, RUN, Target, docker, wait_for
from .test_convert import NOISE


FALSE = "/bin/false" if Target.in_docker() else shutil.which("false")  # a "browser" that exits at once
# Whether the connection or its reader notices first is a race.
CONNECTION_LOST = re.compile(
    r"\AFailed waiting for the page: The DevTools connection (was closed|to the browser was lost)\.\Z"
)


def details(server):
    return server.get("/health/details").json()


class HealthTests(Case):
    env = {}

    def test_probes(self):
        for path in ("/health/live", "/health/ready"):
            with self.subTest(path):
                response = self.server.get(path)
                self.assertEqual((response.status, response.body), (200, b'{"status":"Healthy"}'))
                self.assertEqual(response.media_type, "application/json")
                self.assertIn("no-store", response.header("cache-control"))

    def test_details(self):
        server = self.serve({})
        report = details(server)
        self.assertEqual(set(report), {"status", "checks"})
        self.assertEqual(report["status"], "Healthy")
        self.assertEqual(set(report["checks"]), {"browser", "conversion_health"})
        browser = report["checks"]["browser"]
        self.assertEqual(browser["status"], "Healthy")
        self.assertRegex(browser["description"], r"\ABrowser 1 is running \(process \d+\)\.\Z")
        self.assertEqual(
            report["checks"]["conversion_health"], {"status": "Healthy", "description": "No conversions yet."}
        )
        server.convert("<p>x")
        self.assertEqual(details(server)["checks"]["conversion_health"]["description"], "1/1 succeeded (100 %)")

    @only("dotnet", because="A document's failure does not count on the Rust server: see BadDocumentTests.")
    def test_failed_conversions_make_the_server_unready_until_enough_succeed(self):
        server = self.serve({})

        def health():
            check = details(server)["checks"]["conversion_health"]
            return server.get("/health/ready").status, check["status"], check["description"]

        # Neither an invalid request nor a refused resource says anything about the engine.
        server.convert(" ")
        server.convert('<img src="http://example.test/x.png">')
        self.assertEqual(health(), (200, "Healthy", "No conversions yet."))
        for failures, status in ((1, (200, "Healthy")), (2, (200, "Healthy")), (3, (503, "Unhealthy"))):
            server.convert("<p>x", scale=9)
            description = f"0/{failures} succeeded (0 %) — {failures} consecutive failure(s)"
            self.assertEqual(health(), (*status, description))
        response = server.get("/health/ready")
        self.assertEqual((response.media_type, response.json()), ("application/json", {"status": "Unhealthy"}))
        self.assertEqual(server.get("/health/details").status, 503)
        self.assertEqual(server.get("/health/live").status, 200)
        server.convert("<p>x")
        server.convert("<p>x")
        self.assertEqual(health(), (503, "Unhealthy", "2/5 succeeded (40 %)"))
        server.convert("<p>x")
        self.assertEqual(health(), (200, "Healthy", "3/6 succeeded (50 %)"))

    @only("dotnet", because="Whether the next browser works is what counts on the Rust server: see BrowserChecksTests.")
    def test_failures_of_the_browser_make_the_server_unready_until_enough_succeed(self):
        held = self.open_gate()
        server = self.serve(gate.ENV)
        connections = [self.start(server, held.document(name)) for name in "abc"]
        for name in "abc":
            held.wait_started(name)
        server.kill(server.browser().pid)
        for connection in connections:
            self.assertEqual(connection.read_response().status, 503)
        check = details(server)["checks"]["conversion_health"]
        self.assertEqual(check, {
            "status": "Unhealthy", "description": "0/3 succeeded (0 %) — 3 consecutive failure(s)"})
        response = server.get("/health/ready")
        self.assertEqual((response.status, response.json()), (503, {"status": "Unhealthy"}))
        self.assertEqual(response.header("connection"), REFUSAL_CLOSES)
        self.assertEqual(server.get("/health/live").status, 200)
        for _ in range(3):
            self.assert_converted(server.convert("<p>x"))
        self.assertEqual(server.get("/health/ready").status, 200)

    def test_whether_signals_that_never_come_speak_against_the_server(self):
        server = self.serve({})
        for _ in range(3):
            server.convert("<p>x", waitForSignal="done", waitTimeoutSeconds=0)
        self.assertEqual(details(server)["checks"]["conversion_health"], {
            "status": either(rust="Healthy", dotnet="Unhealthy", because="They say something about the documents alone."),
            "description": "0/3 succeeded (0 %) — 3 consecutive failure(s)",
        })


@only("rust", because="The .NET server counts failed conversions, whoever caused them, and checks nothing by itself.")
class BrowserChecksTests(Case):
    """Ready is a server whose browser opens pages. It finds that out by itself."""

    cost = 25

    def test_documents_that_take_the_browser_along_leave_the_server_ready(self):
        held = self.open_gate()
        server = self.serve({**gate.ENV, "ReportsEngine__Concurrency__MaxConcurrentConversions": 2})
        for round_ in range(3):
            before = server.browser().pid
            names = [f"{round_}-{n}" for n in range(2)]
            connections = [self.start(server, held.document(name)) for name in names]
            for name in names:
                held.wait_started(name)
            server.kill(before)
            for connection in connections:
                self.assertEqual(connection.read_response().status, 503)
            self.assertEqual(server.get("/health/ready").status, 200)
            # The next browser is there before anybody asks for it.
            wait_for(lambda: (server.browser() or server.process()).pid not in (before, server.process().pid), message="another browser")
        self.assertEqual(server.get("/health/ready").status, 200)
        self.assertEqual(
            details(server)["checks"]["conversion_health"]["description"], "0/6 succeeded (0 %) — 6 consecutive failure(s)")
        self.assert_converted(server.convert("<p>x"))

    def test_a_browser_that_opens_no_page_makes_the_server_unready_until_it_does(self):
        if not Target.in_docker():
            self.skipTest("limits the number of processes")
        # Without another process a page crashes, or it hangs until the command timeout.
        server = self.serve({"ReportsEngine__Browser__CommandTimeout": "00:00:03"})
        self.assert_converted(server.convert("<p>x"))
        for page in server.renderers():
            server.shell(f"kill -KILL {page.pid}", check=False)
        time.sleep(1)
        # Enough for the processes that are left, and not for those of another page.
        docker("update", "--pids-limit", server.shell("cat /sys/fs/cgroup/pids.current").strip(), server.name)
        for _ in range(2):
            self.assertNotEqual(server.convert("<p>x").status, 200)
        self.assertEqual(server.get("/health/ready").status, 503)
        check = details(server)["checks"]["browser"]
        self.assertRegex(check["description"], r"\AThe browser (does not open a page|failed to start) \(\d+ failed ")
        self.assertEqual(server.get("/health/live").status, 200)
        # Without another conversion, as in Kubernetes, which sends an unready pod none.
        docker("update", "--pids-limit", "-1", server.name)
        wait_for(lambda: server.get("/health/ready").status == 200, timeout=40, message="a ready server")
        self.assert_converted(server.convert("<p>x"))


class BadDocumentTests(Case):
    """Twenty bad documents in a row, of each kind: whether the server still counts as ready."""

    cost = 14
    READY = either(rust=200, dotnet=503, because="One caller's documents must not take the server from all others.")

    def serve(self, env=None, **options):
        limits = {"ReportsEngine__Concurrency__MaxConcurrentConversions": 4, "ReportsEngine__ConversionTimeout": "00:00:01.5"}
        return super().serve({**limits, **(env or {})}, **options)

    def assert_harmless(self, server, convert, *expected):
        """`convert` takes the numbers of four documents and returns their responses."""
        browser = server.browser().pid
        ready = set()
        for batch in range(5):
            for response in convert(range(4 * batch, 4 * batch + 4)):
                self.assertEqual((response.status, response.json()["kind"]), expected, response)
            ready.add(server.get("/health/ready").status)
        # The .NET server is ready until the third failure in a row.
        self.assertEqual(ready - {self.READY}, set(), "readiness along the way")
        self.assertEqual(server.pdf("<title>good</title>").title, "good")
        self.assertEqual(server.get("/health/live").status, 200)
        self.assertEqual(server.browser().pid, browser, "the browser was replaced for nothing")

    def check(self, html, *expected, **options):
        server = self.serve()
        self.assert_harmless(
            server, lambda numbers: self.convert_all({n: (html, options) for n in numbers}, server).values(), *expected
        )

    def test_impossible_options(self):
        self.check("<p>x", *either(
            rust=(400, "InvalidRequest"), dotnet=(500, "RenderFailed"), because="It is the caller's mistake."), scale=9)

    def test_pages_that_do_not_exist(self):
        self.check("<p>x", 500, "RenderFailed", pageRanges="7")

    def test_a_signal_that_never_comes(self):
        self.check("<p>x", 422, "SignalTimeout", waitForSignal="never", waitTimeoutSeconds=0.05)

    def test_a_script_without_end(self):
        self.check("<p>x<script>for (;;);</script>", 504, "Timeout")

    def test_a_document_that_closes_its_window(self):
        self.check("<p>x<script>window.close()</script>", 500, "RenderFailed")

    def test_a_page_that_crashes(self):
        if not Target.in_docker():
            self.skipTest("reads /proc")
        held = self.open_gate()
        server = self.serve({**gate.ENV, "ReportsEngine__ConversionTimeout": "00:01:00"})

        # Their memory tells the documents' processes from those that wait for the next document.
        ballast = "<script>const ballast = new Uint8Array(150e6).fill(1)</script>"

        def crash(numbers):
            names = [f"crash-{n}" for n in numbers]
            connections = [self.start(server, ballast + held.document(name)) for name in names]
            for name in names:
                held.wait_started(name)
            server.shell(
                "for pid in %s; do awk '/^RssAnon/ && $2 > 120000 { exit 1 }' /proc/$pid/status || kill -KILL $pid; done"
                % " ".join(str(process.pid) for process in server.renderers())
            )
            return [connection.read_response() for connection in connections]

        self.assert_harmless(server, crash, 500, "RenderFailed")


@only("rust", because="The .NET server never replaces a browser that hangs: NOTES.md, a browser that hangs.")
class FrozenBrowserTests(Case):
    cost = 20

    def test_a_browser_that_hangs_is_replaced(self):
        server = self.serve({"ReportsEngine__Browser__CommandTimeout": "00:00:02"})
        frozen = server.browser().pid
        server.kill(frozen, "STOP")
        started = time.monotonic()
        response = server.convert("<p>x")
        self.assertIn(response.status, (200, 503, 504), response)
        wait_for(lambda: server.convert("<p>x").status == 200, timeout=45, interval=0.3, message="a conversion that succeeds")
        self.assertLess(time.monotonic() - started, 40)
        self.assertNotEqual(server.browser().pid, frozen)
        wait_for(lambda: frozen not in [p.pid for p in server.processes() if p.state != "Z"], message="the end of the frozen one")
        wait_for(lambda: server.get("/health/ready").status == 200, message="a ready server")
        wait_for(lambda: len(profiles(server)) == 1, message="one profile directory")


    def test_a_conversion_out_of_time_does_not_wait_for_the_browser(self):
        server = self.serve({"ReportsEngine__ConversionTimeout": "00:00:02"})
        self.assert_converted(server.convert("<p>x"))
        time.sleep(0.5)
        server.kill(server.browser().pid, "STOP")
        started = time.monotonic()
        response = server.convert("<p>x")
        self.assertLess(time.monotonic() - started, 6)
        detail = "The conversion did not finish within the conversion timeout of 2s."
        self.assert_problem(response, 504, "Timeout", LATE, detail)


class MissingBrowserTests(Case):
    def test_an_executable_that_does_not_exist(self):
        server = self.serve({"ReportsEngine__Browser__ExecutablePath": "/nowhere/chrome"}, ready=False)
        missing = "The browser executable '/nowhere/chrome' does not exist."
        wait_for(lambda: server.get("/health/ready").status == 503, message="an unready server")
        self.assertEqual(server.get("/health/ready").json(), {"status": "Unhealthy"})
        self.assertEqual(server.get("/health/live").json(), {"status": "Healthy"})
        report = details(server)
        self.assertEqual(report["status"], "Unhealthy")
        self.assertEqual(report["checks"]["conversion_health"]["status"], "Healthy")
        self.assertRegex(
            report["checks"]["browser"]["description"],
            r"\AThe browser failed to start \(\d+ failed launch\(es\) in a row\); retrying in the background\. "
            + missing.replace(".", r"\.") + r"\Z",
        )
        response = server.convert("<p>x")
        detail = f"Failed to open a browser page: {missing}"
        self.assert_problem(response, 503, "BrowserUnavailable", UNAVAILABLE, detail, retry_after=5)
        self.assert_invalid(server.convert(" "), "HTML content is required.")

    def test_without_warm_up_readiness_looks_for_the_executable(self):
        cold = {"ReportsEngine__Browser__WarmUpOnStartup": "false"}
        server = self.serve(cold)
        self.assertIsNone(server.browser())
        self.assertRegex(
            details(server)["checks"]["browser"]["description"], r"\ANot running; the next conversion starts /.+\.\Z"
        )
        self.assert_converted(server.convert("<p>x"))
        self.assertIsNotNone(server.browser())
        server = self.serve({**cold, "ReportsEngine__Browser__ExecutablePath": "/nowhere/chrome"}, ready=False)
        self.assertEqual(server.get("/health/ready").status, 503)
        self.assertEqual(
            details(server)["checks"]["browser"]["description"],
            "The browser executable '/nowhere/chrome' does not exist.",
        )

    def test_a_browser_that_exits_at_once(self):
        server = self.serve({"ReportsEngine__Browser__ExecutablePath": FALSE}, ready=False)
        exited = r"The browser exited with code 1 before it reported its DevTools endpoint\."
        wait_for(lambda: server.get("/health/ready").status == 503, message="an unready server")
        self.assertRegex(details(server)["checks"]["browser"]["description"], exited)
        response = server.convert("<p>x")
        self.assertEqual((response.status, response.json()["kind"]), (503, "BrowserUnavailable"))
        self.assertRegex(response.json()["detail"], r"\AFailed to open a browser page: " + exited)
        # The launch is retried in the background, after 1 s and then 2 s.
        first = attempts(server)
        wait_for(lambda: attempts(server) > first, timeout=15, message="another launch")


def attempts(server):
    return int(details(server)["checks"]["browser"]["description"].split("(")[1].split()[0])


class BrowserFailureTests(Case):
    env = gate.ENV
    cost = 8

    def test_a_browser_killed_during_a_conversion(self):
        held = self.open_gate()
        connections = [self.start(self.server, held.document(name)) for name in ("a", "b")]
        held.wait_started("a")
        held.wait_started("b")
        before = self.server.browser()
        self.server.kill(before.pid)
        for connection in connections:
            self.assert_problem(
                connection.read_response(), 503, "BrowserUnavailable", UNAVAILABLE,
                CONNECTION_LOST, retry_after=5,
            )
        self.assertEqual(self.server.pdf("<title>after</title>").title, "after")
        after = self.server.browser()
        self.assertNotEqual(after.pid, before.pid)
        # The dead browser leaves neither processes nor its profile behind.
        wait_for(lambda: len(profiles(self.server)) == 1, message="one profile directory")
        wait_for(
            lambda: not [p for p in self.server.processes() if p.state == "Z" and p.parent != after.pid
                         and "zygote" not in parent_command(self.server, p)],
            message="no zombies",
        )

    def test_a_browser_killed_between_conversions(self):
        self.server.pdf("<p>x")
        for _ in range(3):
            killed = self.server.browser().pid
            self.server.kill(killed)
            # A conversion that still gets hold of the dying browser may fail with it.
            wait_for(lambda: killed not in [p.pid for p in self.server.processes() if p.state != "Z"], message="its end")
            time.sleep(0.2)
            self.assert_converted(self.server.convert("<p>x"))

    def test_a_page_that_crashes(self):
        # Spinning tells the page's process from the spare one Chromium keeps.
        connection = self.start(
            self.server, "<script>setInterval(() => { const end = Date.now() + 50; while (Date.now() < end); }, 0)</script>",
            waitForSignal="never",
        )
        page = wait_for(lambda: busiest_renderer(self.server), message="a busy renderer")
        browser = self.server.browser()
        self.server.kill(page)
        detail = "Failed waiting for the page: The page crashed or was closed while it was rendering."
        self.assert_problem(connection.read_response(), 500, "RenderFailed", FAILED, detail)
        self.assertEqual(self.server.pdf("<title>after</title>").title, "after")
        self.assertEqual(self.server.browser().pid, browser.pid)

    @only("rust", because="The .NET server gives the next document the dead page.")
    def test_a_page_that_crashes_before_it_gets_a_document(self):
        self.server.pdf("<p>x")
        for _ in range(3):
            time.sleep(0.5)
            for page in self.server.renderers():
                self.server.shell(f"kill -KILL {page.pid}", check=False)
            time.sleep(0.3)
            self.assert_converted(self.server.convert("<p>x"))

    def test_a_document_cannot_crash_its_page_by_navigation(self):
        document = self.server.pdf("<title>x</title><script>location = 'chrome://crash'</script>")
        self.assertEqual(len(document.pages), 1)

    def test_a_browser_killed_while_the_pdf_streams(self):
        connection = self.start(self.server, NOISE % 4)
        response = connection.read_head()
        self.assertEqual(response.status, 200)
        self.server.kill(self.server.browser().pid)
        connection.read_body(response)
        self.assertFalse(response.complete, "a PDF cut short must not look complete")
        self.assertGreater(len(response.body), 0)
        self.assertEqual(self.server.pdf("<title>after</title>").title, "after")


def profiles(server):
    return [name for name in server.temporary_entries() if not name.startswith(("dotnet-", "clr-", "."))]


def parent_command(server, process):
    return next((p.command for p in server.processes() if p.pid == process.parent), "")


def busiest_renderer(server):
    """The renderer that has used far more processor time than any other, or None yet."""
    used = []
    for process in server.renderers():
        if Target.in_docker():
            stat = server.shell(f"cat /proc/{process.pid}/stat", check=False).rsplit(")", 1)[-1].split()
            seconds = (int(stat[11]) + int(stat[12])) / 100 if stat else 0
        else:
            minutes, _, seconds = server.shell(f"ps -o time= -p {process.pid}", check=False).strip().rpartition(":")
            seconds = float(seconds or 0) + 60 * int(minutes.split(":")[-1] or 0)
        used.append((seconds, process.pid))
    used.sort(reverse=True)
    return used[0][1] if used and used[0][0] > 0.4 + (used[1][0] if len(used) > 1 else 0) else None


@only("rust", because="The .NET server leaves such directories behind.")
class LeftoverProfileTests(Case):
    cost = 25
    VOLUME = f"{RUN}-tmp"

    def test_only_profiles_that_no_container_uses_are_deleted(self):
        if not Target.in_docker():
            self.skipTest("shares a volume between containers")
        docker("volume", "create", "--label", f"{LABEL}={RUN}", self.VOLUME)
        self.addCleanup(docker, "volume", "rm", "--force", self.VOLUME, check=False)
        first = self.serve({}, volume=self.VOLUME)
        [used] = profiles(first)
        others = ["atli-reports-renderer-1", "atli-reports-old", "something"]
        first.shell("cd /tmp && mkdir reports-engine-profile-old " + " ".join(others) + " && touch -d '1 hour ago' *")
        second = self.serve({}, volume=self.VOLUME)
        wait_for(lambda: "reports-engine-profile-old" not in profiles(second), message="the end of what was left behind")
        self.assertEqual(set(profiles(first)) & {used, *others}, {used, *others})
        self.assert_converted(first.convert("<p>x"))

        first.shell(f"kill -KILL {first.process().pid}", check=False)
        first.wait_for_exit()
        second.shell(f"touch -d '1 hour ago' /tmp/{used}")
        third = self.serve({}, volume=self.VOLUME)
        wait_for(lambda: used not in profiles(third), message="the end of a killed server's profile")
        self.assertEqual(set(profiles(third)) & set(others), set(others))
        self.assert_converted(second.convert("<p>x"))


class RecyclingTests(Case):
    def test_the_browser_is_replaced_after_its_maximum_conversions(self):
        server = self.serve({"ReportsEngine__Browser__MaxConversionsPerProcess": 3})
        first = server.browser().pid
        for _ in range(3):
            self.assert_converted(server.convert("<p>x"))
        self.assert_converted(server.convert("<p>x"))
        wait_for(lambda: server.browser() and server.browser().pid != first, message="another browser")
        wait_for(lambda: len(profiles(server)) == 1, message="one profile directory")

    def test_an_idle_browser_closes(self):
        server = self.serve({"ReportsEngine__Browser__IdleTimeout": "00:00:01"})
        self.assert_converted(server.convert("<p>x"))
        wait_for(lambda: server.browser() is None, message="no browser")
        self.assertEqual(server.get("/health/ready").status, 200)
        self.assert_converted(server.convert("<p>x"))


class BrowserProcessTests(Case):
    """What the browser is started with."""

    # Without NO_PROXY the .NET server cannot reach its own browser: see NOTES.md.
    env = {"SECRET_CANARY": "canary-value", "HTTP_PROXY": "http://proxy.invalid:1", "NO_PROXY": "127.0.0.1"}

    def test_the_environment_carries_no_settings(self):
        if not Target.in_docker():
            self.skipTest("reads /proc")
        browser = self.server.browser()
        environment = self.server.shell(f"tr '\\0' '\\n' < /proc/{browser.pid}/environ")
        self.assertIn("PATH=", environment)
        for name in ("CANARY", "canary", "ReportsServer", "ReportsEngine", "PROXY", "HOME="):
            self.assertNotIn(name, environment)

    def test_the_sandbox_is_on(self):
        self.server.convert("<p>x")
        commands = [process.command for process in self.server.processes()]
        self.assertTrue(any("--type=renderer" in command for command in commands))
        self.assertFalse([command for command in commands if "--no-sandbox" in command])


class ShutdownTests(Case):
    cost = 7

    def assert_nothing_left(self, server):
        self.assertEqual(profiles(server), [])
        if not Target.in_docker():  # a container takes its processes with it
            self.assertEqual(server.processes(), [])

    def test_a_running_conversion_finishes(self):
        held = self.open_gate()
        server = self.serve(gate.ENV)
        idle = server.connect()
        self.addCleanup(idle.close)
        idle.send_request("GET", "/health/live")
        self.assertEqual(idle.read_response().status, 200)
        connection = self.start(server, held.document("drained", NOISE % 1))
        held.wait_started("drained")
        server.terminate()
        # An idle connection closes, and new ones are refused or dropped.
        self.assertTrue(idle.closed_by_server())

        def refused():
            try:
                return server.convert("<p>x").status != 200
            except (OSError, http.NoResponse):
                return True

        wait_for(refused, message="new requests refused")
        self.assertIsNone(server.exit_code())
        held.release("drained")
        response = connection.read_response()
        self.assert_converted(response)
        self.assertEqual(pdf.Pdf(response.body).title, "drained")
        self.assertEqual(server.wait_for_exit(30), 0)
        self.assert_nothing_left(server)

    def test_an_idle_server_stops_at_once(self):
        server = self.serve({})
        server.convert("<p>x")
        started = time.monotonic()
        server.terminate()
        self.assertEqual(server.wait_for_exit(30), 0)
        self.assertLess(time.monotonic() - started, 10)
        self.assert_nothing_left(server)

    def test_a_conversion_beyond_the_drain_time_is_cut_off(self):
        held = self.open_gate()
        server = self.serve({
            **gate.ENV, "ReportsEngine__Browser__ShutdownTimeout": "00:00:01", "HostOptions__ShutdownTimeout": "00:00:03",
        })
        connection = self.start(server, held.document("stuck"))
        held.wait_started("stuck")
        started = time.monotonic()
        server.terminate()
        server.wait_for_exit(30)
        self.assertLess(time.monotonic() - started, 15)
        try:
            self.assertNotEqual(connection.read_response().status, 200)
        except http.NoResponse:
            pass
        self.assert_nothing_left(server)

    def test_a_stop_during_failed_launches(self):
        server = self.serve({"ReportsEngine__Browser__ExecutablePath": FALSE}, ready=False)
        wait_for(lambda: server.get("/health/ready").status == 503, message="an unready server")
        started = time.monotonic()
        server.terminate()
        self.assertEqual(server.wait_for_exit(30), 0)
        self.assertLess(time.monotonic() - started, 10)
        self.assert_nothing_left(server)
