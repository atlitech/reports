"""Who may call what: API keys, access tokens, and the endpoints that need diagnostics."""

import base64
import concurrent.futures
import hashlib
import socket
import time

from .case import CONVERT, DIAGNOSTICS, KEY_HEADER, Case, api_keys, credential, key, only
from .issuer import Issuer
from .server import Server, Target, bind_address

HTML = "<!DOCTYPE html><p>x</p>"


class ApiKeyTests(Case):
    env = api_keys(
        ("app", "billing", [CONVERT]),
        ("next", "billing", [CONVERT]),
        ("ops", "operations", [DIAGNOSTICS]),
        ("both", "admin", [CONVERT, DIAGNOSTICS]),
        ("nothing", "nobody", []),
        ("expired", "billing", [CONVERT], {"ExpiresAt": "2020-01-01T00:00:00Z"}),
        ("future", "billing", [CONVERT], {"ExpiresAt": "2090-01-01T00:00:00Z"}),
        ("disabled", "billing", [CONVERT], {"Enabled": "false"}),
        ("shouting", "billing", ["REPORTS.CONVERT"]),
    )

    def assert_refused(self, headers):
        self.assert_unauthorized(self.server.convert(HTML, headers), "ReportsApiKey")

    def test_a_valid_key_converts(self):
        for identifier in ("app", "next", "both", "future"):
            with self.subTest(identifier):
                self.assert_converted(self.server.convert(HTML, key(identifier)))

    def test_a_missing_key(self):
        self.assert_refused([])

    def test_a_wrong_key(self):
        good = credential("app")
        for label, value in {
            "another secret": good[:-1] + ("0" if good[-1] != "0" else "1"),
            "an unknown ID": good.replace("app.", "other."),
            "another key's ID": good.replace("app.", "next."),
            "the ID in another case": good.replace("app.", "APP."),
            "no secret": "app.", "no ID": "." + good.split(".")[1], "no separator": good.replace(".", ""),
            "a short secret": "app." + "a" * 42, "empty": "", "too long": good + "0" * 1100,
            "more after it": good + "0", "the stored hash": "app." + base64.b64encode(
                hashlib.sha256(good.encode()).digest()).decode(),
        }.items():
            with self.subTest(label):
                self.assert_refused([(KEY_HEADER, value)])

    def test_an_expired_or_disabled_key(self):
        for identifier in ("expired", "disabled"):
            with self.subTest(identifier):
                self.assert_refused(key(identifier))

    def test_a_repeated_header(self):
        self.assert_refused(key("app") + key("app"))
        self.assert_refused(key("app") + key("next"))

    def test_only_the_documented_header_carries_the_key(self):
        for name, value in (
            ("Authorization", "Bearer " + credential("app")), ("Authorization", "ReportsApiKey " + credential("app")),
            ("Authorization", credential("app")), ("X-Api-Key", credential("app")),
        ):
            with self.subTest(f"{name}: {value.split()[0]}"):
                self.assert_refused([(name, value)])
        response = self.server.post({"html": HTML}, path=f"/convert?{KEY_HEADER}={credential('app')}")
        self.assert_unauthorized(response, "ReportsApiKey")
        self.assert_converted(self.server.convert(HTML, [(KEY_HEADER.lower(), credential("app"))]))

    def test_a_key_without_the_permission(self):
        for identifier in ("ops", "nothing", "shouting"):
            with self.subTest(identifier):
                self.assert_forbidden(self.server.convert(HTML, key(identifier)))

    def test_diagnostics_need_their_own_permission(self):
        for path in ("/health/details", "/openapi/v1.json"):
            with self.subTest(path):
                self.assert_unauthorized(self.server.get(path), "ReportsApiKey")
                self.assert_forbidden(self.server.get(path, key("app")))
                self.assertEqual(self.server.get(path, key("ops")).status, 200)
                self.assertEqual(self.server.get(path, key("both")).status, 200)

    def test_the_probes_are_anonymous_and_say_only_the_status(self):
        for path in ("/health/live", "/health/ready"):
            for headers in ([], key("ops"), [(KEY_HEADER, "wrong")]):
                with self.subTest(path, headers=len(headers)):
                    response = self.server.get(path, headers)
                    self.assertEqual((response.status, response.json()), (200, {"status": "Healthy"}))

    def test_credentials_are_checked_before_the_body(self):
        for body in ("not json", "{}", '{"html":" "}'):
            with self.subTest(body):
                self.assert_unauthorized(self.server.post(body), "ReportsApiKey")
                self.assert_forbidden(self.server.post(body, key("ops")))
        # A body that never arrives does not delay the answer.
        with self.server.connect(timeout=20) as connection:
            connection.send_head("POST", "/convert", [("Content-Type", "application/json"), ("Content-Length", "50")])
            self.assert_unauthorized(connection.read_response(), "ReportsApiKey")

    def test_routing_comes_before_credentials(self):
        self.assertEqual(self.server.get("/nowhere").status, 404)
        self.assertEqual(self.server.get("/convert").status, 405)
        self.assertEqual(self.server.post("{}", content_type="text/plain").status, 415)

    def test_secrets_stay_out_of_the_log(self):
        self.server.convert(HTML, key("app"))
        self.server.convert(HTML, [(KEY_HEADER, credential("unknown"))])
        self.server.convert("<p>document-canary</p>", key("app"))
        log = self.server.logs()
        for secret in (credential("app").split(".")[1], credential("unknown").split(".")[1], "document-canary"):
            self.assertNotIn(secret, log)


class AnonymousTests(Case):
    env = {}

    def test_mode_none_opens_every_endpoint(self):
        self.assert_converted(self.server.convert(HTML))
        self.assert_converted(self.server.convert(HTML, [(KEY_HEADER, "ignored"), ("Authorization", "Bearer x")]))
        for path in ("/health/details", "/openapi/v1.json"):
            self.assertEqual(self.server.get(path).status, 200)


class JwtTests(Case):
    cost = 9

    @classmethod
    def setUpClass(cls):
        cls.issuer = Issuer()
        cls.addClassCleanup(cls.issuer.close)
        settings = {
            "ReportsServer__Callers__0__CallerId": "small", "ReportsServer__Callers__0__Limits__MaxRequestBodyBytes": 40,
        }
        cls.server = Server({**cls.issuer.env(), **settings}, mounts=cls.issuer.mounts())
        cls.addClassCleanup(cls.server.stop)

    def send(self, token, scheme="Bearer"):
        return self.server.convert(HTML, [("Authorization", f"{scheme} {token}")])

    def assert_refused(self, response):
        self.assert_unauthorized(response, "Bearer")

    def test_a_valid_token_converts(self):
        self.assert_converted(self.send(self.issuer.token()))
        self.assert_converted(self.send(self.issuer.token(), scheme="bearer"))
        self.assert_converted(self.send(self.issuer.token(key=self.issuer.second_key)))
        self.assert_converted(self.send(self.issuer.token(roles="reports.convert")))
        self.assert_converted(self.send(self.issuer.token(roles=["a", "reports.convert"])))
        self.assert_converted(self.send(self.issuer.token(aud=["other", Issuer.AUDIENCE])))

    def test_no_token(self):
        self.assert_refused(self.server.convert(HTML))
        self.assert_refused(self.server.convert(HTML, key("app")))
        for value in ("Bearer", "Bearer ", "Bearer nonsense", "Bearer a.b.c", "Basic YTpi"):
            with self.subTest(value):
                self.assert_refused(self.server.convert(HTML, [("Authorization", value)]))

    def test_the_lifetime_with_thirty_seconds_of_tolerance(self):
        now = self.issuer.claims()["iat"] + 5
        for label, claims, accepted in (
            ("just expired", {"exp": now - 10}, True), ("expired", {"exp": now - 60}, False),
            ("almost valid", {"nbf": now + 15}, True), ("not valid yet", {"nbf": now + 90}, False),
            ("no expiry", {"exp": None}, False),
        ):
            with self.subTest(label):
                response = self.send(self.issuer.token(**{"nbf": now - 900, "iat": now - 900, **claims}))
                (self.assert_converted if accepted else self.assert_refused)(response)

    def test_the_wrong_audience_or_issuer(self):
        for claims in (
            {"aud": "other"}, {"aud": Issuer.AUDIENCE + "/"}, {"aud": Issuer.AUDIENCE.upper()}, {"aud": None},
            {"iss": "https://other.example"}, {"iss": self.issuer.url + "/"}, {"iss": None},
        ):
            with self.subTest(claims):
                self.assert_refused(self.send(self.issuer.token(**claims)))

    def test_a_signature_that_does_not_hold(self):
        issuer = self.issuer
        head, claims, signature = issuer.token().split(".")
        other = issuer.token(sub="intruder").split(".")[1]
        for label, token in {
            "a key the issuer does not publish": issuer.token(key=issuer.foreign_key),
            "that key under a published ID": issuer.token(key=issuer.foreign_key, header={"kid": issuer.key.id}),
            "changed claims": f"{head}.{other}.{signature}",
            "a changed signature": f"{head}.{claims}.{'A' * 8}{signature[8:]}",
            "no signature": f"{head}.{claims}.",
            "the algorithm none": issuer.unsigned_token(),
            "HMAC with the public key": issuer.token_signed_with_the_public_key(),
        }.items():
            with self.subTest(label):
                self.assert_refused(self.send(token))

    def test_a_token_needs_one_usable_caller(self):
        for subject in (None, "", " ", "x" * 257, ["a", "b"], "line\nbreak"):
            with self.subTest(repr(subject)[:20]):
                self.assert_refused(self.send(self.issuer.token(sub=subject)))
        self.assert_converted(self.send(self.issuer.token(sub="x" * 256)))

    def test_a_token_without_the_permission(self):
        for claims in (
            {"roles": None}, {"roles": []}, {"roles": ["other"]}, {"roles": ["Reports.Convert"]},
            {"roles": ["other reports.convert"]}, {"roles": ["reports.diagnostics"]},
            {"roles": [], "scope": "reports.convert"},
            {"roles": [], "atli.reports.permission": "reports.convert"},
            {"roles": [], "ATLI.REPORTS.PERMISSION": "reports.convert"},
        ):
            with self.subTest(claims):
                self.assert_forbidden(self.send(self.issuer.token(**claims)))

    def test_diagnostics_need_their_own_role(self):
        operator = [("Authorization", "Bearer " + self.issuer.token(roles=["reports.diagnostics"]))]
        application = [("Authorization", "Bearer " + self.issuer.token())]
        for path in ("/health/details", "/openapi/v1.json"):
            with self.subTest(path):
                self.assertEqual(self.server.get(path, operator).status, 200)
                self.assert_forbidden(self.server.get(path, application))
                self.assert_unauthorized(self.server.get(path), "Bearer")

    def test_limits_follow_the_caller_claim(self):
        self.assertEqual(self.send(self.issuer.token(sub="small")).status, 200)
        response = self.server.convert(HTML * 3, [("Authorization", "Bearer " + self.issuer.token(sub="small"))])
        self.assertEqual(response.status, 413)
        # A header cannot select the caller.
        response = self.server.convert(HTML * 3, [
            ("Authorization", "Bearer " + self.issuer.token()), ("X-Caller-Id", "small"), ("X-Reports-Tenant", "small"),
        ])
        self.assertEqual(response.status, 200)


class JwtSettingsTests(Case):
    def test_claims_and_permission_can_be_configured(self):
        issuer = Issuer()
        self.addCleanup(issuer.close)
        prefix = "ReportsServer__Authentication__Jwt__"
        server = self.serve({
            **issuer.env(), prefix + "PermissionClaimType": "scope", prefix + "RequiredPermission": "pdf.write",
            prefix + "CallerIdClaimType": "client_id",
        }, mounts=issuer.mounts())

        def send(**claims):
            return server.convert(HTML, [("Authorization", "Bearer " + issuer.token(**claims))])

        self.assert_converted(send(client_id="c", scope="openid pdf.write"))
        self.assert_converted(send(client_id="c", scope="pdf.write", sub=None))
        self.assert_forbidden(send(client_id="c", scope="openid"))
        self.assert_forbidden(send(client_id="c", scope="reports.convert"))
        self.assert_forbidden(send(client_id="c", roles=["pdf.write"]))
        self.assert_unauthorized(send(scope="pdf.write"), "Bearer")

    def test_an_issuer_that_cannot_be_reached_admits_nobody(self):
        issuer = Issuer()
        token, env = issuer.token(), issuer.env()
        issuer._server.shutdown()
        issuer._server.server_close()
        self.addCleanup(issuer.close)
        server = self.serve(env, mounts=issuer.mounts())
        response = server.convert(HTML, [("Authorization", f"Bearer {token}")])
        self.assert_unauthorized(response, "Bearer")
        self.assertEqual(server.get("/health/ready").status, 200)


@only("rust", because="On the .NET server each request waits 60 s longer than the last: NOTES.md, a silent identity provider.")
class SilentIssuerTests(Case):
    """An identity provider that accepts connections and never says a word."""

    cost = 14

    def ask(self, count, **settings):
        """Sends as many requests at once; their status codes, and their durations in seconds."""
        issuer = Issuer()
        self.addCleanup(issuer.close)
        with socket.create_server((bind_address(), 0), backlog=128) as silent:
            authority = f"https://{Target.host()}:{silent.getsockname()[1]}"
            server = self.serve(
                {**issuer.env(), "ReportsServer__Authentication__Jwt__Authority": authority, **settings}, mounts=issuer.mounts())
            headers = [("Authorization", f"Bearer {issuer.token(iss=authority)}")]

            def send(_):
                started = time.monotonic()
                try:
                    status = server.post({"html": HTML}, headers, timeout=40).status
                except TimeoutError:
                    status = "no answer"
                return status, time.monotonic() - started

            with concurrent.futures.ThreadPoolExecutor(count) as pool:
                answers = list(pool.map(send, range(count)))
            self.assertEqual(server.get("/health/ready").status, 200)
        return {status for status, _ in answers}, sorted(seconds for _, seconds in answers)

    def test_requests_at_once_wait_for_one_answer_only(self):
        statuses, durations = self.ask(40)
        self.assertEqual(statuses, {401})
        # Whatever the limit of a request to the provider is, nobody waits for a second one.
        self.assertLess(durations[-1], 35)
        self.assertLess(durations[-1] - durations[0], max(3, durations[0] / 2), durations)

    def test_the_deadline_covers_the_wait(self):
        statuses, durations = self.ask(4, ReportsServer__Limits__RequestTimeout="00:00:03")
        self.assertLessEqual(statuses, {401, 504})
        self.assertLess(durations[-1], 3 + 4)
