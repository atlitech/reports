"""Configuration the server must refuse at startup, naming the setting, rather than run with."""

import concurrent.futures

from .case import CONVERT, Case, api_keys, only
from .server import StartAttempts

AUTH = "ReportsServer__Authentication__"
GATEWAY = "ReportsServer__Gateway__"


class StartupCase(Case):
    cost = 6

    @classmethod
    def setUpClass(cls):
        cls.attempts = StartAttempts()
        cls.addClassCleanup(cls.attempts.close)

    def assert_refused(self, cases):
        """Every configuration ends the process with an error whose text has each expected part."""
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            starts = {label: pool.submit(self.attempts.run, env) for label, (env, _) in cases.items()}
        for label, (_, expected) in cases.items():
            with self.subTest(label):
                code, output = starts[label].result()
                self.assertNotEqual(code, 0)
                for text in expected:
                    self.assertIn(text, output)


class ServerSettingsTests(StartupCase):
    def test_authentication_must_be_chosen(self):
        jwt = {
            AUTH + "Mode": "JwtBearer", AUTH + "Jwt__Authority": "https://issuer.example", AUTH + "Jwt__Audience": "a",
        }
        one = api_keys(("a", "caller", [CONVERT]))
        mode = "Configure ReportsServer:Authentication:Mode as ApiKey or JwtBearer."
        keys = "API keys require unique URL-safe identifiers, a caller identity, and valid permissions."
        tokens = "JwtBearer authentication requires an HTTPS Authority, an Audience, and valid caller/permission claim settings."
        tenants = "ReportsServer:Authentication:Jwt:TenantsPermission must differ from Jwt:RequiredPermission and from reports.diagnostics."
        first = AUTH + "ApiKeys__0__"
        self.assert_refused({
            "no mode": ({AUTH + "Mode": None}, [mode]),
            "no mode in development": ({AUTH + "Mode": None, "ASPNETCORE_ENVIRONMENT": "Development"}, [mode]),
            "an unknown mode": ({AUTH + "Mode": "Basic"}, [mode]),
            "a mode in another case": ({AUTH + "Mode": "none"}, [mode]),
            "no keys": ({AUTH + "Mode": "ApiKey"}, ["ApiKey authentication requires at least one configured key."]),
            "a key without an ID": ({**one, first + "Id": ""}, [keys]),
            "an ID with other characters": ({**one, first + "Id": "a.b"}, [keys]),
            "a key without a caller": ({**one, first + "CallerId": " "}, [keys]),
            "a repeated ID": (api_keys(("a", "x", [CONVERT]), ("a", "y", [CONVERT])), [keys]),
            "a hash that is no SHA-256": ({**one, first + "Hash": "YWJj"},
                                          ["Every API key Hash must be a base64-encoded SHA-256 verifier."]),
            "an authority without TLS": ({**jwt, AUTH + "Jwt__Authority": "http://issuer.example"}, [tokens]),
            "no audience": ({**jwt, AUTH + "Jwt__Audience": ""}, [tokens]),
            "a reserved claim": ({**jwt, AUTH + "Jwt__CallerIdClaimType": "atli.reports.caller"}, [tokens]),
            "the same permission twice": ({**jwt, AUTH + "Jwt__TenantsPermission": "reports.convert"}, [tenants]),
        })

    def test_limits_must_be_in_range(self):
        limits = "Caller limits require 1-10000 concurrent requests, 1-2147483647 body bytes, and a timeout between 1ms and 24h."
        callers = "Caller policies require unique, non-empty CallerId values."
        self.assert_refused({
            "no requests": ({"ReportsServer__MaxConcurrentRequests": 0},
                            ["ReportsServer:MaxConcurrentRequests must be between 1 and 100000."]),
            "none per caller": ({"ReportsServer__Limits__MaxConcurrentRequestsPerCaller": 0}, [limits]),
            "no body": ({"ReportsServer__Limits__MaxRequestBodyBytes": 0}, [limits]),
            "no time": ({"ReportsServer__Limits__RequestTimeout": "00:00:00"}, [limits]),
            "too much time": ({"ReportsServer__Limits__RequestTimeout": "1.00:00:01"}, [limits]),
            "a caller's limit": ({"ReportsServer__Callers__0__CallerId": "a",
                                  "ReportsServer__Callers__0__Limits__MaxConcurrentRequestsPerCaller": 0}, [limits]),
            "a caller twice": ({"ReportsServer__Callers__0__CallerId": "a", "ReportsServer__Callers__1__CallerId": "a"},
                               [callers]),
            "a value that is no number": ({"ReportsServer__MaxConcurrentRequests": "many"}, ["MaxConcurrentRequests"]),
            "the mode": ({"ReportsServer__Mode": "Proxy"},
                         ["ReportsServer:Mode must be Integrated (the default) or Gateway."]),
            "the shutdown timeout": ({"HostOptions__ShutdownTimeout": "00:00:00"},
                                     ["HostOptions:ShutdownTimeout must be positive and at most one day."]),
        })

    def test_engine_settings_must_be_valid(self):
        engine, network = "ReportsEngine__", "ReportsEngine__Network__"
        origins = "Network:AllowedOrigins must contain exact HTTP(S) origins without paths, credentials, queries, or wildcards."
        self.assert_refused({
            "no concurrency": ({engine + "Concurrency__MaxConcurrentConversions": 0},
                               ["Concurrency:MaxConcurrentConversions must be at least 1."]),
            "a negative queue": ({engine + "Concurrency__MaxQueueLength": -1}, ["Concurrency:MaxQueueLength"]),
            "a negative timeout": ({engine + "ConversionTimeout": "-00:00:05"}, ["ConversionTimeout"]),
            "no command timeout": ({engine + "Browser__CommandTimeout": "00:00:00"}, ["Browser:CommandTimeout"]),
            "an unknown policy": ({network + "Mode": "Sometimes"}, ["Network:Mode"]),
            "an empty list": ({network + "Mode": "AllowList"},
                              ["Network:AllowedOrigins must not be empty in AllowList mode."]),
            "an origin with a path": ({network + "Mode": "AllowList", network + "AllowedOrigins__0": "https://a.test/x"},
                                      [origins]),
            "an origin with a wildcard": ({network + "Mode": "AllowList", network + "AllowedOrigins__0": "https://*.a.test"},
                                          [origins]),
            "no bytes": ({network + "MaxResponseBytes": 0}, ["Network request and response byte limits must be positive."]),
        })

    @only("rust", because="The .NET server does not have these settings.")
    def test_settings_of_the_rust_engine_must_be_valid(self):
        memory = "Browser:MaxProcessMemory is in bytes and must be 0 (unlimited) or at least 268435456 (256 MiB)."
        self.assert_refused({
            "megabytes": ({"ReportsEngine__Browser__MaxProcessMemory": 512}, [memory]),
            "negative memory": ({"ReportsEngine__Browser__MaxProcessMemory": -1}, [memory]),
            "no wait": ({"ReportsEngine__MaxSignalWait": "00:00:00"}, ["MaxSignalWait must be greater than zero, or infinite"]),
        })


def gateway(**changes):
    """The settings of a valid gateway, with changes given as Name__0__Part=value; None removes."""
    env = {
        **api_keys(("a", "app", [CONVERT])), "ReportsServer__Mode": "Gateway",
        GATEWAY + "Tenants__0__CallerId": "app", GATEWAY + "Tenants__0__Tenants__0": "acme",
        GATEWAY + "Records__Store": "Configuration", GATEWAY + "Records__Renderers__0__TenantId": "acme",
        GATEWAY + "Records__Renderers__0__Url": "https://renderer.example",
        GATEWAY + "Records__Renderers__0__ApiKey": "id.secret",
    }
    return {**env, **{GATEWAY + name: value for name, value in changes.items()}}


class GatewaySettingsTests(StartupCase):
    def test_tenants(self):
        distinct = "must list distinct tenant IDs: 1 to 63 lowercase letters, digits, and hyphens"
        prefixes = "must list distinct TenantPrefixes: 2 to 27 lowercase letters, digits, and hyphens"
        other = {"Tenants__1__CallerId": "other"}
        self.assert_refused({
            "none": ({**gateway(Tenants__0__CallerId=None, Tenants__0__Tenants__0=None)}, ["Gateway mode needs ReportsServer:Gateway:Tenants"]),
            "a caller without any": (gateway(Tenants__0__Tenants__0=None), ["caller 'app' needs at least one tenant ID"]),
            "a caller twice": (gateway(Tenants__1__CallerId="app", Tenants__1__Tenants__0="b"), ["unique, non-empty CallerId"]),
            "upper case": (gateway(Tenants__0__Tenants__0="Acme"), [distinct]),
            "too long": (gateway(Tenants__0__Tenants__0="a" * 64), [distinct]),
            "one twice": (gateway(Tenants__0__Tenants__1="acme"), [distinct]),
            "the reserved one": (gateway(Tenants__0__Tenants__0="readiness-probe"), ["readiness-probe"]),
            "a prefix without its hyphen": (gateway(Tenants__0__TenantPrefixes__0="app"), [prefixes]),
            "a prefix too long": (gateway(Tenants__0__TenantPrefixes__0="a" * 27 + "-"), [prefixes]),
            "a prefix of the reserved one": (gateway(Tenants__0__TenantPrefixes__0="readiness-"), ["readiness-probe"]),
            "overlapping prefixes": (gateway(Tenants__0__TenantPrefixes__0="a-", Tenants__1__TenantPrefixes__0="a-b-", **other), ["overlap"]),
            "a listed tenant under its own prefix": (gateway(Tenants__0__TenantPrefixes__0="my-", Tenants__0__Tenants__1="my-1"), ["its own tenant prefix 'my-'"]),
            "a listed tenant under another's": (gateway(Tenants__1__TenantPrefixes__0="ac-", Tenants__0__Tenants__1="ac-1", **other), ["tenant prefix 'ac-' of caller 'other'"]),
        })

    def test_records_and_limits(self):
        store = "ReportsServer:Gateway:Records"
        self.assert_refused({
            "no store": (gateway(Records__Store=None), [store]),
            "an unknown store": (gateway(Records__Store="Redis"), [store]),
            "File without a path": (gateway(Records__Store="File"), [store]),
            "Key Vault without TLS": (gateway(Records__Store="KeyVault", Records__VaultUri="http://vault.example"), [store]),
            "no renderers": ({k: v for k, v in gateway().items() if "Renderers__0" not in k}, ["needs at least one entry in Records:Renderers"]),
            "a renderer over HTTP": (gateway(Records__Renderers__0__Url="http://renderer.example"), ["http needs AllowHttpRenderers=true"]),
            "a renderer with a query": (gateway(Records__Renderers__0__Url="https://renderer.example?x=1"), ["The renderer Url for tenant 'acme'"]),
            "a renderer without a key": (gateway(Records__Renderers__0__ApiKey=""), ["The renderer for tenant 'acme' needs its ApiKey"]),
            "a renderer that admits nothing": (gateway(Records__Renderers__0__MaxConcurrentRequests=0), ["MaxConcurrentRequests for tenant 'acme'"]),
            "no time": (gateway(RendererTimeout="00:00:00"), ["RendererTimeout must be positive"]),
            "a tiny PDF": (gateway(MaxPdfBytes=1023), ["MaxPdfBytes must be between 1024 bytes and 64 GiB"]),
            "no requests": (gateway(MaxConcurrentRequestsPerTenant=0), ["MaxConcurrentRequestsPerTenant must be between 1 and 10000"]),
            "no replicas": (gateway(Replicas=0), ["Replicas must be between 1 and 1000"]),
            "no lookups": (gateway(MaxNewTenantLookupsPerCallerPerSecond=0), ["MaxNewTenantLookupsPerCallerPerSecond must be between 1 and 10000"]),
            "a cache too long": (gateway(Records__CacheDuration="01:00:01"), ["CacheDuration must be between zero and one hour"]),
        })

    def test_modes_and_removed_settings(self):
        demand = {"Provisioning__Mode": "OnDemand", "Provisioning__Url": "https://p.example", "Provisioning__ApiKey": "a.b"}
        file = {name: None for name in gateway() if "Renderers__0" in name} | {
            GATEWAY + "Records__Store": "File", GATEWAY + "Records__Path": "/tmp/records"}
        self.assert_refused({
            "anonymous callers": ({**gateway(), AUTH + "Mode": "None"}, ["Gateway mode needs authenticated callers"]),
            "the old wake section": (gateway(Wake__Mode="Auto"), ["ReportsServer:Gateway:Wake was removed"]),
            "the old header setting": (gateway(TenantHeader="X-Tenant"), ["ReportsServer:Gateway:TenantHeader was removed"]),
            "an unknown provisioning mode": (gateway(Provisioning__Mode="Always"), ["Provisioning:Mode must be None (the default) or OnDemand"]),
            "provisioning into configuration": (gateway(**demand), ["needs a record store the provisioning service writes"]),
            "provisioning without a URL": ({**gateway(**{**demand, "Provisioning__Url": None}), **file}, ["needs Provisioning:Url"]),
            "provisioning over HTTP": ({**gateway(**{**demand, "Provisioning__Url": "http://p.example"}), **file}, ["http needs AllowHttpRenderers=true"]),
            "provisioning without a key": ({**gateway(**{**demand, "Provisioning__ApiKey": None}), **file}, ["needs Provisioning:ApiKey"]),
        })
