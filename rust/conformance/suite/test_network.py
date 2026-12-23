"""The network policy: what a document may load, and what really leaves the server.

The assets are served from a container at a public-looking address on a network of the suite's own,
since the policy refuses private addresses. Its log says what reached it, so a test also notices a
request that was sent although the conversion was refused.
"""

import pathlib
import unittest

from . import pdf
from .case import DENIED, Case, deviates, either, only
from .server import LABEL, RUN, Server, Target, docker, wait_for

SCRIPT = pathlib.Path(__file__).with_name("assets.pl")
ASSETS = "http://assets.test"
GREEN, BLUE = (0, 1, 0), (0, 0, 1)
REFUSED = "The document requested an external resource or navigation denied by the rendering network policy."


class Assets:
    """The web server for assets, shared by the classes of this module that run at a time."""

    count = 0

    def __init__(self):
        Assets.count += 1
        self.name = f"{RUN}-assets-{Assets.count}"
        # Taken from a block that is routed nowhere here; another run may hold some of it.
        for third in range(10, 250):
            subnet = f"11.99.{third}"
            try:
                docker("network", "create", "--label", f"{LABEL}={RUN}", "--subnet", f"{subnet}.0/24", self.name)
                break
            except RuntimeError as error:
                if "overlap" not in str(error).lower() and "no more" not in str(error).lower():
                    raise
        else:
            raise RuntimeError("no free subnet")
        self.address = f"{subnet}.80"
        docker(
            "run", "--detach", "--name", self.name, "--label", f"{LABEL}={RUN}", "--network", self.name,
            "--ip", self.address, "--user", "0", "--entrypoint", "perl",
            "--mount", f"type=bind,source={SCRIPT},target=/assets.pl,readonly", Target.image, "/assets.pl",
        )
        wait_for(lambda: self._log() == ["listening"], message="the asset server")
        self._seen = 1

    def _log(self):
        return docker("logs", self.name).splitlines()

    def _fresh(self):
        lines = self._log()
        fresh, self._seen = lines[self._seen:], len(lines)
        return fresh

    def requests(self):
        """The requests since the last call, as (method and target, headers)."""
        return [
            (" ".join(line.split(" ", 2)[:2]), line.split(" ", 2)[2]) for line in self._fresh() if line != "connection"
        ]

    def traffic(self):
        """Every trace of a client since the last call, down to connections that carried no request."""
        return self._fresh()

    def server(self, env):
        hosts = {"assets.test": self.address, "other.test": self.address}
        return Server(env, network=self.name, hosts=hosts)

    def close(self):
        docker("rm", "--force", self.name, check=False)
        docker("network", "rm", self.name, check=False)


@unittest.skipUnless(Target.in_docker(), "needs containers on a network of their own")
class NetworkCase(Case):
    env = None
    settings = {}

    @classmethod
    def setUpClass(cls):
        cls.assets = Assets()
        cls.addClassCleanup(cls.assets.close)
        cls.server = cls.assets.server(cls.settings)
        cls.addClassCleanup(cls.server.stop)

    def setUp(self):
        self.assets.requests()

    def reached(self):
        return [target for target, _ in self.assets.requests()]

    def assert_denied(self, html, reached=(), **options):
        response = self.server.convert(html, **options)
        # What reached the listener first: an answer must not hide a leak.
        self.assertEqual(self.reached(), list(reached))
        self.assert_problem(response, 422, "PolicyDenied", DENIED, REFUSED)

    def script(self, code, milliseconds=800):
        """A document that runs `code`, and signals long after its requests would have been sent."""
        return f"<!DOCTYPE html><title>original</title><body><script>{code};setTimeout(() => done(), {milliseconds})</script>"


# Ways out of a document that no policy but Unrestricted allows, wherever they lead.
ESCAPES = {
    "a frame": f'<iframe src="{ASSETS}/next"></iframe>',
    "a navigation": f'<script>location = "{ASSETS}/next"</script>',
    "a refresh": f'<meta http-equiv="refresh" content="0;url={ASSETS}/next">',
    "a form": f'<form action="{ASSETS}/next"></form><script>document.forms[0].submit()</script>',
}
# Nothing in the document waits for these, so .NET might print it before they are noticed.
SCRIPTED_ESCAPES = {
    "a POST": f'fetch("{ASSETS}/data.json", {{method: "POST"}})',
    "a web socket": 'new WebSocket("ws://assets.test/socket")',
    "a popup": f'window.open("{ASSETS}/next")',
    "a beacon": f'navigator.sendBeacon("{ASSETS}/beacon", "x")',
}
# These fail quietly: the document is printed without them.
SILENT = {
    "a local file": 'location = "file:///etc/passwd"',
    "a frame with a local file": 'const f = document.createElement("iframe"); f.src = "file:///etc/passwd"; document.body.append(f)',
    "a connection ahead of need": f'const l = document.createElement("link"); l.rel = "preconnect"; l.href = "{ASSETS}"; document.head.append(l)',
    "a web socket in a worker": 'const w = new Worker(URL.createObjectURL(new Blob(["new WebSocket(\'ws://assets.test/socket\')"])))',
    "WebRTC": 'const p = new RTCPeerConnection({iceServers: [{urls: "stun:assets.test:80"}]}); p.createDataChannel("x");'
              " p.createOffer().then(o => p.setLocalDescription(o))",
}


class DisabledTests(NetworkCase):
    """The default."""

    def test_external_resources_are_refused_and_never_requested(self):
        for label, html in {
            "an image": f'<img src="{ASSETS}/image.svg">',
            "a style sheet": f'<link rel="stylesheet" href="{ASSETS}/style.css">',
            "a script": f'<script src="{ASSETS}/script.js"></script>',
            "a font": f'<style>@font-face{{font-family:f;src:url({ASSETS}/font)}}p{{font-family:f}}</style><p>x',
            "a background": f'<style>body{{background:url({ASSETS}/image.svg)}}</style>',
            "an address": f'<img src="http://{self.assets.address}/image.svg">',
            "a loopback address": '<img src="http://127.0.0.1:8080/health/live">',
            **ESCAPES,
        }.items():
            with self.subTest(label):
                self.assert_denied("<!DOCTYPE html>" + html)

    def test_channels_outside_the_page_are_refused(self):
        worker = f"new Worker(URL.createObjectURL(new Blob(['fetch(\"{ASSETS}/data.json\")'])))"
        fetch = f'fetch("{ASSETS}/data.json")'
        for label, code in {**SCRIPTED_ESCAPES, "a fetch": fetch, "a worker": worker}.items():
            with self.subTest(label):
                self.assert_denied(self.script(code), waitForSignal="done")

    def test_what_the_browser_refuses_by_itself(self):
        for label, code in SILENT.items():
            with self.subTest(label):
                document = self.server.pdf(self.script(code), waitForSignal="done")
                self.assertEqual((document.title, document.text), ("original", ""))
                self.assertEqual(self.reached(), [])

    @only("rust", because="With .NET, Chrome announces a peer connection's addresses to the local network (mDNS).")
    def test_a_peer_connection_sends_no_multicast(self):
        def sent():
            names, values = (line.split() for line in self.server.shell("grep ^IpExt: /proc/net/netstat").splitlines())
            return int(dict(zip(names, values))["OutMcastPkts"])

        before = sent()
        self.server.pdf(self.script("const p = new RTCPeerConnection(); p.createDataChannel('x');"
                                    " p.createOffer().then(o => p.setLocalDescription(o))"), waitForSignal="done")
        self.assertEqual(sent(), before)

    def test_inline_resources_work(self):
        svg = "%3Csvg xmlns='http://www.w3.org/2000/svg' width='96' height='96'%3E%3Crect width='96' height='96' fill='blue'/%3E%3C/svg%3E"
        html = (
            f'<!DOCTYPE html><title>x</title><link rel="stylesheet" href="data:text/css,body{{background:%230f0}}">'
            f'<img src="data:image/svg+xml,{svg}"><iframe src="data:text/html,framed"></iframe><script>'
            "fetch(URL.createObjectURL(new Blob(['blob']))).then(r => r.text()).then(t => fetch('data:,data')"
            ".then(r => r.text()).then(d => { document.title = t + ' ' + d; done(); }))</script>"
        )
        document = self.server.pdf(html, waitForSignal="done")
        self.assertEqual((document.title, document.text), ("blob data", "framed"))
        colors = [color for color, _ in document.pages[0].fills]
        self.assertIn(GREEN, colors)
        self.assertIn(BLUE, colors)

    def test_a_request_cannot_change_the_policy(self):
        body = {"html": f'<img src="{ASSETS}/image.svg">', "options": {"network": {"mode": "Unrestricted"}},
                "network": "Unrestricted"}
        self.assertEqual(self.server.post(body).status, 422)
        self.assertEqual(self.reached(), [])


class AllowListTests(NetworkCase):
    settings = {
        "ReportsEngine__Network__Mode": "AllowList", "ReportsEngine__Network__AllowedOrigins__0": ASSETS,
    }

    def test_the_listed_origin_is_fetched(self):
        document = self.server.pdf(
            f'<!DOCTYPE html><link rel="stylesheet" href="{ASSETS}/style.css"><img src="{ASSETS}/image.svg">'
            f'<script src="{ASSETS}/script.js"></script>'
        )
        self.assertEqual(document.title, "script ran")
        colors = [color for color, _ in document.pages[0].fills]
        self.assertIn(GREEN, colors)
        self.assertIn(BLUE, colors)
        self.assertEqual(sorted(self.reached()), ["GET /image.svg", "GET /script.js", "GET /style.css"])

    def test_what_takes_longer_than_chromium_waits_is_waited_for(self):
        images = f'<img src="{ASSETS}/late.svg">'
        for label, html in {
            "an image": images,
            "an image in a frame": f"<iframe srcdoc='{images}'></iframe>",
            "a style that a script sets late": f"<p id=p>x</p><script>onload = () => p.style.content = 'url({ASSETS}/late.svg)'</script>",
            # Nothing asks for it before the print does.
            "a picture only for print": f"<style>@media print{{p::before{{content:url({ASSETS}/late.svg)}}}}</style><p>x",
        }.items():
            with self.subTest(label):
                document = self.server.pdf("<!DOCTYPE html>" + html)
                colors = [color for color, _ in document.pages[0].fills]
                either(rust=self.assertIn, dotnet=self.assertNotIn, because="What is missing from a PDF, nobody is told.")(BLUE, colors)
                self.assertEqual(self.reached(), ["GET /late.svg"])

    @only("rust", because="The .NET server refuses the document, although it got nothing it may not have.")
    def test_an_asset_that_the_page_no_longer_wants_is_no_violation(self):
        late, stay = f"{ASSETS}/late.svg", 'setTimeout(() => document.title = "stayed", 3500)'
        documents = {
            "another picture": f"<img id=i src={late}><script>setTimeout(() => i.src = '{ASSETS}/image.svg', 300); {stay}</script>",
            "a picture removed": f"<img id=i src={late}><script>setTimeout(() => i.remove(), 300); {stay}</script>",
            "a frame removed": f"<iframe id=f srcdoc='<img src={late}>'></iframe><script>setTimeout(() => f.remove(), 300); {stay}</script>",
            "a request aborted": f"<script>const c = new AbortController; fetch('{late}', {{signal: c.signal}}).catch(() => 0);"
                                 f" setTimeout(() => c.abort(), 300); {stay}</script>",
        }
        # The signal keeps the page until the asset has arrived and nobody takes it.
        signals = {label: (f"<!DOCTYPE html><title>x</title><body>{html}<script>setTimeout(() => done(), 4000)</script>",
                           {"waitForSignal": "done"}) for label, html in documents.items()}
        for label, response in self.convert_all(signals).items():
            with self.subTest(label):
                self.assert_converted(response)
                self.assertEqual(pdf.Pdf(response.body).title, "stayed")

    def test_scripts_may_read_what_is_fetched(self):
        html = (
            f'<!DOCTYPE html><title>x</title><script>fetch("{ASSETS}/data.json").then(r => r.json())'
            ".then(j => { document.title = j.value; done(); })</script>"
        )
        self.assertEqual(self.server.pdf(html, waitForSignal="done").title, "fetched")

    def test_the_request_names_neither_browser_nor_document(self):
        self.server.pdf(f'<!DOCTYPE html><img src="{ASSETS}/image.svg?a=1">')
        self.server.pdf(f'<!DOCTYPE html><img src="{ASSETS}/image.svg?a=2">')
        requests = self.assets.requests()
        self.assertEqual([target for target, _ in requests], ["GET /image.svg?a=1", "GET /image.svg?a=2"])
        for _, headers in requests:
            names = {pair.split("=")[0].lower() for pair in headers.split(";") if "=" in pair}
            self.assertEqual(names - {"host", "accept-encoding"}, set(), headers)

    def test_every_other_origin_is_refused(self):
        for label, url in {
            "another host": "http://other.test/image.svg", "another port": f"{ASSETS}:8080/image.svg",
            "another scheme": "https://assets.test/image.svg", "a subdomain": "http://a.assets.test/image.svg",
            "the address itself": f"http://{self.assets.address}/image.svg",
        }.items():
            with self.subTest(label):
                self.assert_denied(f'<!DOCTYPE html><img src="{url}">')
        # Chromium drops this one itself, without asking.
        self.server.pdf('<!DOCTYPE html><img src="http://user:pass@assets.test/image.svg">')
        self.assertEqual(self.reached(), [])

    def test_only_assets_not_documents(self):
        for label, html in ESCAPES.items():
            with self.subTest(label):
                self.assert_denied("<!DOCTYPE html>" + html)
        for label, code in SCRIPTED_ESCAPES.items():
            with self.subTest(label):
                self.assert_denied(self.script(code), waitForSignal="done")

    @deviates("workers under AllowList")
    def test_a_worker_reaches_the_listed_origin(self):
        code = (
            f"const w = new Worker(URL.createObjectURL(new Blob(['fetch(\"{ASSETS}/data.json\")"
            ".then(r => r.text()).then(postMessage)'])));"
            "w.onmessage = e => { document.title = JSON.parse(e.data).value }"
        )
        self.assertEqual(self.server.pdf(self.script(code), waitForSignal="done").title, "fetched")
        self.assertEqual(self.reached(), ["GET /data.json"])

    def test_redirects_are_authorized_again(self):
        document = self.server.pdf(f'<!DOCTYPE html><img src="{ASSETS}/to-image">')
        self.assertIn(BLUE, [color for color, _ in document.pages[0].fills])
        self.assertEqual(self.reached(), ["GET /to-image", "GET /image.svg"])
        self.assert_denied(f'<img src="{ASSETS}/to-elsewhere">', ["GET /to-elsewhere"])
        # Five redirects are followed, so the sixth request is the last.
        self.assert_denied(f'<img src="{ASSETS}/loop">', ["GET /loop"] * 6)

    def test_an_asset_that_fails_fails_the_document(self):
        self.assert_denied(f'<img src="{ASSETS}/missing">', ["GET /missing"])


class PrivateAddressTests(NetworkCase):
    """A listed origin is still refused when its name leads to a private address."""

    settings = {"ReportsEngine__Network__Mode": "AllowList", **{
        f"ReportsEngine__Network__AllowedOrigins__{n}": origin for n, origin in enumerate((
            "http://127.0.0.1:8080", "http://localhost:8080", "http://[::1]:8080", "http://169.254.169.254",
            "http://10.0.0.1", "http://192.168.0.1", "http://172.16.0.1", "http://100.64.0.1", "http://0.0.0.0:8080",
        ))
    }}

    def test_private_addresses_are_refused(self):
        for index in range(9):
            origin = self.settings[f"ReportsEngine__Network__AllowedOrigins__{index}"]
            with self.subTest(origin):
                self.assert_denied(f'<!DOCTYPE html><img src="{origin}/health/live">')


class NetworkLimitTests(NetworkCase):
    settings = {
        **AllowListTests.settings, "ReportsEngine__Network__MaxRequests": 3,
        "ReportsEngine__Network__MaxResponseBytes": 1000, "ReportsEngine__Network__MaxTotalResponseBytes": 1500,
        "ReportsEngine__Network__RequestTimeout": "00:00:02",
    }

    def fetch(self, *paths):
        """Fetches the paths one after another, then signals."""
        steps = "".join(f'await fetch("{ASSETS}{path}");' for path in paths)
        html = f"<!DOCTYPE html><title>x</title><script>(async () => {{{steps} document.title = 'all'; done(); }})()</script>"
        return self.server.convert(html, waitForSignal="done", waitTimeoutSeconds=15)

    def assert_limited(self, response, reached):
        self.assertEqual(self.reached(), reached)
        self.assert_problem(response, 422, "PolicyDenied", DENIED, REFUSED)

    def test_the_size_of_one_response(self):
        self.assert_converted(self.fetch("/1000"))
        self.reached()
        self.assert_limited(self.fetch("/1001"), ["GET /1001"])

    def test_the_size_of_all_responses(self):
        self.assert_limited(self.fetch("/1000", "/1000"), ["GET /1000", "GET /1000"])
        self.assert_converted(self.fetch("/1000"))  # counted anew for each conversion

    def test_the_number_of_requests(self):
        self.assert_converted(self.fetch(*["/data.json"] * 3))
        self.reached()
        self.assert_limited(self.fetch(*["/data.json"] * 4), ["GET /data.json"] * 3)
        # Each redirect counts.
        self.assert_limited(self.fetch("/data.json", "/to-image", "/data.json"),
                            ["GET /data.json", "GET /to-image", "GET /image.svg"])

    def test_the_duration_of_a_request(self):
        self.assert_limited(self.fetch("/hang"), ["GET /hang"])


class UnrestrictedTests(NetworkCase):
    """Shows that the assets are within reach, so that the refusals above mean something."""

    settings = {"ReportsEngine__Network__Mode": "Unrestricted"}

    def test_everything_is_reachable(self):
        for html, target in (
            (f'<!DOCTYPE html><img src="{ASSETS}/image.svg">', "GET /image.svg"),
            (f'<!DOCTYPE html><img src="http://{self.assets.address}/image.svg">', "GET /image.svg"),
            ('<!DOCTYPE html><img src="http://other.test/image.svg">', "GET /image.svg"),
        ):
            with self.subTest(html):
                document = self.server.pdf(html)
                self.assertIn(BLUE, [color for color, _ in document.pages[0].fills])
                self.assertEqual(self.reached(), [target])

    def test_a_web_socket(self):
        document = self.server.pdf(self.script(SCRIPTED_ESCAPES["a web socket"]), waitForSignal="done")
        self.assertEqual(document.title, "original")
        self.assertEqual(self.reached(), ["GET /socket"])

    def test_navigation(self):
        document = self.server.pdf(f'<script>location = "{ASSETS}/next"</script>', waitForSignal="done")
        self.assertEqual(document.title, "next")
        self.assertEqual(self.reached(), ["GET /next"])

    def test_a_missing_asset_is_left_out(self):
        self.assert_converted(self.server.convert(f'<!DOCTYPE html><img src="{ASSETS}/missing">'))
