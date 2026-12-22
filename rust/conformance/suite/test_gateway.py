"""Gateway mode: which renderer gets a conversion, with what, and what its answer becomes."""

import json
import os
import shutil
import socket
import tempfile
import threading
import time

from . import http
from .case import (
    BUSY, CONVERT, DIAGNOSTICS, FAILED, INVALID, LATE, NOT_A_REQUEST, NO_SIGNAL, DENIED, TENANTS, UNAVAILABLE,
    Case, api_keys, deviates, key,
)
from .renderer import PDF, FakeRenderer, chunk, pdf_head, problem, reply
from .server import RUN, Server, Target, bind_address, wait_for

GATEWAY = "ReportsServer__Gateway__"
TENANT = "X-Reports-Tenant"
NOT_A_PDF = "The tenant's renderer did not answer with a PDF."
DOWN = "The tenant's renderer is unavailable."
UNREACHED = "The tenant's renderer could not be reached."
NO_RENDERER = "The tenant has no renderer."
NO_DIRECTORY = "The renderer directory is unavailable."
CROWDED = "The tenant's in-flight conversion limit was reached. Retry later."


def gateway_env(renderers, callers, permissions=(CONVERT,), **settings):
    """A gateway's settings.

    `renderers` maps tenants to renderer URLs, or is a Records directory. `callers` maps caller IDs,
    which are their keys' IDs too, to their tenants and (with a final hyphen) prefixes.
    """
    env = {
        **api_keys(*((caller, caller, permissions) for caller in callers)),
        "ReportsServer__Mode": "Gateway", GATEWAY + "AllowHttpRenderers": "true",
        "ReportsServer__Limits__MaxConcurrentRequestsPerCaller": 64,
    }
    member = 0
    for caller, tenants in callers.items():
        if not tenants:
            continue
        env[f"{GATEWAY}Tenants__{member}__CallerId"] = caller
        for index, tenant in enumerate(tenants):
            group = "TenantPrefixes" if tenant.endswith("-") else "Tenants"
            env[f"{GATEWAY}Tenants__{member}__{group}__{index}"] = tenant
        member += 1
    if isinstance(renderers, Records):
        env |= {GATEWAY + "Records__Store": "File", GATEWAY + "Records__Path": renderers.path}
    else:
        env[GATEWAY + "Records__Store"] = "Configuration"
        for index, (tenant, renderer) in enumerate(renderers.items()):
            prefix = f"{GATEWAY}Records__Renderers__{index}__"
            details = renderer if isinstance(renderer, dict) else {"Url": renderer}
            env |= {prefix + "TenantId": tenant, prefix + "ApiKey": secret(tenant)}
            env |= {prefix + name: value for name, value in details.items()}
    return env | {GATEWAY + name: value for name, value in settings.items()}


def secret(tenant):
    """The credential a tenant's renderer expects of the gateway."""
    return f"gateway.{tenant}-secret"


class Records:
    """The directory of a gateway's File store, written the way another process would.

    In a container it is the server's own user that writes, inside the container: a file on a volume
    shared with the host may show its old content for a moment.
    """

    def __init__(self):
        self.path = "/tmp/records" if Target.in_docker() else tempfile.mkdtemp(prefix=RUN + "-records-")
        self.server = None  # set once it runs

    def run(self, script, data=""):
        self.server.shell(f"mkdir -p -m 700 {self.path} && cd {self.path} && {script}", data=data)

    def put(self, name, url, **changes):
        self.write(name, json.dumps({"tenantId": name, "url": url, "apiKey": secret(name), **changes}))

    def write(self, name, text):
        self.run(f"cat > .{name}.tmp && mv .{name}.tmp {name}.json", text)

    def remove(self, name):
        self.run(f"rm -f {name}.json")

    def close(self):
        if not Target.in_docker():
            shutil.rmtree(self.path, ignore_errors=True)


def tenant(name):
    return [(TENANT, name)]


class GatewayCase(Case):
    renderers = {"acme": {}}  # tenant: more settings of its renderer
    callers = {"app": ["acme"]}
    settings = {}
    env = None

    @classmethod
    def setUpClass(cls):
        cls.renderer = FakeRenderer()
        cls.addClassCleanup(cls.renderer.close)
        records = {name: {"Url": cls.renderer.url(name), **more} for name, more in cls.renderers.items()}
        cls.server = Server(gateway_env(records, cls.callers, **cls.settings))
        cls.addClassCleanup(cls.server.stop)

    def setUp(self):
        self.renderer.requests.clear()
        self.renderer.on.clear()

    def convert(self, *headers, caller="app", html="<p>x</p>", **options):
        return self.server.convert(html, key(caller) + [h for group in headers for h in group], **options)

    def assert_relayed(self, response, body=PDF):
        self.assert_converted(response)
        self.assertEqual(response.body, body)

    def assert_unavailable(self, response, detail):
        self.assert_problem(response, 503, "BrowserUnavailable", UNAVAILABLE, detail, retry_after=5)

    def assert_busy(self, response, detail):
        self.assert_problem(response, 503, "Busy", BUSY, detail, retry_after=1)


class RoutingTests(GatewayCase):
    renderers = {"acme": {}, "beta": {}, "solo": {}, "my-one": {}}
    callers = {"app": ["acme"], "multi": ["acme", "beta", "lost"], "maker": ["my-", "solo"], "nobody": []}

    def test_the_pdf_is_relayed_as_the_servers_own(self):
        response = self.convert()
        self.assert_relayed(response)
        self.assertEqual(
            response.header("content-disposition"), "attachment; filename=output.pdf; filename*=UTF-8''output.pdf"
        )
        self.assertEqual(response.header("transfer-encoding"), "chunked")

    def test_the_renderer_gets_the_gateways_credential_and_nothing_of_the_callers(self):
        extra = [
            ("Cookie", "a=b"), ("Authorization", "Bearer caller"), ("X-Custom", "1"), ("Accept-Language", "es"),
            ("User-Agent", "caller/1"), ("baggage", "secret=1"), ("tracestate", "a=b"), ("X-Forwarded-For", "1.2.3.4"),
            ("traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
        ]
        self.assert_relayed(self.convert(extra, tenant("acme")))
        request, = self.renderer.requests
        self.assertEqual((request.method, request.path), ("POST", "/acme/convert"))
        self.assertEqual(request.header("x-reports-api-key"), secret("acme"))
        self.assertEqual(request.header("content-type").split(";")[0], "application/json")
        self.assertEqual(request.header("host"), f"{Target.host()}:{self.renderer.port}")
        names = {name.lower() for name, _ in request.headers}
        framing = {"transfer-encoding", "content-length"}
        self.assertEqual(names - framing, {"host", "x-reports-api-key", "content-type"})

    def test_a_renderers_headers_do_not_reach_the_caller(self):
        self.renderer.on["acme"] = reply(200, PDF, "application/pdf", [
            ("Set-Cookie", "a=b"), ("X-Internal", "1"), ("Content-Disposition", "inline; filename=evil.html"),
        ])
        response = self.convert()
        self.assert_relayed(response)
        self.assertLessEqual(
            response.names, {"content-type", "content-disposition", "transfer-encoding", "date", "server"}
        )
        self.assertNotIn("evil", response.header("content-disposition"))

    def wire(self, **options):
        self.assert_relayed(self.convert(html="<p>\u00e9 \U0001f600 \"</p>", **options))
        body = json.loads(self.renderer.requests[-1].body)
        self.assertEqual(body["html"], "<p>\u00e9 \U0001f600 \"</p>")
        self.assertEqual(set(body), {"html", "options"})
        return body["options"]

    def test_the_options_are_spelled_out(self):
        defaults = {
            "orientation": "portrait", "paperSize": "letter", "printBackground": True, "scale": 1,
            "margins": {"top": 0.4, "bottom": 0.4, "left": 0.4, "right": 0.4}, "displayHeaderFooter": False,
            "preferCSSPageSize": False, "generateTaggedPdf": True, "waitTimeoutSeconds": 30,
        }
        self.assertEqual(self.wire(), defaults)
        self.assertEqual(
            self.wire(
                orientation="LANDSCAPE", paperWidth=5, paperHeight=7.25, margins={"top": 1}, printBackground=False,
                scale=1.5, headerTemplate="<b>h</b>", footerTemplate="f", displayHeaderFooter=True, pageRanges="1-2",
                preferCSSPageSize=True, generateTaggedPdf=False, waitForSignal="done", waitTimeoutSeconds=-0.001,
            ),
            {
                "orientation": "landscape", "paperWidth": 5, "paperHeight": 7.25, "printBackground": False, "scale": 1.5,
                "margins": {"top": 1, "bottom": 0.4, "left": 0.4, "right": 0.4}, "headerTemplate": "<b>h</b>",
                "footerTemplate": "f", "displayHeaderFooter": True, "pageRanges": "1-2", "preferCSSPageSize": True,
                "generateTaggedPdf": False, "waitForSignal": "done", "waitTimeoutSeconds": -0.001,
            },
        )
        self.assertEqual(self.wire(paperSize="A3", waitTimeoutSeconds=0.25),
                         {**defaults, "paperSize": "a3", "waitTimeoutSeconds": 0.25})
        # A custom size that is a named one travels by its name.
        self.assertEqual(self.wire(paperWidth=8.5, paperHeight=14), {**defaults, "paperSize": "legal"})

    def test_which_tenant_a_header_selects(self):
        missing, repeated = f"Name the product tenant in the {TENANT} header.", f"Send the {TENANT} header once."
        other = "The caller does not belong to the requested product tenant."
        for caller, headers, expected in (
            ("app", [], "acme"), ("app", tenant("acme"), "acme"), ("app", tenant(""), "acme"),
            ("app", tenant("beta"), other), ("app", tenant("ACME"), other), ("app", tenant("acme,beta"), other),
            ("app", tenant("acme") * 2, repeated),
            ("multi", tenant("acme"), "acme"), ("multi", tenant("beta"), "beta"), ("multi", tenant("solo"), other),
            ("multi", [], missing), ("multi", tenant(""), missing), ("multi", tenant("acme") + tenant("beta"), repeated),
            ("maker", tenant("solo"), "solo"), ("maker", tenant("my-one"), "my-one"), ("maker", tenant("my-"), other),
            ("maker", tenant("my-One"), other), ("maker", tenant("my-" + "a" * 61), other), ("maker", tenant("myx"), other),
            ("maker", tenant("acme"), other), ("maker", [], missing),
            ("nobody", [], "The caller does not belong to any product tenant."),
            ("nobody", tenant("acme"), "The caller does not belong to any product tenant."),
        ):
            with self.subTest(caller=caller, headers=[value for _, value in headers]):
                self.renderer.requests.clear()
                response = self.convert(headers, caller=caller)
                if expected in (missing, repeated):
                    self.assert_invalid(response, expected)
                elif " " in expected:
                    self.assert_forbidden(response, expected)
                else:
                    self.assert_relayed(response)
                    self.assertEqual([r.path for r in self.renderer.requests], [f"/{expected}/convert"])
                    continue
                self.assertEqual(self.renderer.requests, [])

    def test_a_tenant_without_a_renderer(self):
        self.assert_unavailable(self.convert(tenant("lost"), caller="multi"), NO_RENDERER)
        self.assert_unavailable(self.convert(tenant("my-other"), caller="maker"), NO_RENDERER)

    def test_requests_are_checked_before_they_are_sent(self):
        self.assert_invalid(self.convert(html=" "), "HTML content is required.")
        self.assert_invalid(self.convert(orientation="x"), "Unknown orientation 'x'. Use portrait or landscape.")
        response = self.server.post("{", key("app"))
        self.assertEqual((response.status, response.json()["detail"]), (400, NOT_A_REQUEST))
        self.assertEqual(self.server.convert("<p>x").status, 401)
        self.assertEqual(self.server.post("{}", key("app"), content_type="text/plain").status, 415)
        self.assertEqual(self.renderer.requests, [])

    @deviates("signal checks in a gateway")
    def test_signal_options_are_left_to_the_renderer(self):
        for options in ({"waitForSignal": " "}, {"waitForSignal": "x", "waitTimeoutSeconds": -5}):
            with self.subTest(options):
                self.assert_relayed(self.convert(**options))

    def test_the_tenant_is_resolved_before_the_body(self):
        self.assertEqual(self.server.post("{", key("nobody")).status, 403)
        response = self.server.post("{", key("multi"))
        self.assertEqual(response.json()["detail"], f"Name the product tenant in the {TENANT} header.")

    def test_it_starts_no_browser(self):
        self.convert()
        self.assertIsNone(self.server.browser())
        self.assertEqual([p for p in self.server.processes() if "chrome" in p.command], [])

    def test_there_are_no_tenant_endpoints_without_provisioning(self):
        response = self.server.request("DELETE", "/tenants/my-one", headers=key("maker"))
        self.assert_problem(response, 404, "InvalidRequest", "Not Found")


class AnswerTests(GatewayCase):
    settings = {"MaxPdfBytes": 200_000, "RendererTimeout": "00:00:15"}
    cost = 12

    def test_a_large_pdf_streams_through(self):
        body = b"%PDF-" + os.urandom(150_000)
        self.renderer.on["acme"] = pdf_head() + b"".join(
            chunk(body[start:start + 7000]) for start in range(0, len(body), 7000)
        ) + b"0\r\n\r\n"
        self.assert_relayed(self.convert(), body)

    def test_the_pdf_is_relayed_as_it_arrives(self):
        more = threading.Event()

        def answer(_, peer):
            peer.send(pdf_head() + chunk(PDF))
            more.wait(20)
            peer.send(chunk(b"rest") + b"0\r\n\r\n")

        self.renderer.on["acme"] = answer
        connection = self.start(self.server, "<p>x", key("app"))
        response = connection.read_head()  # before the renderer has finished
        self.assertEqual(response.status, 200)
        more.set()
        self.assertEqual(connection.read_body(response).body, PDF + b"rest")

    def test_a_first_chunk_shorter_than_the_signature(self):
        self.renderer.on["acme"] = pdf_head() + b"".join(chunk(bytes([b])) for b in PDF) + b"0\r\n\r\n"
        self.assert_relayed(self.convert())

    def test_a_200_that_is_not_a_pdf(self):
        for label, answer in {
            "HTML": reply(200, "<h1>hi</h1>", "text/html"),
            "a PDF under another type": reply(200, PDF, "application/octet-stream"),
            "a PDF without a type": reply(200, PDF, None),
            "something else under its type": reply(200, "<h1>not a pdf</h1>", "application/pdf"),
            "too short": reply(200, "%PDF", "application/pdf"),
            "empty": reply(200, "", "application/pdf"),
            "an empty chunked body": pdf_head() + b"0\r\n\r\n",
            "no framing": pdf_head(None) + PDF,
        }.items():
            with self.subTest(label):
                self.renderer.on["acme"] = answer
                self.assert_problem(self.convert(), 500, "RenderFailed", FAILED, NOT_A_PDF)

    def test_the_type_may_have_parameters(self):
        self.renderer.on["acme"] = reply(200, PDF, "Application/PDF; x=y")
        self.assert_relayed(self.convert())

    def test_a_pdf_over_the_limit(self):
        body = b"%PDF-" + b"x" * 199_995
        self.renderer.on["acme"] = reply(200, body, "application/pdf")
        self.assert_relayed(self.convert(), body)
        self.renderer.on["acme"] = reply(200, body + b"x", "application/pdf")
        detail = "The PDF is larger than the gateway relays."
        self.assert_problem(self.convert(), 500, "RenderFailed", FAILED, detail)
        # Found out only on the way, it breaks the response.
        self.renderer.on["acme"] = pdf_head() + chunk(body) + chunk(b"x" * 100) + b"0\r\n\r\n"
        self.assert_broken(self.convert)

    def assert_broken(self, send):
        """The caller sees a 200 that breaks off, or no response at all, but never a whole one."""
        try:
            response = send()
        except http.NoResponse:
            return
        self.assertEqual(response.status, 200)
        self.assertFalse(response.complete, "a PDF cut short must not look complete")

    def test_a_pdf_cut_short(self):
        for label, answer in {
            "between chunks": pdf_head() + chunk(PDF * 2000),
            "within a chunk": pdf_head() + chunk(PDF) + b"ffff\r\nabc",
            "before its length": pdf_head("Content-Length: 90000") + PDF * 2000,
        }.items():
            with self.subTest(label):
                self.renderer.on["acme"] = answer
                self.assert_broken(self.convert)

    def test_a_pdf_cut_short_before_its_signature(self):
        self.renderer.on["acme"] = pdf_head("Content-Length: 900") + b"%P"
        self.assert_unavailable(self.convert(), "The tenant's renderer broke off the PDF.")

    def test_errors_of_the_renderer(self):
        rejected = "The tenant's renderer rejected the request."
        failed = "The tenant's renderer could not convert the document."
        late = "The tenant's renderer did not finish the conversion in time."
        large = (
            "The document is larger than the tenant's renderer accepts once encoded for it. Emoji and other characters "
            "outside the Basic Multilingual Plane count up to three times their size; send a smaller document."
        )
        invalid, signal, denied = (400, "InvalidRequest", INVALID), (422, "SignalTimeout", NO_SIGNAL), (422, "PolicyDenied", DENIED)
        down, broken = (503, "BrowserUnavailable", UNAVAILABLE), (500, "RenderFailed", FAILED)
        proxy = "application/json; charset=utf-8"
        for answer, (status, kind, title), detail in (
            (problem(400, "InvalidRequest", "Bad 'x'."), invalid, "Bad 'x'."),
            (problem(422, "SignalTimeout", "Never called."), signal, "Never called."),
            (problem(422, "PolicyDenied", "An asset."), denied, "An asset."),
            (problem(400, "InvalidRequest"), invalid, rejected),
            (problem(422, "SignalTimeout"), signal, "The document did not signal that it was ready."),
            (problem(422, "PolicyDenied"), denied, "The document violates the rendering policy."),
            (problem(500, "RenderFailed", "/opt/internal"), broken, failed),
            (problem(503, "BrowserUnavailable", "internal"), down, DOWN),
            (problem(504, "Timeout", "internal"), (504, "Timeout", LATE), late),
            (problem(401, "Unauthorized", "internal"), down, DOWN), (problem(403, "Forbidden"), down, DOWN),
            (problem(403), down, DOWN), (reply(401, "", "text/plain"), down, DOWN),
            (problem(400, "Unauthorized"), down, DOWN),
            (problem(400, "Canceled", "x"), broken, failed), (problem(400, "Bogus", "x"), broken, failed),
            (problem(400, "invalidrequest", "x"), broken, failed), (problem(400, 1), broken, failed),
            (reply(400, "not json"), broken, failed), (reply(400, "[]"), broken, failed),
            (reply(502, "upstream", "text/plain"), down, DOWN), (reply(500, "", None), down, DOWN),
            (problem(503), down, DOWN),
            (reply(404, "<h1>", "text/html"), broken, failed), (reply(204, "", None), broken, failed),
            (problem(413, "InvalidRequest", "internal"), invalid, large), (reply(413, "", None), invalid, large),
            # Under another type, a problem is not believed.
            (reply(400, {"kind": "InvalidRequest", "detail": "x"}, "application/json"), broken, failed),
            # The sandbox platform's own answers.
            (reply(403, {"error": "Sandbox is not running"}, proxy), down, "The tenant's renderer is not running."),
            (reply(404, {"error": "Not found"}, proxy), down, DOWN),
            (reply(403, {"error": "x", "errorCode": "IpAccessDenied"}, proxy), down, DOWN),
            (reply(403, {"error": "other"}, proxy), broken, failed),
            (reply(404, {"error": "Not found"}), broken, failed),
        ):
            with self.subTest(answer.decode()):
                self.renderer.requests.clear()
                self.renderer.on["acme"] = answer.replace(b"\r\n\r\n", b"\r\nRetry-After: 3600\r\n\r\n", 1)
                retry_after = 5 if kind == "BrowserUnavailable" else None
                self.assert_problem(self.convert(), status, kind, title, detail, retry_after=retry_after)
                self.assertEqual(len(self.renderer.requests), 1)

    def test_a_detail_is_cleaned_and_cut(self):
        for detail, expected in (
            ("a\u0000b\u001b[31mc\r\nd", "ab[31mcd"), ("  \u202eleft\u200b ", "left"), ("x" * 600, "x" * 512),
            ("x" * 511 + "\U0001f600", "x" * 511), ("\n\t", "The tenant's renderer rejected the request."),
            ("é \U0001f600", "é \U0001f600"),
        ):
            with self.subTest(repr(detail[:20])):
                self.renderer.on["acme"] = problem(400, "InvalidRequest", detail)
                self.assert_invalid(self.convert(), expected)

    def test_text_that_is_not_valid_counts_as_missing(self):
        rejected = "The tenant's renderer rejected the request."
        self.renderer.on["acme"] = reply(400, '{"kind":"InvalidRequest","detail":"\\ud800"}')
        self.assert_invalid(self.convert(), rejected)
        self.renderer.on["acme"] = reply(400, b'{"kind":"InvalidRequest","detail":"\xff\xfe"}')
        self.assertIn(self.convert().status, (400, 500))
        self.renderer.on["acme"] = reply(400, '{"kind":"\\ud800","detail":"x"}')
        self.assertEqual(self.convert().status, 500)

    def test_an_error_body_is_read_up_to_sixteen_kibibytes(self):
        def padded(size):
            body = '{"kind":"InvalidRequest","detail":"kept","x":"%s"}'
            return reply(400, body % ("x" * (size - len(body) + 2)))

        self.renderer.on["acme"] = padded(16384)
        self.assert_invalid(self.convert(), "kept")
        self.renderer.on["acme"] = padded(16385)
        self.assertEqual(self.convert().status, 500)

    def test_a_redirect_is_not_followed(self):
        for status in (301, 302, 307, 308):
            with self.subTest(status):
                self.renderer.requests.clear()
                headers = [("Location", self.renderer.url("elsewhere"))]
                self.renderer.on["acme"] = reply(status, "", None, headers)
                self.assertEqual(self.convert().json()["kind"], "RenderFailed")
                self.assertEqual([r.path for r in self.renderer.requests], ["/acme/convert"])

    def test_a_renderer_that_hangs_up(self):
        self.renderer.on["acme"] = lambda request, peer: None
        self.assert_unavailable(self.convert(), UNREACHED)
        self.assertEqual(len(self.renderer.requests), 1)

    def test_a_busy_renderer_is_asked_again(self):
        for busy in (problem(503, "Busy"), problem(429, "Busy"), reply(429, "slow down", "text/plain")):
            with self.subTest(busy.decode()):
                self.renderer.requests.clear()
                self.renderer.on["acme"] = [busy, busy, reply(200, PDF, "application/pdf")]
                started = time.monotonic()
                self.assert_relayed(self.convert())
                self.assertGreaterEqual(time.monotonic() - started, 0.2)  # two pauses of 100 to 500 ms
                self.assertEqual(len(self.renderer.requests), 3)
                self.assertEqual(len({request.body for request in self.renderer.requests}), 1)

    def test_a_renderer_that_stays_busy(self):
        self.renderer.on["acme"] = problem(503, "Busy", "internal")
        self.assert_busy(self.convert(), "The tenant's renderer is busy. Retry later.")
        self.assertEqual(len(self.renderer.requests), 9)

    def test_a_caller_that_leaves_cancels_the_renderers_request(self):
        canceled = []
        self.renderer.on["acme"] = lambda request, peer: canceled.append(peer.closed_within(10))
        connection = self.start(self.server, "<p>x", key("app"))
        self.renderer.wait_for("acme")
        connection.close()
        wait_for(lambda: canceled, message="the end of the renderer's request")
        self.assertEqual(canceled, [True])


class RendererTimeoutTests(GatewayCase):
    settings = {"RendererTimeout": "00:00:02"}

    def test_before_the_first_byte(self):
        self.renderer.on["acme"] = lambda request, peer: peer.closed_within(10) and None
        started = time.monotonic()
        response = self.convert()
        self.assertTrue(2 <= time.monotonic() - started < 15)
        detail = "The tenant's renderer did not finish the conversion in time."
        self.assert_problem(response, 504, "Timeout", LATE, detail)

    def test_after_the_first_byte(self):
        def answer(_, peer):
            peer.send(pdf_head() + chunk(PDF * 100))
            peer.closed_within(10)

        self.renderer.on["acme"] = answer
        response = self.convert()
        self.assertEqual((response.status, response.complete), (200, False))

    def test_a_busy_renderer_past_the_deadline(self):
        def answer(_, peer):
            time.sleep(0.6)
            return problem(503, "Busy")

        self.renderer.on["acme"] = answer
        self.assertEqual(self.convert().status, 504)


class UnreachableRendererTests(Case):
    cost = 12

    def test_a_refused_connection_and_a_stalled_handshake(self):
        with socket.create_server((bind_address(), 0)) as silent:
            urls = {
                "refused": "http://127.0.0.1:9", "unknown": "http://nowhere.invalid",
                "stalled": f"https://{Target.host()}:{silent.getsockname()[1]}",
            }
            server = self.serve(gateway_env(urls, {"app": list(urls)}))
            for name, least in (("refused", 0), ("unknown", 0), ("stalled", 9)):
                with self.subTest(name):
                    started = time.monotonic()
                    response = server.convert("<p>x", key("app") + tenant(name))
                    self.assertGreaterEqual(time.monotonic() - started, least)
                    self.assert_problem(response, 503, "BrowserUnavailable", UNAVAILABLE, UNREACHED, retry_after=5)


class TenantLimitTests(GatewayCase):
    renderers = {"wide": {}, "narrow": {"MaxConcurrentRequests": 4}, "single": {"MaxConcurrentRequests": 1}}
    callers = {"app": ["wide", "narrow", "single"], "other": ["wide"], "few": ["wide", "narrow"]}
    settings = {"MaxConcurrentRequestsPerTenant": 3, "Replicas": 2}

    def fill(self, name, count, callers=("app",)):
        """Fills the tenant's limit, checks that one more is refused, and frees it again."""
        release = threading.Event()

        def answer(_, peer):
            release.wait(30)
            return reply(200, PDF, "application/pdf")

        self.renderer.on[name] = answer
        connections = [
            self.start(self.server, "<p>x", key(callers[n % len(callers)]) + tenant(name)) for n in range(count)
        ]
        try:
            self.renderer.wait_for(name, count)
            for caller in callers:
                self.assert_busy(self.convert(tenant(name), caller=caller), CROWDED)
            self.assertEqual(len(self.renderer.to(name)), count)
        finally:
            release.set()
        for connection in connections:
            self.assert_relayed(connection.read_response())
        wait_for(lambda: self.convert(tenant(name)).status == 200, message="a free slot")

    def test_the_gateways_limit_holds_across_callers(self):
        self.fill("wide", 3, callers=("app", "other"))

    def test_a_replica_admits_its_share_of_what_the_renderer_does(self):
        self.fill("narrow", 2)

    def test_the_share_is_at_least_one(self):
        self.fill("single", 1)


class FileRecordTests(Case):
    """Records read from files, which other processes write."""

    cost = 14

    def open(self, callers=None, **settings):
        self.renderer = FakeRenderer()
        self.addCleanup(self.renderer.close)
        self.records = Records()
        self.addCleanup(self.records.close)
        callers = callers or {"app": ["acme", "beta", "gone"], "maker": ["my-"]}
        env = gateway_env(self.records, callers, permissions=[CONVERT, DIAGNOSTICS], **settings)
        self.records.server = self.serve(env)
        return self.records.server

    def convert(self, server, name, caller="app"):
        return server.convert("<p>x", key(caller) + tenant(name))

    def assert_unavailable(self, response, detail):
        self.assert_problem(response, 503, "BrowserUnavailable", UNAVAILABLE, detail, retry_after=5)

    def test_records_are_read_when_needed(self):
        server = self.open(Records__CacheDuration="00:00:00")
        self.assert_unavailable(self.convert(server, "acme"), NO_RENDERER)
        self.records.put("acme", self.renderer.url("first"))
        self.assert_converted(self.convert(server, "acme"))
        self.assertEqual(self.renderer.requests[-1].header("x-reports-api-key"), secret("acme"))
        self.records.put("acme", self.renderer.url("second") + "/", sandboxId="s-1", maxConcurrentRequests=8)
        self.assert_converted(self.convert(server, "acme"))
        self.assertEqual([r.path for r in self.renderer.requests], ["/first/convert", "/second/convert"])
        self.records.put("my-app", self.renderer.url("third"))
        self.assert_converted(self.convert(server, "my-app", "maker"))
        self.records.remove("acme")
        self.assert_unavailable(self.convert(server, "acme"), NO_RENDERER)

    def test_a_damaged_record_fails_only_its_tenant(self):
        server = self.open(Records__CacheDuration="00:00:00")
        self.records.put("beta", self.renderer.url("beta"))
        good = {"tenantId": "acme", "url": "https://renderer.test", "apiKey": "a.b"}
        for label, text in {
            "no JSON": "{", "empty": "", "null": "null", "nothing in it": "{}",
            "another tenant's": json.dumps({**good, "tenantId": "beta"}),
            "a file URL": json.dumps({**good, "url": "file:///etc/passwd"}),
            "no key": json.dumps({**good, "apiKey": ""}),
            "no concurrency": json.dumps({**good, "maxConcurrentRequests": 0}),
        }.items():
            with self.subTest(label):
                self.records.write("acme", text)
                self.assert_unavailable(self.convert(server, "acme"), NO_DIRECTORY)
                self.assertEqual(server.get("/health/ready").status, 200)
        for label, changes in {"a query": {"url": "http://renderer.test?x"}, "a key with a space": {"apiKey": "a b"}}.items():
            with self.subTest(label):
                self.records.write("acme", json.dumps({**good, **changes}))
                self.assert_unavailable(self.convert(server, "acme"), DOWN)
        self.assert_converted(self.convert(server, "beta"))

    def test_records_are_cached(self):
        server = self.open(Records__CacheDuration="00:10:00")
        self.records.put("acme", self.renderer.url("old"))
        self.assert_converted(self.convert(server, "acme"))
        self.records.put("acme", self.renderer.url("new"))
        self.assert_converted(self.convert(server, "acme"))
        self.assertEqual([r.path for r in self.renderer.requests], ["/old/convert"] * 2)
        # A renderer that rejects the credential, or that the platform no longer finds, is looked up again.
        for refusal in (problem(401, "Unauthorized"), reply(404, {"error": "Not found"}, "application/json")):
            with self.subTest(refusal.decode()):
                self.renderer.on["old"] = refusal
                self.records.put("acme", self.renderer.url("old"))
                wait_for(lambda: self.convert(server, "acme").status == 503, message="the refusal")
                self.records.put("acme", self.renderer.url("new"))
                self.assert_converted(self.convert(server, "acme"))
                self.renderer.on["new"] = [problem(401, "Unauthorized"), reply(200, PDF, "application/pdf")]
                self.records.put("acme", self.renderer.url("old"))
                self.assertEqual(self.convert(server, "acme").status, 503)
                self.renderer.on.clear()

    def test_a_missing_record_is_remembered_for_five_seconds(self):
        server = self.open(Records__CacheDuration="00:10:00")
        started = time.monotonic()
        self.assert_unavailable(self.convert(server, "gone"), NO_RENDERER)
        self.records.put("gone", self.renderer.url("gone"))
        self.assert_unavailable(self.convert(server, "gone"), NO_RENDERER)
        wait_for(lambda: self.convert(server, "gone").status == 200, timeout=15, message="the new record")
        self.assertGreaterEqual(time.monotonic() - started, 4.5)

    def test_new_tenants_have_a_budget(self):
        server = self.open(MaxNewTenantLookupsPerCallerPerSecond=2)
        self.records.put("my-known", self.renderer.url("known"))
        self.assert_converted(self.convert(server, "my-known", "maker"))
        connections = [
            self.start(server, "<p>x", key("maker") + tenant(f"my-new-{n}")) for n in range(12)
        ]
        details = [connection.read_response() for connection in connections]
        spent = [r for r in details if r.json()["kind"] == "Busy"]
        self.assertGreaterEqual(len(spent), 6)
        self.assertLess(len(spent), 12)
        detail = "The caller named more new tenants than the gateway looks up per second. Retry later."
        self.assert_problem(spent[0], 503, "Busy", BUSY, detail, retry_after=1)
        # Known tenants and other callers' listed ones cost nothing.
        self.assert_converted(self.convert(server, "my-known", "maker"))
        self.assert_unavailable(self.convert(server, "gone"), NO_RENDERER)

    def test_a_directory_others_may_write_to_is_refused(self):
        server = self.open(Records__CacheDuration="00:00:00")
        self.records.put("acme", self.renderer.url("acme"))
        self.assert_converted(self.convert(server, "acme"))
        self.records.run("chmod 777 .")
        self.assert_unavailable(self.convert(server, "acme"), NO_DIRECTORY)
        env = gateway_env(self.records, {"app": ["acme"]}, permissions=[CONVERT, DIAGNOSTICS])
        fresh = self.records.server = self.serve(env, ready=False)
        self.records.run("chmod 777 .")
        self.assertEqual(fresh.get("/health/ready").status, 503)
        self.assertEqual(fresh.get("/health/live").status, 200)
        report = fresh.get("/health/details", key("app"))
        self.assertEqual(report.status, 503)
        check = report.json()["checks"]["renderer_records"]
        self.assertEqual(check["status"], "Unhealthy")
        self.assertRegex(check["description"], r"\AThe renderer record store did not answer \(\w+\)\.\Z")


class GatewayHealthTests(Case):
    def test_the_configuration_store_is_always_ready(self):
        server = self.serve(gateway_env(
            {"acme": "http://renderer.test"}, {"app": ["acme"]}, permissions=[CONVERT, DIAGNOSTICS],
        ))
        for path in ("/health/live", "/health/ready"):
            self.assertEqual(server.get(path).json(), {"status": "Healthy"})
        self.assertEqual(server.get("/health/details").status, 401)
        self.assertEqual(server.get("/health/details", key("app")).json(), {
            "status": "Healthy",
            "checks": {"renderer_records": {
                "status": "Healthy", "description": "The renderers are listed in configuration.",
            }},
        })

    def test_a_renderers_failures_do_not_make_the_gateway_unready(self):
        renderer = FakeRenderer()
        self.addCleanup(renderer.close)
        renderer.on["acme"] = problem(500, "RenderFailed")
        server = self.serve(gateway_env({"acme": renderer.url("acme")}, {"app": ["acme"]}))
        for _ in range(5):
            self.assertEqual(server.convert("<p>x", key("app")).status, 500)
        self.assertEqual(server.get("/health/ready").status, 200)


def provisioning_env(url, **settings):
    settings = {"Mode": "OnDemand", "Url": url, "ApiKey": "gateway.provisioning-secret", **settings}
    return {f"{GATEWAY}Provisioning__{name}": value for name, value in settings.items()}


class ProvisioningTests(Case):
    """Renderers created and deleted on demand, through a fake provisioning service."""

    cost = 8

    @classmethod
    def setUpClass(cls):
        cls.fake = FakeRenderer()  # also the provisioning service, under /tenants
        cls.addClassCleanup(cls.fake.close)
        cls.records = Records()
        cls.addClassCleanup(cls.records.close)
        root = cls.fake.url("").rstrip("/")
        cls.server = Server({
            **gateway_env(cls.records, {"app": ["my-", "listed"], "plain": ["your-"]}, [CONVERT, TENANTS],
                          Records__CacheDuration="00:10:00"),
            **provisioning_env(root),
            **{k: v for k, v in api_keys(("app", "app", [CONVERT, TENANTS]), ("plain", "plain", [CONVERT])).items()},
            "ReportsServer__Authentication__ApiKeys__1__Permissions__1": None,
        })
        cls.addClassCleanup(cls.server.stop)
        cls.records.server = cls.server

    def setUp(self):
        self.fake.requests.clear()
        self.fake.on.clear()
        self.fake.on["tenants"] = self.create

    def create(self, request, peer):
        name = request.path.split("/")[2]
        self.records.put(name, self.fake.url(name))
        return reply(201, {"tenantId": name, "created": True}, "application/json")

    def convert(self, name):
        return self.server.convert("<p>x", key("app") + tenant(name))

    def delete(self, name, caller="app"):
        return self.server.request("DELETE", f"/tenants/{name}", headers=key(caller))

    def calls(self):
        return [(r.method, r.path) for r in self.fake.to("tenants")]

    def test_the_first_conversion_creates_the_renderer(self):
        self.assert_converted(self.convert("my-first"))
        self.assertEqual(self.calls(), [("PUT", "/tenants/my-first/renderer")])
        call, = self.fake.to("tenants")
        self.assertEqual(call.header("x-reports-api-key"), "gateway.provisioning-secret")
        self.assertIsNone(call.header("traceparent"))
        self.assert_converted(self.convert("my-first"))
        self.assertEqual(len(self.calls()), 1)

    def test_conversions_at_once_share_the_creation(self):
        hold = threading.Event()

        def create(request, peer):
            hold.wait(20)
            return self.create(request, peer)

        self.fake.on["tenants"] = create
        connections = [self.start(self.server, "<p>x", key("app") + tenant("my-shared")) for _ in range(4)]
        self.fake.wait_for("tenants")
        time.sleep(0.3)
        hold.set()
        for connection in connections:
            self.assert_converted(connection.read_response())
        self.assertEqual(len(self.calls()), 1)

    def test_a_renderer_the_platform_lost_is_replaced_once(self):
        self.records.put("my-lost", self.fake.url("old"))
        self.fake.on["old"] = reply(404, {"error": "Not found"}, "application/json")
        self.assert_converted(self.convert("my-lost"))
        self.assertEqual(self.calls(), [("PUT", "/tenants/my-lost/renderer")])
        self.records.put("my-lost2", self.fake.url("old"))
        self.fake.on["tenants"] = reply(200, {"tenantId": "my-lost2", "created": False}, "application/json")
        self.assert_problem(self.convert("my-lost2"), 503, "BrowserUnavailable", UNAVAILABLE, DOWN, retry_after=5)
        self.assertEqual(len(self.calls()), 2)

    def test_a_listed_tenant_is_never_created(self):
        self.assert_problem(self.convert("listed"), 503, "BrowserUnavailable", UNAVAILABLE, NO_RENDERER, retry_after=5)
        self.assertEqual(self.calls(), [])

    def test_refused_creations(self):
        quota = ("The renderer quota of the tenant's prefix is full. Delete tenants that are no longer used, "
                 "or ask the operator to raise the quota.")
        failed = "The tenant's renderer could not be created."
        limited = "The provisioning service is at its rate limit. Retry later."
        for number, (answer, kind, detail, retry_after) in enumerate((
            (problem(403, "NotAllowed"), "BrowserUnavailable", DOWN, 5),
            (problem(409, "QuotaExceeded"), "BrowserUnavailable", quota, 5),
            (problem(409, "Disabled"), "BrowserUnavailable", "The tenant's renderer is not running.", 5),
            (problem(500, "Failed", "internal"), "BrowserUnavailable", failed, 5),
            (problem(418, "Other"), "BrowserUnavailable", failed, 5),
            (reply(200, "hello", "text/plain"), "BrowserUnavailable", failed, 5),
            (reply(200, {"tenantId": "my-another"}, "application/json"), "BrowserUnavailable", failed, 5),
            (reply(302, "", None, [("Location", self.fake.url("elsewhere"))]), "BrowserUnavailable", failed, 5),
            (reply(429, {"kind": "RateLimited"}, headers=[("Retry-After", "7")]), "Busy", limited, 7),
            (reply(429, {"kind": "RateLimited"}, headers=[("Retry-After", "600")]), "Busy", limited, 60),
            (reply(429, {"kind": "RateLimited"}, headers=[("Retry-After", "0")]), "Busy", limited, 1),
            (problem(429, "RateLimited"), "Busy", limited, 1),
        )):
            with self.subTest(answer.decode()):
                self.fake.on["tenants"] = answer
                title = BUSY if kind == "Busy" else UNAVAILABLE
                self.assert_problem(self.convert(f"my-no-{number}"), 503, kind, title, detail, retry_after=retry_after)
        self.assertEqual(self.fake.to("elsewhere"), [])

    def test_deleting_a_tenant(self):
        self.assert_converted(self.convert("my-leaving"))
        self.records.remove("my-leaving")
        self.fake.on["tenants"] = reply(204, "", None)
        response = self.delete("my-leaving")
        self.assertEqual((response.status, response.body), (204, b""))
        self.assertEqual(self.calls()[-1], ("DELETE", "/tenants/my-leaving/renderer"))
        # The record is forgotten: the next conversion creates a renderer again.
        self.fake.on["tenants"] = self.create
        self.assert_converted(self.convert("my-leaving"))
        self.assertEqual(self.calls()[-1], ("PUT", "/tenants/my-leaving/renderer"))

    def test_who_may_delete_what(self):
        self.assert_unauthorized(self.server.request("DELETE", "/tenants/my-x"), "ReportsApiKey")
        self.assert_forbidden(self.delete("your-x", caller="plain"))
        self.assert_forbidden(self.delete("listed"), (
            "The tenant is listed in the gateway's configuration, so the operator manages its renderer. "
            "Only tenants under the caller's tenant prefixes can be deleted."
        ))
        for name in ("your-x", "my-", "other"):
            with self.subTest(name):
                self.assert_forbidden(self.delete(name), "The tenant is not under one of the caller's tenant prefixes.")
        for name in ("UPPER", "a_b", "x" * 64, "-a"):
            with self.subTest(name):
                self.assert_problem(
                    self.delete(name), 400, "InvalidRequest", "The tenant ID is invalid.",
                    "A tenant ID is 1 to 63 lowercase letters, digits, and hyphens, starting with a letter or digit.",
                )
        response = self.server.get("/tenants/my-x", key("app"))
        self.assert_problem(response, 405, "InvalidRequest", "Method Not Allowed")
        self.assertEqual(self.calls(), [])

    def test_refused_deletions(self):
        title = "The tenant's renderer could not be deleted."
        for answer, status, kind, detail, retry_after in (
            (problem(409, "Disabled"), 409, "InvalidRequest", "The operator disabled the tenant's renderer. The operator must "
             "enable or delete it before the tenant can be deleted.", None),
            (problem(403, "NotAllowed"), 503, "BrowserUnavailable", DOWN, 5),
            (problem(500, "Failed"), 503, "BrowserUnavailable", title, 5),
            (reply(429, {"kind": "RateLimited"}, headers=[("Retry-After", "9")]), 503, "Busy",
             "The provisioning service is at its rate limit. Retry later.", 9),
        ):
            with self.subTest(answer.decode()):
                self.fake.on["tenants"] = answer
                self.assert_problem(self.delete("my-x"), status, kind, title, detail, retry_after=retry_after)

    def test_deletions_at_once_are_limited(self):
        hold = threading.Event()

        def answer(request, peer):
            hold.wait(20)
            return reply(204, "", None)

        self.fake.on["tenants"] = answer
        connections = []
        for name in ("my-a", "my-b"):
            connection = self.server.connect()
            self.addCleanup(connection.close)
            connection.send_request("DELETE", f"/tenants/{name}", key("app"))
            connections.append(connection)
        self.fake.wait_for("tenants", 2)
        self.assert_problem(
            self.delete("my-c"), 503, "Busy", "The tenant's renderer could not be deleted.",
            "The caller's in-flight deletion limit was reached. Retry later.", retry_after=1,
        )
        hold.set()
        for connection in connections:
            self.assertEqual(connection.read_response().status, 204)
