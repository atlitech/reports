/** Who may call what: API keys, access tokens, and the endpoints that need diagnostics. */

import { once } from "node:events";
import net from "node:net";
import { below, equal, excludes, includes } from "./assert.ts";
import { apiKeys, assertConverted, assertForbidden, assertUnauthorized, Case, CONVERT, credential, DIAGNOSTICS, key, KEY_HEADER, keyHash, only } from "./case.ts";
import type { Headers, Response } from "./http.ts";
import { Issuer } from "./issuer.ts";
import { bindAddress, type Env, target } from "./server.ts";
import { clock, range } from "./tools.ts";

const HTML = "<!DOCTYPE html><p>x</p>";

export class ApiKeyTests extends Case {
  override env = apiKeys(
    ["app", "billing", [CONVERT]],
    ["next", "billing", [CONVERT]],
    ["ops", "operations", [DIAGNOSTICS]],
    ["both", "admin", [CONVERT, DIAGNOSTICS]],
    ["nothing", "nobody", []],
    ["expired", "billing", [CONVERT], { ExpiresAt: "2020-01-01T00:00:00Z" }],
    ["future", "billing", [CONVERT], { ExpiresAt: "2090-01-01T00:00:00Z" }],
    ["disabled", "billing", [CONVERT], { Enabled: "false" }],
    ["shouting", "billing", ["REPORTS.CONVERT"]],
  );

  async assertRefused(headers: Headers) {
    assertUnauthorized(await this.server.convert(HTML, {}, headers), "ReportsApiKey");
  }

  async test_a_valid_key_converts() {
    for (const identifier of ["app", "next", "both", "future"])
      await this.part(identifier, async () => assertConverted(await this.server.convert(HTML, {}, key(identifier))));
  }

  async test_a_missing_key() {
    await this.assertRefused([]);
  }

  async test_a_wrong_key() {
    const good = credential("app");
    await this.each({
      "another secret": good.slice(0, -1) + (good.at(-1) !== "0" ? "0" : "1"),
      "an unknown ID": good.replaceAll("app.", "other."),
      "another key's ID": good.replaceAll("app.", "next."),
      "the ID in another case": good.replaceAll("app.", "APP."),
      "no secret": "app.", "no ID": "." + good.split(".")[1], "no separator": good.replaceAll(".", ""),
      "a short secret": "app." + "a".repeat(42), empty: "", "too long": good + "0".repeat(1100),
      "more after it": good + "0", "the stored hash": `app.${keyHash("app")}`,
    }, (value) => this.assertRefused([[KEY_HEADER, value]]));
  }

  async test_an_expired_or_disabled_key() {
    for (const identifier of ["expired", "disabled"]) await this.part(identifier, () => this.assertRefused(key(identifier)));
  }

  async test_a_repeated_header() {
    await this.assertRefused([...key("app"), ...key("app")]);
    await this.assertRefused([...key("app"), ...key("next")]);
  }

  async test_only_the_documented_header_carries_the_key() {
    for (const [name, value] of [
      ["Authorization", "Bearer " + credential("app")], ["Authorization", "ReportsApiKey " + credential("app")],
      ["Authorization", credential("app")], ["X-Api-Key", credential("app")],
    ] as const)
      await this.part(`${name}: ${value.split(/\s+/)[0]}`, () => this.assertRefused([[name, value]]));
    const response = await this.server.post({ html: HTML }, [], { path: `/convert?${KEY_HEADER}=${credential("app")}` });
    assertUnauthorized(response, "ReportsApiKey");
    assertConverted(await this.server.convert(HTML, {}, [[KEY_HEADER.toLowerCase(), credential("app")]]));
  }

  async test_a_key_without_the_permission() {
    for (const identifier of ["ops", "nothing", "shouting"])
      await this.part(identifier, async () => assertForbidden(await this.server.convert(HTML, {}, key(identifier))));
  }

  async test_diagnostics_need_their_own_permission() {
    for (const path of ["/health/details", "/openapi/v1.json"])
      await this.part(path, async () => {
        assertUnauthorized(await this.server.get(path), "ReportsApiKey");
        assertForbidden(await this.server.get(path, key("app")));
        equal((await this.server.get(path, key("ops"))).status, 200);
        equal((await this.server.get(path, key("both"))).status, 200);
      });
  }

  async test_the_probes_are_anonymous_and_say_only_the_status() {
    for (const path of ["/health/live", "/health/ready"]) {
      for (const headers of [[], key("ops"), [[KEY_HEADER, "wrong"]]] as Headers[])
        await this.part([path, { headers: headers.length }], async () => {
          const response = await this.server.get(path, headers);
          equal([response.status, response.json()], [200, { status: "Healthy" }]);
        });
    }
  }

  async test_credentials_are_checked_before_the_body() {
    for (const body of ["not json", "{}", '{"html":" "}'])
      await this.part(body, async () => {
        assertUnauthorized(await this.server.post(body), "ReportsApiKey");
        assertForbidden(await this.server.post(body, key("ops")));
      });
    // A body that never arrives does not delay the answer.
    const connection = this.closing(this.server.connect(20));
    connection.sendHead("POST", "/convert", [["Content-Type", "application/json"], ["Content-Length", "50"]]);
    assertUnauthorized(await connection.readResponse(), "ReportsApiKey");
    connection.close();
  }

  async test_routing_comes_before_credentials() {
    equal((await this.server.get("/nowhere")).status, 404);
    equal((await this.server.get("/convert")).status, 405);
    equal((await this.server.post("{}", [], { type: "text/plain" })).status, 415);
  }

  async test_secrets_stay_out_of_the_log() {
    await this.server.convert(HTML, {}, key("app"));
    await this.server.convert(HTML, {}, [[KEY_HEADER, credential("unknown")]]);
    await this.server.convert("<p>document-canary</p>", {}, key("app"));
    const log = await this.server.logs();
    for (const secret of [credential("app").split(".")[1], credential("unknown").split(".")[1], "document-canary"])
      excludes(log, secret);
  }
}

export class AnonymousTests extends Case {
  override env = {};

  async test_mode_none_opens_every_endpoint() {
    assertConverted(await this.server.convert(HTML));
    assertConverted(await this.server.convert(HTML, {}, [[KEY_HEADER, "ignored"], ["Authorization", "Bearer x"]]));
    for (const path of ["/health/details", "/openapi/v1.json"]) equal((await this.server.get(path)).status, 200);
  }
}

export class JwtTests extends Case {
  issuer!: Issuer;
  override cost = 9;

  override async setUp() {
    this.issuer = await Issuer.open();
    this.cleanup(() => this.issuer.close());
    const settings = {
      ReportsServer__Callers__0__CallerId: "small", ReportsServer__Callers__0__Limits__MaxRequestBodyBytes: 40,
    };
    this.server = await this.serve({ ...this.issuer.env, ...settings }, { mounts: this.issuer.mounts });
  }

  send(token: string, scheme = "Bearer") {
    return this.server.convert(HTML, {}, [["Authorization", `${scheme} ${token}`]]);
  }

  assertRefused(response: Response) {
    assertUnauthorized(response, "Bearer");
  }

  async test_a_valid_token_converts() {
    assertConverted(await this.send(await this.issuer.token()));
    assertConverted(await this.send(await this.issuer.token(), "bearer"));
    assertConverted(await this.send(await this.issuer.token({}, { key: this.issuer.secondKey })));
    assertConverted(await this.send(await this.issuer.token({ roles: "reports.convert" })));
    assertConverted(await this.send(await this.issuer.token({ roles: ["a", "reports.convert"] })));
    assertConverted(await this.send(await this.issuer.token({ aud: ["other", Issuer.AUDIENCE] })));
  }

  async test_no_token() {
    this.assertRefused(await this.server.convert(HTML));
    this.assertRefused(await this.server.convert(HTML, {}, key("app")));
    for (const value of ["Bearer", "Bearer ", "Bearer nonsense", "Bearer a.b.c", "Basic YTpi"])
      await this.part(value, async () => this.assertRefused(await this.server.convert(HTML, {}, [["Authorization", value]])));
  }

  async test_the_lifetime_with_thirty_seconds_of_tolerance() {
    const now = (this.issuer.claims().iat as number) + 5;
    for (const [label, claims, accepted] of [
      ["just expired", { exp: now - 10 }, true], ["expired", { exp: now - 60 }, false],
      ["almost valid", { nbf: now + 15 }, true], ["not valid yet", { nbf: now + 90 }, false],
      ["no expiry", { exp: null }, false],
    ] as const)
      await this.part(label, async () => {
        const response = await this.send(await this.issuer.token({ nbf: now - 900, iat: now - 900, ...claims }));
        (accepted ? assertConverted : this.assertRefused)(response);
      });
  }

  async test_the_wrong_audience_or_issuer() {
    for (const claims of [
      { aud: "other" }, { aud: Issuer.AUDIENCE + "/" }, { aud: Issuer.AUDIENCE.toUpperCase() }, { aud: null },
      { iss: "https://other.example" }, { iss: this.issuer.url + "/" }, { iss: null },
    ])
    await this.part(claims, async () => this.assertRefused(await this.send(await this.issuer.token(claims))));
  }

  async test_a_signature_that_does_not_hold() {
    const issuer = this.issuer;
    const [head, claims, signature] = (await issuer.token()).split(".") as [string, string, string];
    const other = (await issuer.token({ sub: "intruder" })).split(".")[1];
    await this.each({
      "a key the issuer does not publish": await issuer.token({}, { key: issuer.foreignKey }),
      "that key under a published ID": await issuer.token({}, { key: issuer.foreignKey, header: { kid: issuer.key.id } }),
      "changed claims": `${head}.${other}.${signature}`,
      "a changed signature": `${head}.${claims}.${"A".repeat(8)}${signature.slice(8)}`,
      "no signature": `${head}.${claims}.`,
      "the algorithm none": issuer.unsignedToken(),
      "HMAC with the public key": await issuer.tokenSignedWithThePublicKey(),
    }, async (token) => this.assertRefused(await this.send(token)));
  }

  async test_a_token_needs_one_usable_caller() {
    for (const subject of [null, "", " ", "x".repeat(257), ["a", "b"], "line\nbreak"])
      await this.part(JSON.stringify(subject).slice(0, 20), async () => {
        this.assertRefused(await this.send(await this.issuer.token({ sub: subject })));
      });
    assertConverted(await this.send(await this.issuer.token({ sub: "x".repeat(256) })));
  }

  async test_a_token_without_the_permission() {
    for (const claims of [
      { roles: null }, { roles: [] }, { roles: ["other"] }, { roles: ["Reports.Convert"] },
      { roles: ["other reports.convert"] }, { roles: ["reports.diagnostics"] },
      { roles: [], scope: "reports.convert" },
      { roles: [], "atli.reports.permission": "reports.convert" },
      { roles: [], "ATLI.REPORTS.PERMISSION": "reports.convert" },
    ])
    await this.part(claims, async () => assertForbidden(await this.send(await this.issuer.token(claims))));
  }

  async test_diagnostics_need_their_own_role() {
    const operator: Headers = [["Authorization", `Bearer ${await this.issuer.token({ roles: ["reports.diagnostics"] })}`]];
    const application: Headers = [["Authorization", `Bearer ${await this.issuer.token()}`]];
    for (const path of ["/health/details", "/openapi/v1.json"])
      await this.part(path, async () => {
        equal((await this.server.get(path, operator)).status, 200);
        assertForbidden(await this.server.get(path, application));
        assertUnauthorized(await this.server.get(path), "Bearer");
      });
  }

  async test_limits_follow_the_caller_claim() {
    equal((await this.send(await this.issuer.token({ sub: "small" }))).status, 200);
    let response = await this.server.convert(HTML.repeat(3), {}, [["Authorization", `Bearer ${await this.issuer.token({ sub: "small" })}`]]);
    equal(response.status, 413);
    // A header cannot select the caller.
    response = await this.server.convert(HTML.repeat(3), {}, [
      ["Authorization", `Bearer ${await this.issuer.token()}`], ["X-Caller-Id", "small"], ["X-Reports-Tenant", "small"],
    ]);
    equal(response.status, 200);
  }
}

export class JwtSettingsTests extends Case {
  async test_claims_and_permission_can_be_configured() {
    const issuer = await Issuer.open();
    this.cleanup(() => issuer.close());
    const prefix = "ReportsServer__Authentication__Jwt__";
    const server = await this.serve({
      ...issuer.env, [prefix + "PermissionClaimType"]: "scope", [prefix + "RequiredPermission"]: "pdf.write",
      [prefix + "CallerIdClaimType"]: "client_id",
    }, { mounts: issuer.mounts });

    const send = async (claims: Record<string, unknown>) =>
      server.convert(HTML, {}, [["Authorization", `Bearer ${await issuer.token(claims)}`]]);

    assertConverted(await send({ client_id: "c", scope: "openid pdf.write" }));
    assertConverted(await send({ client_id: "c", scope: "pdf.write", sub: null }));
    assertForbidden(await send({ client_id: "c", scope: "openid" }));
    assertForbidden(await send({ client_id: "c", scope: "reports.convert" }));
    assertForbidden(await send({ client_id: "c", roles: ["pdf.write"] }));
    assertUnauthorized(await send({ scope: "pdf.write" }), "Bearer");
  }

  async test_an_issuer_that_cannot_be_reached_admits_nobody() {
    const issuer = await Issuer.open();
    const [token, env] = [await issuer.token(), issuer.env];
    await issuer.silence();
    this.cleanup(() => issuer.close());
    const server = await this.serve(env, { mounts: issuer.mounts });
    const response = await server.convert(HTML, {}, [["Authorization", `Bearer ${token}`]]);
    assertUnauthorized(response, "Bearer");
    equal((await server.get("/health/ready")).status, 200);
  }
}

/** An identity provider that accepts connections and never says a word. */
@only("rust", "On the .NET server each request waits 60 s longer than the last: NOTES.md, a silent identity provider.")
export class SilentIssuerTests extends Case {
  override cost = 14;

  /** Sends as many requests at once; their status codes, and their durations in seconds from the shortest. */
  async ask(count: number, settings: Env = {}) {
    const issuer = await Issuer.open();
    this.cleanup(() => issuer.close());
    const silent = net.createServer(() => {}).listen(0, bindAddress());
    this.cleanup(() => silent.close());
    await once(silent, "listening");
    const authority = `https://${target.host}:${(silent.address() as net.AddressInfo).port}`;
    const server = await this.serve(
      { ...issuer.env, ReportsServer__Authentication__Jwt__Authority: authority, ...settings }, { mounts: issuer.mounts });
    const headers: Headers = [["Authorization", `Bearer ${await issuer.token({ iss: authority })}`]];
    const answers = await Promise.all(range(count).map(async () => {
      const started = clock();
      const status = await server.post({ html: HTML }, headers, { timeout: 40 }).then((response) => response.status, String);
      return { status, seconds: clock() - started };
    }));
    equal((await server.get("/health/ready")).status, 200);
    const seconds = answers.map((answer) => answer.seconds).sort((a, b) => a - b);
    return { statuses: new Set(answers.map(({ status }) => status)), shortest: seconds[0]!, longest: seconds.at(-1)! };
  }

  async test_requests_at_once_wait_for_one_answer_only() {
    const { statuses, shortest, longest } = await this.ask(40);
    equal(statuses, new Set([401]));
    // Whatever the limit of a request to the provider is, nobody waits for a second one.
    below(longest, 35);
    below(longest - shortest, Math.max(3, shortest / 2));
  }

  async test_the_deadline_covers_the_wait() {
    const { statuses, longest } = await this.ask(4, { ReportsServer__Limits__RequestTimeout: "00:00:03" });
    for (const status of statuses) includes([401, 504], status);
    below(longest, 3 + 4);
  }
}
