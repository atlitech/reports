"""Servers that come and go behind a load balancer: no request is lost, and new servers get work."""

import threading
import time

from . import gate, http, pdf
from .case import Case, only
from .server import encode, json_headers, wait_for

BODY = encode({"html": "<!DOCTYPE html><title>drained</title><p>x"})


class Client(threading.Thread):
    """Converts over one kept connection after another, as a proxy in front of the server would."""

    def __init__(self, server):
        super().__init__(daemon=True)
        self.server = server
        self.quit = threading.Event()
        self.lost = []  # what went wrong
        self.answered = []  # (when it was asked, whether the response ended the connection)

    def run(self):
        while not self.quit.is_set():
            try:
                with self.server.connect() as connection:
                    self.use(connection)
            except (OSError, http.NoResponse) as error:
                self.lost.append((time.monotonic(), repr(error)))
                self.quit.wait(0.1)

    def use(self, connection):
        while not self.quit.is_set():
            asked = time.monotonic()
            connection.send_request("POST", "/convert", json_headers("application/json", []), BODY)
            response = connection.read_response()
            closes = (response.header("connection") or "").lower() == "close"
            self.answered.append((asked, closes))
            if response.status != 200 or not response.complete:
                self.lost.append((asked, str(response)[:300]))
            if closes:
                return


@only("rust", because="The .NET server has no HostOptions:DrainDelay; both stop at once without it: ShutdownTests.")
class DrainTests(Case):
    """HostOptions:DrainDelay. Other machines go on sending until they have heard that the server leaves."""

    cost = 16
    DELAY = 6
    env = None

    def start_draining(self, **more):
        server = self.serve({
            "HostOptions__DrainDelay": f"00:00:0{self.DELAY}", "ReportsServer__Limits__MaxConcurrentRequestsPerCaller": 64, **more,
        })
        return server

    def assert_closes(self, response, status):
        self.assertEqual((response.status, response.header("connection")), (status, "close"), response)

    def test_nothing_is_lost(self):
        server = self.start_draining()
        clients = [Client(server) for _ in range(16)]
        for client in clients:
            client.start()
            self.addCleanup(client.quit.set)
        wait_for(lambda: all(client.answered for client in clients), message="an answer for each client")
        idle = server.connect()
        self.addCleanup(idle.close)
        idle.send_request("GET", "/health/live")
        self.assertIsNone(idle.read_response().header("connection"))
        server.terminate()
        sent = time.monotonic()
        # The signal takes a moment through the container's init process.
        wait_for(lambda: server.get("/health/ready").status == 503, timeout=self.DELAY / 2, message="an unready server")
        noticed = time.monotonic()
        self.assert_closes(server.get("/health/ready"), 503)
        self.assertEqual(server.get("/health/ready").json(), {"status": "Unhealthy"})
        self.assert_closes(server.get("/health/live"), 200)
        response = server.convert("<title>new</title>")
        self.assert_closes(response, 200)
        self.assertEqual(pdf.Pdf(response.body).title, "new")
        # A connection that was idle all along gets one more response, too.
        idle.send_request("POST", "/convert", json_headers("application/json", []), BODY)
        self.assert_closes(idle.read_response(), 200)
        self.assertTrue(idle.closed_by_server())
        # The load balancer has noticed well before the delay ends.
        time.sleep(max(0, sent + self.DELAY - 1.5 - time.monotonic()))
        self.assertIsNone(server.exit_code())
        for client in clients:
            client.quit.set()
        for client in clients:
            client.join(30)
            self.assertFalse(client.is_alive())
            self.assertEqual(client.lost, [])
            late = [closes for asked, closes in client.answered if asked > noticed]
            self.assertTrue(late, "a client got no answer during the drain")
            self.assertTrue(all(late), "a response during the drain kept its connection")
        self.assertEqual(server.wait_for_exit(30), 0)
        self.assertGreater(time.monotonic() - sent, self.DELAY - 0.5)

    def test_a_conversion_that_outlasts_the_delay_finishes(self):
        held = self.open_gate()
        server = self.start_draining(**gate.ENV)
        connection = self.start(server, held.document("long"))
        held.wait_started("long")
        server.terminate()
        sent = time.monotonic()

        def refused():
            try:
                return server.get("/health/live").status != 200
            except (OSError, http.NoResponse):
                return True

        wait_for(refused, timeout=self.DELAY + 15, message="new connections refused")
        self.assertGreater(time.monotonic() - sent, self.DELAY - 0.5)
        self.assertIsNone(server.exit_code())
        held.release("long")
        response = connection.read_response()
        self.assert_converted(response)
        self.assertEqual(pdf.Pdf(response.body).title, "long")
        self.assertEqual(server.wait_for_exit(30), 0)


@only("rust", because="The .NET server's connections live as long as their clients want.")
class ConnectionAgeTests(Case):
    """Kestrel:Limits:MaxConnectionAge. A client that never reconnects never finds a new server."""

    AGE = 3
    env = {"Kestrel__Limits__MaxConnectionAge": f"00:00:0{AGE}"}
    cost = 6

    def test_an_old_connection_ends_after_a_complete_response(self):
        begun = time.monotonic()
        with self.server.connect() as converting, self.server.connect() as asking:
            for _ in range(2):
                converting.send_request("POST", "/convert", json_headers("application/json", []), BODY)
                response = converting.read_response()
                self.assert_converted(response)
                asking.send_request("GET", "/health/live")
                other = asking.read_response()
                if time.monotonic() - begun < self.AGE * 0.7:
                    self.assertEqual((response.header("connection"), other.header("connection")), (None, None))
            time.sleep(self.AGE * 1.5)
            converting.send_request("POST", "/convert", json_headers("application/json", []), BODY)
            asking.send_request("GET", "/health/live")
            for connection, status in ((converting, 200), (asking, 200)):
                response = connection.read_response()
                self.assertEqual((response.status, response.header("connection")), (status, "close"), response)
                self.assertTrue(response.complete)
                self.assertTrue(connection.closed_by_server())
        self.assert_converted(self.server.convert("<p>x"))
