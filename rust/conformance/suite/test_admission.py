"""Limits before a conversion reaches the engine, and the request's deadline."""

import re
import threading
import time

from . import gate
from .case import BUSY, CONVERT, LATE, REFUSAL_CLOSES, Case, api_keys, either, key
from .server import encode, json_headers, wait_for
from .test_convert import NOISE

CAPACITY = "Conversion capacity is exhausted."
IN_FLIGHT = "The in-flight request limit was reached. Retry later."
DEADLINE = "The request exceeded the caller's time limit."


class LimitCase(Case):
    def assert_caller_busy(self, response):
        self.assert_problem(response, 429, "Busy", CAPACITY, IN_FLIGHT, retry_after=1)

    def assert_server_busy(self, response):
        self.assert_problem(response, 503, "Busy", CAPACITY, IN_FLIGHT, retry_after=1)

    def hold(self, server, held, name, headers=()):
        connection = self.start(server, held.document(name), headers)
        held.wait_started(name)
        return connection

    def wait_admitted(self, server, headers=()):
        """Waits for a free slot: a blank document is refused only once admitted."""
        wait_for(lambda: server.convert(" ", headers).status == 400, message="a free slot")


class CallerLimitTests(LimitCase):
    env = {
        **gate.ENV,
        **api_keys(
            ("a", "first", [CONVERT]), ("a2", "first", [CONVERT]), ("b", "second", [CONVERT]),
            ("one", "single", [CONVERT]),
        ),
        "ReportsServer__Callers__0__CallerId": "single",
        "ReportsServer__Callers__0__Limits__MaxConcurrentRequestsPerCaller": 1,
        "ReportsServer__MaxConcurrentRequests": 6,
        "ReportsEngine__Concurrency__MaxConcurrentConversions": 10,
    }

    def test_the_default_of_four_per_caller(self):
        held = self.open_gate()
        names = ["1", "2", "3", "4"]
        # Two keys of one caller share its limit.
        connections = [
            self.hold(self.server, held, name, key("a" if name in "12" else "a2")) for name in names
        ]
        for identifier in ("a", "a2"):
            self.assert_caller_busy(self.server.convert("<p>x", key(identifier)))
        # Neither a header nor the body selects another caller.
        headers = key("a") + [("X-Reports-Tenant", "second"), ("X-Caller-Id", "second")]
        self.assert_caller_busy(self.server.convert("<p>x", headers))
        # Another caller has its own.
        self.assert_converted(self.server.convert("<p>x", key("b")))
        # Admission comes before the body.
        self.assert_caller_busy(self.server.post("not json", key("a")))
        # Authentication comes before admission.
        self.assertEqual(self.server.convert("<p>x").status, 401)
        held.release("1")
        self.assert_converted(connections[0].read_response())
        self.wait_admitted(self.server, key("a"))
        self.assert_converted(self.server.convert("<p>x", key("a")))
        held.release(*names)
        for connection in connections[1:]:
            self.assert_converted(connection.read_response())

    def test_a_callers_own_limit(self):
        held = self.open_gate()
        connection = self.hold(self.server, held, "only", key("one"))
        self.assert_caller_busy(self.server.convert("<p>x", key("one")))
        held.release("only")
        self.assert_converted(connection.read_response())
        self.wait_admitted(self.server, key("one"))

    def test_whether_a_refusal_ends_the_connection(self):
        held = self.open_gate()
        self.hold(self.server, held, "only", key("one"))
        with self.server.connect() as connection:
            connection.send_request("POST", "/convert", json_headers("application/json", key("one")), encode({"html": "x"}))
            self.assert_caller_busy(connection.read_response())
            if REFUSAL_CLOSES:
                self.assertTrue(connection.closed_by_server())
            else:
                connection.send_request("GET", "/health/live")
                self.assertEqual(connection.read_response().status, 200)
        held.release("only")

    def test_the_servers_limit_across_callers(self):
        held = self.open_gate()
        connections = [self.hold(self.server, held, f"a{n}", key("a")) for n in range(4)]
        connections += [self.hold(self.server, held, f"b{n}", key("b")) for n in range(2)]
        self.assert_server_busy(self.server.convert("<p>x", key("b")))
        self.assert_server_busy(self.server.convert("<p>x", key("one")))
        # The caller's own limit is checked first.
        self.assert_caller_busy(self.server.convert("<p>x", key("a")))
        # Only conversions are counted.
        self.assertEqual(self.server.get("/health/ready").status, 200)
        held.release("a0")
        self.assert_converted(connections[0].read_response())
        self.wait_admitted(self.server, key("one"))
        self.assert_converted(self.server.convert("<p>x", key("one")))

    def test_an_upload_holds_a_slot(self):
        with self.server.connect() as connection:
            headers = json_headers("application/json", key("one") + [("Content-Length", "100"), ("Expect", "100-continue")])
            connection.send_head("POST", "/convert", headers)
            self.assertEqual(connection._line(), b"HTTP/1.1 100 Continue")  # the server reads the body
            self.assert_caller_busy(self.server.convert("<p>x", key("one")))
        self.wait_admitted(self.server, key("one"))

    def test_a_client_that_leaves_frees_its_slot(self):
        for leave in ("close", "abort"):
            with self.subTest(leave):
                held = self.open_gate()
                connection = self.hold(self.server, held, "left", key("one"))
                getattr(connection, leave)()
                started = time.monotonic()
                self.wait_admitted(self.server, key("one"))
                self.assertLess(time.monotonic() - started, 5)

    def test_refused_requests_free_their_slot(self):
        out_of_range = either(rust=400, dotnet=500, because="An impossible option is the caller's mistake.")
        for _ in range(3):
            for body, status in (("{", 400), ('{"html":" "}', 400), ('{"html":"x","options":{"scale":9}}', out_of_range)):
                self.assertEqual(self.server.post(body, key("one")).status, status)
        self.assert_converted(self.server.convert("<p>x", key("one")))


class AdmittedBodyTests(LimitCase):
    env = {
        **api_keys(("a", "first", [CONVERT]), ("s", "small", [CONVERT]), ("l", "large", [CONVERT])),
        "ReportsServer__Callers__0__CallerId": "small",
        "ReportsServer__Callers__0__Limits__MaxRequestBodyBytes": 300,
        "ReportsServer__Callers__1__CallerId": "large",
        "ReportsServer__Callers__1__Limits__MaxRequestBodyBytes": 40_000_000,
    }

    def assert_too_large(self, response):
        self.assert_problem(
            response, 413, "InvalidRequest", "Content Too Large", "The request body is larger than the server accepts."
        )

    def body(self, size):
        frame = '{"html":"<!---->"}'
        return encode(frame.replace("---->", "--" + "x" * (size - len(frame)) + "-->"))

    def test_ten_mebibytes_by_default(self):
        limit = 10 * 1024 * 1024
        self.assertEqual(len(self.body(limit)), limit)
        self.assert_converted(self.server.post(self.body(limit), key("a")))
        self.assert_too_large(self.server.post(self.body(limit + 1), key("a")))

    def test_a_callers_own_limit(self):
        self.assert_converted(self.server.post(self.body(300), key("s")))
        self.assert_too_large(self.server.post(self.body(301), key("s")))
        with self.server.connect() as connection:
            headers = json_headers("application/json", key("s") + [("Transfer-Encoding", "chunked")])
            connection.send_head("POST", "/convert", headers)
            for start in range(0, 600, 100):
                connection.send_chunk(self.body(600)[start:start + 100])
            connection.end_chunks()
            self.assert_too_large(connection.read_response())

    def test_the_transports_limit_still_applies_to_a_larger_one(self):
        self.assert_converted(self.server.post(self.body(11 * 1024 * 1024), key("l")))
        with self.server.connect() as connection:  # Kestrel's default is 30,000,000 bytes
            connection.send_head("POST", "/convert", json_headers("application/json", key("l") + [("Content-Length", "30000001")]))
            self.assert_too_large(connection.read_response())


class DeadlineTests(LimitCase):
    cost = 8
    env = {
        **api_keys(("a", "first", [CONVERT]), ("s", "short", [CONVERT]), ("stream", "streaming", [CONVERT])),
        "ReportsServer__Limits__RequestTimeout": "00:00:20",
        "ReportsServer__Callers__0__CallerId": "short",
        "ReportsServer__Callers__0__Limits__RequestTimeout": "00:00:02",
        "ReportsServer__Callers__0__Limits__MaxConcurrentRequestsPerCaller": 1,
        "ReportsServer__Callers__1__CallerId": "streaming",
        "ReportsServer__Callers__1__Limits__RequestTimeout": "00:00:06",
    }

    def test_a_deadline_before_the_first_byte(self):
        started = time.monotonic()
        response = self.server.convert("<p>x", key("s"), waitForSignal="never", waitTimeoutSeconds=-0.001)
        elapsed = time.monotonic() - started
        self.assert_problem(response, 504, "Timeout", LATE, DEADLINE)
        self.assertTrue(2 <= elapsed < 15, elapsed)
        self.assert_converted(self.server.convert("<p>x", key("s")))  # its slot is free again
        # The other caller has more time.
        html = "<script>setTimeout(() => done(), 2500)</script>"
        self.assert_converted(self.server.convert(html, key("a"), waitForSignal="done"))

    def test_a_deadline_while_the_body_stalls(self):
        with self.server.connect() as connection:
            connection.send_head("POST", "/convert", json_headers("application/json", key("s") + [("Content-Length", "100")]))
            connection.send(b'{"html":')
            self.assert_problem(connection.read_response(), 504, "Timeout", LATE, DEADLINE)

    def test_a_steady_upload(self):
        stop = threading.Event()
        with self.server.connect(timeout=5) as connection:
            connection.send_head("POST", "/convert", json_headers("application/json", key("s") + [("Content-Length", "1000000")]))
            connection.send(b'{"html":"')

            def upload():
                while not stop.wait(0.05):
                    try:
                        connection.send(b"x" * 100)
                    except OSError:
                        return

            sender = threading.Thread(target=upload)
            sender.start()
            def is_stopped():
                connection.socket.settimeout(15)
                self.assert_problem(connection.read_response(), 504, "Timeout", LATE, DEADLINE)

            def goes_on():
                with self.assertRaises(TimeoutError):
                    connection.read_response()
                self.assert_caller_busy(self.server.convert("<p>x", key("s")))

            try:
                either(
                    rust=is_stopped, dotnet=goes_on,
                    because="The deadline is documented to cover the upload, which else holds its slot for hours.",
                )()
            finally:
                stop.set()
                sender.join()
        self.wait_admitted(self.server, key("s"))

    def test_a_deadline_after_the_first_byte_breaks_the_response(self):
        connection = self.start(self.server, NOISE % 5, key("stream"))
        response = connection.read_head()
        self.assertEqual(response.status, 200)
        # Until the deadline, which runs since before the response began, do not read. The buffers on
        # the way, Docker's forwarding included, were seen to take 18 MB; this PDF has 38.
        time.sleep(6.5)
        connection.read_body(response)
        self.assertFalse(response.complete, "a PDF cut short must not look complete")
        self.assert_converted(self.server.convert("<p>x", key("stream")))


class ConversionTimeoutTests(Case):
    """The engine's own limits, which end in the same status with another message."""

    def test_the_conversion_timeout(self):
        server = self.serve({"ReportsEngine__ConversionTimeout": "00:00:02.5"})
        response = server.convert("<p>x", waitForSignal="never")
        detail = "The conversion did not finish within the conversion timeout of 2.5s."
        self.assert_problem(response, 504, "Timeout", LATE, detail)
        self.assert_converted(server.convert("<p>x"))

    def test_the_command_timeout(self):
        held = self.open_gate()
        server = self.serve({**gate.ENV, "ReportsEngine__Browser__CommandTimeout": "00:00:02"})
        response = server.convert(held.document("held"))
        detail = "Failed waiting for the page: " + either(
            rust="The document did not finish loading within 2s.", dotnet="The browser did not answer Runtime.evaluate within 2s.",
            because="It is not the browser that does not answer.")
        self.assert_problem(response, 504, "Timeout", LATE, detail)


class QueueTests(Case):
    """The engine's queue: one conversion at a time, so what waits is known."""

    ENV = {**gate.ENV, "ReportsEngine__Concurrency__MaxConcurrentConversions": 1,
           "ReportsServer__Limits__MaxConcurrentRequestsPerCaller": 50}

    def test_a_full_queue(self):
        held = self.open_gate()
        server = self.serve({**self.ENV, "ReportsEngine__Concurrency__MaxQueueLength": 2})
        running = self.start(server, held.document("running"))
        held.wait_started("running")
        # Five at once for two places: three are refused at once, whichever they are.
        rest = [self.start(server, "<p>x") for _ in range(5)]
        refused = []

        def answered():
            for connection in rest:
                if connection not in refused:
                    connection.socket.settimeout(0.1)
                    try:
                        connection.buffer += connection.socket.recv(65536)
                        refused.append(connection)
                    except TimeoutError:
                        pass
            return len(refused) == 3

        wait_for(answered, message="three refusals")
        for connection in refused:
            connection.socket.settimeout(60)
            detail = "The engine is busy: 1 conversions are running and 2 are waiting, the most allowed."
            self.assert_problem(connection.read_response(), 503, "Busy", BUSY, detail, retry_after=1)
        held.release("running")
        self.assert_converted(running.read_response())
        for connection in rest:
            if connection not in refused:
                connection.socket.settimeout(60)
                self.assert_converted(connection.read_response())

    def test_no_queue(self):
        held = self.open_gate()
        server = self.serve({**self.ENV, "ReportsEngine__Concurrency__MaxQueueLength": 0})
        running = self.start(server, held.document("running"))
        held.wait_started("running")
        detail = "The engine is busy: 1 conversions are running and 0 are waiting, the most allowed."
        self.assert_problem(server.convert("<p>x"), 503, "Busy", BUSY, detail, retry_after=1)
        running.close()
        wait_for(lambda: server.convert("<p>x").status == 200, message="the slot")
        self.assertEqual(server.get("/health/ready").status, 200)

    def test_a_turn_that_does_not_come(self):
        held = self.open_gate()
        server = self.serve({**self.ENV, "ReportsEngine__Concurrency__QueueTimeout": "00:00:01"})
        running = self.start(server, held.document("running"))
        held.wait_started("running")
        started = time.monotonic()
        response = server.convert("<p>x")
        self.assertGreaterEqual(time.monotonic() - started, 0.95)
        detail = "The engine is busy: the conversion waited 1s for a turn."
        self.assert_problem(response, 503, "Busy", BUSY, detail, retry_after=1)
        held.release("running")
        self.assert_converted(running.read_response())

    def test_turns_come_in_order_of_arrival(self):
        held = self.open_gate()
        server = self.serve(self.ENV)
        names = ["first", "second", "third", "fourth", "fifth"]
        connections = []
        for name in names:
            connections.append(self.start(server, held.document(name)))
            time.sleep(0.4)  # nothing outside shows that a request waits, so let it arrive
        self.assertEqual(held.started, ["first"])
        # One that leaves the queue does not hold up the rest.
        connections[2].close()
        for name in names:
            if name != "third":
                held.wait_started(name)
                held.release(name)
        self.assertEqual(held.started, ["first", "second", "fourth", "fifth"])
        for connection in connections[:2] + connections[3:]:
            self.assert_converted(connection.read_response())

    def test_a_caller_with_many_conversions_does_not_hold_up_another(self):
        held = self.open_gate()
        server = self.serve({**self.ENV, **api_keys(("many", "many", [CONVERT]), ("one", "one", [CONVERT]))})
        crowd = [f"crowd-{n}" for n in range(8)]
        connections = []
        for name in crowd:
            connections.append(self.start(server, held.document(name), key("many")))
            time.sleep(0.2)
        connections.append(self.start(server, held.document("other"), key("one")))
        time.sleep(0.4)  # as above: let it arrive
        for turn in range(9):
            wait_for(lambda: len(held.started) > turn, message=f"turn {turn}")
            held.release(held.started[turn])
        for connection in connections:
            self.assert_converted(connection.read_response())
        # The first runs when the other caller arrives, and the next may have been chosen already.
        latest = either(rust=2, dotnet=8, because="Callers take turns, so that none can fill the queue for all.")
        self.assertLessEqual(held.started.index("other"), latest, held.started)
        self.assertEqual([name for name in held.started if name != "other"], crowd)
        if latest == 8:
            self.assertEqual(held.started[-1], "other")

    def test_conversions_run_side_by_side_up_to_the_limit(self):
        held = self.open_gate()
        server = self.serve({**self.ENV, "ReportsEngine__Concurrency__MaxConcurrentConversions": 3})
        names = [str(n) for n in range(5)]
        connections = [self.start(server, held.document(name)) for name in names]
        wait_for(lambda: len(held.started) == 3, message="three conversions at once")
        time.sleep(0.5)
        self.assertEqual(len(held.started), 3)
        held.release(*names)
        for connection in connections:
            self.assert_converted(connection.read_response())
