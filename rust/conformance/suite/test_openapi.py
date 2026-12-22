"""The OpenAPI document, against documents recorded from the .NET server with run.py --record."""

import json
import pathlib

from .case import CONVERT, DIAGNOSTICS, Case, api_keys, key
from .issuer import Issuer
from .server import Target
from .test_gateway import Records, gateway_env, provisioning_env

GOLDEN = pathlib.Path(__file__).resolve().parents[1] / "golden"


class OpenApiTests(Case):
    def check(self, name, env, headers=(), mounts=()):
        server = self.serve(env, mounts=mounts, ready=False)
        response = server.get("/openapi/v1.json", headers)
        self.assertEqual((response.status, response.media_type), (200, "application/json"), response)
        document = response.json()
        # What varies: the release, and the address the caller used.
        self.assertRegex(document["info"].pop("version"), r"\A\d+\.\d+\.\d+(-[\w.]+)?\Z")
        self.assertEqual(document.pop("servers"), [{"url": "http://%s:%d" % server.address}])
        path = GOLDEN / f"openapi-{name}.json"
        if Target.record:
            path.write_text(json.dumps(document, indent=1, ensure_ascii=False) + "\n")
        self.compare(json.loads(path.read_text()), document, "$")

    def compare(self, golden, actual, path):
        """Reports each difference by its place, instead of one long diff."""
        if isinstance(golden, dict) and isinstance(actual, dict):
            for name in sorted(golden.keys() | actual.keys()):
                with self.subTest(path=f"{path}.{name}"):
                    self.assertIn(name, actual, "missing")
                    self.assertIn(name, golden, "not in the golden document")
                if name in golden and name in actual:
                    self.compare(golden[name], actual[name], f"{path}.{name}")
        elif isinstance(golden, list) and path.endswith((".required", ".type")) and isinstance(actual, list):
            with self.subTest(path=path):
                self.assertEqual(sorted(golden), sorted(actual))  # sets, by their meaning
        elif isinstance(golden, list) and isinstance(actual, list) and len(golden) == len(actual):
            for index, pair in enumerate(zip(golden, actual)):
                self.compare(*pair, f"{path}[{index}]")
        else:
            with self.subTest(path=path):
                self.assertEqual(golden, actual)

    def test_without_authentication(self):
        self.check("anonymous", {})

    def test_with_api_keys(self):
        self.check("api-key", api_keys(("a", "a", [CONVERT, DIAGNOSTICS])), key("a"))

    def test_with_access_tokens(self):
        issuer = Issuer()
        self.addCleanup(issuer.close)
        token = issuer.token(roles=[DIAGNOSTICS])
        self.check("jwt", issuer.env(), [("Authorization", f"Bearer {token}")], issuer.mounts())

    def test_of_a_gateway(self):
        env = gateway_env({"acme": "http://renderer.test"}, {"app": ["acme"]}, permissions=[CONVERT, DIAGNOSTICS])
        self.check("gateway", env, key("app"))

    def test_of_a_gateway_that_provisions(self):
        records = Records()
        self.addCleanup(records.close)
        env = gateway_env(records, {"app": ["my-"]}, permissions=[CONVERT, DIAGNOSTICS])
        self.check("provisioning", {**env, **provisioning_env("http://provisioner.test")}, key("app"))

    def test_the_address_is_the_one_the_caller_used(self):
        server = self.serve({})
        document = server.get("/openapi/v1.json", [("Host", "reports.example:9000")]).json()
        self.assertEqual(document["servers"], [{"url": "http://reports.example:9000"}])
