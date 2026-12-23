/** The OpenAPI document, against documents recorded from the .NET server with run.ts --record. */

import { join } from "node:path";
import { equal, matches, ok } from "./assert.ts";
import { apiKeys, Case, CONVERT, DIAGNOSTICS, key } from "./case.ts";
import type { Headers } from "./http.ts";
import { Issuer } from "./issuer.ts";
import { type Env, target } from "./server.ts";
import { gatewayEnv, provisioningEnv, Records } from "./test_gateway.ts";

const GOLDEN = join(import.meta.dir, "../golden");

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null && !Array.isArray(value);

export class OpenApiTests extends Case {
  async check(name: string, env: Env, headers?: Headers, mounts?: [string, string][]) {
    const server = await this.serve(env, { mounts, ready: false });
    const response = await server.get("/openapi/v1.json", headers);
    equal([response.status, response.mediaType], [200, "application/json"], response);
    // What varies: the release, and the address the caller used.
    const answer = response.json();
    const { version, ...info } = answer.info;
    const { servers, ...document } = { ...answer, info };
    matches(version, /^\d+\.\d+\.\d+(-[\w.]+)?$/);
    equal(servers, [{ url: `http://${server.address.host}:${server.address.port}` }]);
    const golden = Bun.file(join(GOLDEN, `openapi-${name}.json`));
    if (target.record) await golden.write(`${JSON.stringify(document, null, 1)}\n`);
    await this.compare(await golden.json(), document, "$");
  }

  /** Reports each difference by its place, instead of one long diff. */
  async compare(golden: unknown, actual: unknown, path: string) {
    if (isRecord(golden) && isRecord(actual)) {
      for (const name of new Set([...Object.keys(golden), ...Object.keys(actual)])) {
        const place = `${path}.${name}`;
        if (name in golden && name in actual) await this.compare(golden[name], actual[name], place);
        else await this.part(place, () => ok(false, name in golden ? "missing" : "not in the golden document"));
      }
    } else if (Array.isArray(golden) && Array.isArray(actual) && /\.(required|type)$/.test(path)) {
      await this.part(path, () => equal(golden.toSorted(), actual.toSorted())); // sets, by their meaning
    } else if (Array.isArray(golden) && Array.isArray(actual) && golden.length === actual.length) {
      for (const [index, item] of golden.entries()) await this.compare(item, actual[index], `${path}[${index}]`);
    } else {
      await this.part(path, () => equal(golden, actual));
    }
  }

  async test_without_authentication() {
    await this.check("anonymous", {});
  }

  async test_with_api_keys() {
    await this.check("api-key", apiKeys(["a", "a", [CONVERT, DIAGNOSTICS]]), key("a"));
  }

  async test_with_access_tokens() {
    const issuer = await Issuer.open();
    this.cleanup(() => issuer.close());
    const token = await issuer.token({ roles: [DIAGNOSTICS] });
    await this.check("jwt", issuer.env, [["Authorization", `Bearer ${token}`]], issuer.mounts);
  }

  async test_of_a_gateway() {
    const env = gatewayEnv({ acme: { Url: "http://renderer.test" } }, { app: ["acme"] }, {}, [CONVERT, DIAGNOSTICS]);
    await this.check("gateway", env, key("app"));
  }

  async test_of_a_gateway_that_provisions() {
    const records = new Records();
    this.cleanup(() => records.close());
    const env = gatewayEnv(records, { app: ["my-"] }, {}, [CONVERT, DIAGNOSTICS]);
    await this.check("provisioning", { ...env, ...provisioningEnv("http://provisioner.test") }, key("app"));
  }

  async test_the_address_is_the_one_the_caller_used() {
    const server = await this.serve({});
    const document = (await server.get("/openapi/v1.json", [["Host", "reports.example:9000"]])).json();
    equal(document.servers, [{ url: "http://reports.example:9000" }]);
  }
}
