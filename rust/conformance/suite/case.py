"""The base class of the tests, and assertions they share."""

import base64
import concurrent.futures
import functools
import hashlib
import re
import unittest

from .gate import Gate
from .server import Server, Target

TRACE_ID = re.compile(r"00-[0-9a-f]{32}-[0-9a-f]{16}-[0-9a-f]{2}\Z")
RFC9110 = "https://tools.ietf.org/html/rfc9110#section-"
TYPES = {
    400: RFC9110 + "15.5.1", 401: RFC9110 + "15.5.2", 403: RFC9110 + "15.5.4",
    404: RFC9110 + "15.5.5", 405: RFC9110 + "15.5.6", 408: RFC9110 + "15.5.9",
    409: RFC9110 + "15.5.10", 413: RFC9110 + "15.5.14", 415: RFC9110 + "15.5.16",
    422: "https://tools.ietf.org/html/rfc4918#section-11.2",
    429: None,  # the one status whose problem has no type
    500: RFC9110 + "15.6.1", 503: RFC9110 + "15.6.4", 504: RFC9110 + "15.6.5",
}
NOT_A_REQUEST = (
    "The request body is not a conversion request. "
    "Send a JSON object with an html string and, optionally, options."
)
INVALID = "The conversion request is invalid."
FAILED = "The document could not be converted."
NO_SIGNAL = "The document did not signal that it was ready."
DENIED = "The document violates the rendering policy."
BUSY = "The server is busy. Try again later."
UNAVAILABLE = "The browser that renders documents is unavailable."
LATE = "The conversion did not finish in time."


def either(*, rust, dotnet, because):
    """What to expect where the two servers differ on purpose: the value for the one under test.

    `because` is for the reader. DIFFERENCES.md lists what the Rust server does differently.
    """
    return {"rust": rust, "dotnet": dotnet}[Target.server]


REFUSAL_CLOSES = either(
    rust="close", dotnet=None,
    because="A client that keeps its connection to a busy server never tries a new one.",
)


def only(server, because):
    """Marks a test, or a class of them, for what the other server does not have or do at all."""

    def mark(test):
        test.only = server
        return test

    return mark


def deviates(note):
    """Marks a test of something both servers do although the .NET server's documentation says otherwise.

    `note` names the entry in NOTES.md, and the runner prints it with a failure.
    """

    def mark(test):
        @functools.wraps(test)
        def wrapped(self, *arguments):
            return test(self, *arguments)

        wrapped.deviation = note
        return wrapped

    return mark


class Case(unittest.TestCase):
    """Tests that share one server, started with `env`, or that start their own when it is None."""

    env = None
    cost = 5  # roughly how many seconds the class takes; the longest start first
    maxDiff = 4000

    @classmethod
    def setUpClass(cls):
        if cls.env is not None:
            cls.server = Server(cls.env)
            cls.addClassCleanup(cls.server.stop)

    def serve(self, env=None, **options):
        server = Server(env, **options)
        self.addCleanup(server.stop)
        return server

    def open_gate(self):
        gate = Gate()
        self.addCleanup(gate.close)
        return gate

    def start(self, server, html, headers=(), **options):
        """Starts a conversion whose connection closes with the test."""
        connection = server.start(html, headers, **options)
        self.addCleanup(connection.close)
        return connection

    def convert_all(self, documents, server=None):
        """Converts the documents, (html, options) by label, a few at a time: the responses by label."""
        server = server or self.server
        with concurrent.futures.ThreadPoolExecutor(4) as pool:  # as many as a caller may by default
            sent = {label: pool.submit(server.convert, html, **options) for label, (html, options) in documents.items()}
        return {label: response.result() for label, response in sent.items()}

    def assert_problem(self, response, status, kind, title, detail=None, *, errors=None, retry_after=None):
        """The response is exactly this problem; only the trace ID and parser messages may vary.

        `detail` is the exact text, a compiled pattern, or None when the member must be absent.
        `errors` is the paths of the parser's messages, or None when the member must be absent.
        """
        self.assertEqual((response.status, response.media_type), (status, "application/problem+json"), response)
        self.assertTrue(response.complete, response)
        problem = response.json()
        self.assertRegex(problem.pop("traceId", "missing"), TRACE_ID)
        if isinstance(detail, re.Pattern):
            self.assertRegex(problem.get("detail", "missing"), detail)
            detail = problem["detail"]
        expected = {"title": title, "status": status, "kind": kind}
        if TYPES[status] is not None:
            expected["type"] = TYPES[status]
        if detail is not None:
            expected["detail"] = detail
        if errors is not None:
            self.assertEqual(sorted(problem.get("errors", {})), sorted(errors), problem)
            for messages in problem.pop("errors").values():
                self.assertTrue(messages and all(isinstance(m, str) and m for m in messages), messages)
        self.assertEqual(problem, expected)
        self.assertEqual(response.header("retry-after"), None if retry_after is None else str(retry_after))
        if status in (429, 503):
            self.assertEqual(response.header("connection"), REFUSAL_CLOSES)

    def assert_invalid(self, response, detail):
        self.assert_problem(response, 400, "InvalidRequest", INVALID, detail)

    def assert_converted(self, response):
        self.assertEqual((response.status, response.media_type), (200, "application/pdf"), response)
        self.assertTrue(response.complete, "the PDF was cut short")

    def assert_unauthorized(self, response, challenge):
        self.assert_problem(
            response, 401, "Unauthorized", "Unauthorized",
            "Valid conversion service credentials are required.",
        )
        self.assertEqual(response.header("www-authenticate"), challenge)

    def assert_forbidden(self, response, detail="The caller is not authorized for this operation."):
        self.assert_problem(response, 403, "Forbidden", "Forbidden", detail)
        self.assertIsNone(response.header("www-authenticate"))


KEY_HEADER = "X-Reports-Api-Key"


def credential(identifier):
    return f"{identifier}.{hashlib.sha256(identifier.encode()).hexdigest()}"


def key(identifier):
    """The request header that presents the key `identifier`."""
    return [(KEY_HEADER, credential(identifier))]


def api_keys(*keys):
    """The settings for API keys given as (id, caller, permissions[, more settings])."""
    env = {"ReportsServer__Authentication__Mode": "ApiKey"}
    for index, (identifier, caller, permissions, *more) in enumerate(keys):
        prefix = f"ReportsServer__Authentication__ApiKeys__{index}__"
        digest = hashlib.sha256(credential(identifier).encode()).digest()
        settings = {"Id": identifier, "Hash": base64.b64encode(digest).decode(), "CallerId": caller}
        settings |= {f"Permissions__{n}": permission for n, permission in enumerate(permissions)}
        for extra in more:
            settings |= extra
        env |= {prefix + name: value for name, value in settings.items()}
    return env


CONVERT, DIAGNOSTICS, TENANTS = "reports.convert", "reports.diagnostics", "reports.tenants"
