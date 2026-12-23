/** Configuration the server must refuse at startup, naming the setting, rather than run with. */

import { differs, includes } from "./assert.ts";
import { apiKeys, Case, CONVERT, only } from "./case.ts";
import { type Env, StartAttempts } from "./server.ts";
import { parallel } from "./tools.ts";

const AUTH = "ReportsServer__Authentication__";
const GATEWAY = "ReportsServer__Gateway__";

class StartupCase extends Case {
  attempts!: StartAttempts;
  override cost = 6;

  override async setUp() {
    this.attempts = await StartAttempts.open();
    this.cleanup(() => this.attempts.close());
  }

  /** Every configuration ends the process with an error whose text has each expected part. */
  async assertRefused(cases: Record<string, readonly [Env, readonly string[]]>) {
    const labels = Object.keys(cases);
    const starts = await parallel(4, Object.values(cases), ([env]) => this.attempts.run(env).catch((error) => error as Error));
    await this.each(cases, ([, expected], label) => {
      const result = starts[labels.indexOf(label)]!;
      if (result instanceof Error) throw result;
      const [code, output] = result;
      differs(code, 0);
      for (const text of expected) includes(output, text);
    });
  }
}

export class ServerSettingsTests extends StartupCase {
  async test_authentication_must_be_chosen() {
    const jwt = {
      [AUTH + "Mode"]: "JwtBearer", [AUTH + "Jwt__Authority"]: "https://issuer.example", [AUTH + "Jwt__Audience"]: "a",
    };
    const one = apiKeys(["a", "caller", [CONVERT]]);
    const mode = "Configure ReportsServer:Authentication:Mode as ApiKey or JwtBearer.";
    const keys = "API keys require unique URL-safe identifiers, a caller identity, and valid permissions.";
    const tokens = "JwtBearer authentication requires an HTTPS Authority, an Audience, and valid caller/permission claim settings.";
    const tenants = "ReportsServer:Authentication:Jwt:TenantsPermission must differ from Jwt:RequiredPermission and from reports.diagnostics.";
    const first = AUTH + "ApiKeys__0__";
    await this.assertRefused({
      "no mode": [{ [AUTH + "Mode"]: null }, [mode]],
      "no mode in development": [{ [AUTH + "Mode"]: null, ASPNETCORE_ENVIRONMENT: "Development" }, [mode]],
      "an unknown mode": [{ [AUTH + "Mode"]: "Basic" }, [mode]],
      "a mode in another case": [{ [AUTH + "Mode"]: "none" }, [mode]],
      "no keys": [{ [AUTH + "Mode"]: "ApiKey" }, ["ApiKey authentication requires at least one configured key."]],
      "a key without an ID": [{ ...one, [first + "Id"]: "" }, [keys]],
      "an ID with other characters": [{ ...one, [first + "Id"]: "a.b" }, [keys]],
      "a key without a caller": [{ ...one, [first + "CallerId"]: " " }, [keys]],
      "a repeated ID": [apiKeys(["a", "x", [CONVERT]], ["a", "y", [CONVERT]]), [keys]],
      "a hash that is no SHA-256": [{ ...one, [first + "Hash"]: "YWJj" },
        ["Every API key Hash must be a base64-encoded SHA-256 verifier."]],
      "an authority without TLS": [{ ...jwt, [AUTH + "Jwt__Authority"]: "http://issuer.example" }, [tokens]],
      "no audience": [{ ...jwt, [AUTH + "Jwt__Audience"]: "" }, [tokens]],
      "a reserved claim": [{ ...jwt, [AUTH + "Jwt__CallerIdClaimType"]: "atli.reports.caller" }, [tokens]],
      "the same permission twice": [{ ...jwt, [AUTH + "Jwt__TenantsPermission"]: "reports.convert" }, [tenants]],
    });
  }

  async test_limits_must_be_in_range() {
    const limits = "Caller limits require 1-10000 concurrent requests, 1-2147483647 body bytes, and a timeout between 1ms and 24h.";
    const callers = "Caller policies require unique, non-empty CallerId values.";
    await this.assertRefused({
      "no requests": [{ ReportsServer__MaxConcurrentRequests: 0 },
        ["ReportsServer:MaxConcurrentRequests must be between 1 and 100000."]],
      "none per caller": [{ ReportsServer__Limits__MaxConcurrentRequestsPerCaller: 0 }, [limits]],
      "no body": [{ ReportsServer__Limits__MaxRequestBodyBytes: 0 }, [limits]],
      "no time": [{ ReportsServer__Limits__RequestTimeout: "00:00:00" }, [limits]],
      "too much time": [{ ReportsServer__Limits__RequestTimeout: "1.00:00:01" }, [limits]],
      "a caller's limit": [{ ReportsServer__Callers__0__CallerId: "a",
        ReportsServer__Callers__0__Limits__MaxConcurrentRequestsPerCaller: 0 }, [limits]],
      "a caller twice": [{ ReportsServer__Callers__0__CallerId: "a", ReportsServer__Callers__1__CallerId: "a" },
        [callers]],
      "a value that is no number": [{ ReportsServer__MaxConcurrentRequests: "many" }, ["MaxConcurrentRequests"]],
      "the mode": [{ ReportsServer__Mode: "Proxy" },
        ["ReportsServer:Mode must be Integrated (the default) or Gateway."]],
      "the shutdown timeout": [{ HostOptions__ShutdownTimeout: "00:00:00" },
        ["HostOptions:ShutdownTimeout must be positive and at most one day."]],
    });
  }

  async test_engine_settings_must_be_valid() {
    const [engine, network] = ["ReportsEngine__", "ReportsEngine__Network__"];
    const origins = "Network:AllowedOrigins must contain exact HTTP(S) origins without paths, credentials, queries, or wildcards.";
    await this.assertRefused({
      "no concurrency": [{ [engine + "Concurrency__MaxConcurrentConversions"]: 0 },
        ["Concurrency:MaxConcurrentConversions must be at least 1."]],
      "a negative queue": [{ [engine + "Concurrency__MaxQueueLength"]: -1 }, ["Concurrency:MaxQueueLength"]],
      "a negative timeout": [{ [engine + "ConversionTimeout"]: "-00:00:05" }, ["ConversionTimeout"]],
      "no command timeout": [{ [engine + "Browser__CommandTimeout"]: "00:00:00" }, ["Browser:CommandTimeout"]],
      "an unknown policy": [{ [network + "Mode"]: "Sometimes" }, ["Network:Mode"]],
      "an empty list": [{ [network + "Mode"]: "AllowList" },
        ["Network:AllowedOrigins must not be empty in AllowList mode."]],
      "an origin with a path": [{ [network + "Mode"]: "AllowList", [network + "AllowedOrigins__0"]: "https://a.test/x" },
        [origins]],
      "an origin with a wildcard": [{ [network + "Mode"]: "AllowList", [network + "AllowedOrigins__0"]: "https://*.a.test" },
        [origins]],
      "no bytes": [{ [network + "MaxResponseBytes"]: 0 }, ["Network request and response byte limits must be positive."]],
    });
  }

  @only("rust", "The .NET server does not have these settings.")
  async test_settings_of_the_rust_engine_must_be_valid() {
    const memory = "Browser:MaxProcessMemory is in bytes and must be 0 (unlimited) or at least 268435456 (256 MiB).";
    await this.assertRefused({
      megabytes: [{ ReportsEngine__Browser__MaxProcessMemory: 512 }, [memory]],
      "negative memory": [{ ReportsEngine__Browser__MaxProcessMemory: -1 }, [memory]],
      "no wait": [{ ReportsEngine__MaxSignalWait: "00:00:00" }, ["MaxSignalWait must be greater than zero, or infinite"]],
    });
  }
}

/** The settings of a valid gateway, with changes given as Name__0__Part=value; None removes. */
function gateway(changes: Env = {}): Env {
  const env: Env = {
    ...apiKeys(["a", "app", [CONVERT]]), ReportsServer__Mode: "Gateway",
    [GATEWAY + "Tenants__0__CallerId"]: "app", [GATEWAY + "Tenants__0__Tenants__0"]: "acme",
    [GATEWAY + "Records__Store"]: "Configuration", [GATEWAY + "Records__Renderers__0__TenantId"]: "acme",
    [GATEWAY + "Records__Renderers__0__Url"]: "https://renderer.example",
    [GATEWAY + "Records__Renderers__0__ApiKey"]: "id.secret",
  };
  return { ...env, ...Object.fromEntries(Object.entries(changes).map(([name, value]) => [GATEWAY + name, value])) };
}

export class GatewaySettingsTests extends StartupCase {
  async test_tenants() {
    const distinct = "must list distinct tenant IDs: 1 to 63 lowercase letters, digits, and hyphens";
    const prefixes = "must list distinct TenantPrefixes: 2 to 27 lowercase letters, digits, and hyphens";
    const other = { Tenants__1__CallerId: "other" };
    await this.assertRefused({
      none: [gateway({ Tenants__0__CallerId: null, Tenants__0__Tenants__0: null }), ["Gateway mode needs ReportsServer:Gateway:Tenants"]],
      "a caller without any": [gateway({ Tenants__0__Tenants__0: null }), ["caller 'app' needs at least one tenant ID"]],
      "a caller twice": [gateway({ Tenants__1__CallerId: "app", Tenants__1__Tenants__0: "b" }), ["unique, non-empty CallerId"]],
      "upper case": [gateway({ Tenants__0__Tenants__0: "Acme" }), [distinct]],
      "too long": [gateway({ Tenants__0__Tenants__0: "a".repeat(64) }), [distinct]],
      "one twice": [gateway({ Tenants__0__Tenants__1: "acme" }), [distinct]],
      "the reserved one": [gateway({ Tenants__0__Tenants__0: "readiness-probe" }), ["readiness-probe"]],
      "a prefix without its hyphen": [gateway({ Tenants__0__TenantPrefixes__0: "app" }), [prefixes]],
      "a prefix too long": [gateway({ Tenants__0__TenantPrefixes__0: "a".repeat(27) + "-" }), [prefixes]],
      "a prefix of the reserved one": [gateway({ Tenants__0__TenantPrefixes__0: "readiness-" }), ["readiness-probe"]],
      "overlapping prefixes": [gateway({ Tenants__0__TenantPrefixes__0: "a-", Tenants__1__TenantPrefixes__0: "a-b-", ...other }), ["overlap"]],
      "a listed tenant under its own prefix": [gateway({ Tenants__0__TenantPrefixes__0: "my-", Tenants__0__Tenants__1: "my-1" }), ["its own tenant prefix 'my-'"]],
      "a listed tenant under another's": [gateway({ Tenants__1__TenantPrefixes__0: "ac-", Tenants__0__Tenants__1: "ac-1", ...other }), ["tenant prefix 'ac-' of caller 'other'"]],
    });
  }

  async test_records_and_limits() {
    const store = "ReportsServer:Gateway:Records";
    await this.assertRefused({
      "no store": [gateway({ Records__Store: null }), [store]],
      "an unknown store": [gateway({ Records__Store: "Redis" }), [store]],
      "File without a path": [gateway({ Records__Store: "File" }), [store]],
      "Key Vault without TLS": [gateway({ Records__Store: "KeyVault", Records__VaultUri: "http://vault.example" }), [store]],
      "no renderers": [Object.fromEntries(Object.entries(gateway()).filter(([name]) => !name.includes("Renderers__0"))), ["needs at least one entry in Records:Renderers"]],
      "a renderer over HTTP": [gateway({ Records__Renderers__0__Url: "http://renderer.example" }), ["http needs AllowHttpRenderers=true"]],
      "a renderer with a query": [gateway({ Records__Renderers__0__Url: "https://renderer.example?x=1" }), ["The renderer Url for tenant 'acme'"]],
      "a renderer without a key": [gateway({ Records__Renderers__0__ApiKey: "" }), ["The renderer for tenant 'acme' needs its ApiKey"]],
      "a renderer that admits nothing": [gateway({ Records__Renderers__0__MaxConcurrentRequests: 0 }), ["MaxConcurrentRequests for tenant 'acme'"]],
      "no time": [gateway({ RendererTimeout: "00:00:00" }), ["RendererTimeout must be positive"]],
      "a tiny PDF": [gateway({ MaxPdfBytes: 1023 }), ["MaxPdfBytes must be between 1024 bytes and 64 GiB"]],
      "no requests": [gateway({ MaxConcurrentRequestsPerTenant: 0 }), ["MaxConcurrentRequestsPerTenant must be between 1 and 10000"]],
      "no replicas": [gateway({ Replicas: 0 }), ["Replicas must be between 1 and 1000"]],
      "no lookups": [gateway({ MaxNewTenantLookupsPerCallerPerSecond: 0 }), ["MaxNewTenantLookupsPerCallerPerSecond must be between 1 and 10000"]],
      "a cache too long": [gateway({ Records__CacheDuration: "01:00:01" }), ["CacheDuration must be between zero and one hour"]],
    });
  }

  async test_modes_and_removed_settings() {
    const demand = { Provisioning__Mode: "OnDemand", Provisioning__Url: "https://p.example", Provisioning__ApiKey: "a.b" };
    const file = {
      ...Object.fromEntries(Object.keys(gateway()).filter((name) => name.includes("Renderers__0")).map((name) => [name, null])),
      [`${GATEWAY}Records__Store`]: "File", [`${GATEWAY}Records__Path`]: "/tmp/records",
    };
    await this.assertRefused({
      "anonymous callers": [{ ...gateway(), [AUTH + "Mode"]: "None" }, ["Gateway mode needs authenticated callers"]],
      "the old wake section": [gateway({ Wake__Mode: "Auto" }), ["ReportsServer:Gateway:Wake was removed"]],
      "the old header setting": [gateway({ TenantHeader: "X-Tenant" }), ["ReportsServer:Gateway:TenantHeader was removed"]],
      "an unknown provisioning mode": [gateway({ Provisioning__Mode: "Always" }), ["Provisioning:Mode must be None (the default) or OnDemand"]],
      "provisioning into configuration": [gateway(demand), ["needs a record store the provisioning service writes"]],
      "provisioning without a URL": [{ ...gateway({ ...demand, Provisioning__Url: null }), ...file }, ["needs Provisioning:Url"]],
      "provisioning over HTTP": [{ ...gateway({ ...demand, Provisioning__Url: "http://p.example" }), ...file }, ["http needs AllowHttpRenderers=true"]],
      "provisioning without a key": [{ ...gateway({ ...demand, Provisioning__ApiKey: null }), ...file }, ["needs Provisioning:ApiKey"]],
    });
  }
}
