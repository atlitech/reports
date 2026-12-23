/** Paths, methods, and problem details for requests that reach no endpoint. */

import { differs, equal, matches } from "./assert.ts";
import { assertConverted, assertProblem, Case, deviates, either, INVALID, NOT_A_REQUEST, TRACE_ID } from "./case.ts";
import type { Headers, Response } from "./http.ts";
import { range } from "./tools.ts";

export class RouteTests extends Case {
  override env = {};

  assertNotFound(response: Response) {
    assertProblem(response, 404, "InvalidRequest", "Not Found");
  }

  async test_unknown_paths() {
    for (const [method, path] of [
      ["GET", "/"], ["GET", "/nowhere"], ["POST", "/nowhere"], ["OPTIONS", "/nowhere"], ["DELETE", "/x/y"],
      ["GET", "/health"], ["GET", "/health/other"], ["GET", "/openapi"], ["GET", "/openapi/v1"],
      ["GET", "/openapi/v1.yaml"], ["POST", "//convert"], ["POST", "/convert/x"], ["GET", "/favicon.ico"],
    ] as const)
      await this.part(`${method} ${path}`, async () => {
        this.assertNotFound(await this.server.request(method, path, { body: method === "POST" ? Buffer.alloc(0) : undefined }));
      });
  }

  async test_deleting_tenants_needs_gateway_mode() {
    this.assertNotFound(await this.server.request("DELETE", "/tenants/acme"));
  }

  async test_other_methods_on_convert() {
    for (const method of ["GET", "PUT", "PATCH", "DELETE", "OPTIONS"])
      await this.part(method, async () => {
        const response = await this.server.request(method, "/convert");
        assertProblem(response, 405, "InvalidRequest", "Method Not Allowed");
        equal(response.header("allow"), "POST");
      });
  }

  async test_other_methods_on_the_openapi_document() {
    for (const method of ["POST", "DELETE", "OPTIONS"])
      await this.part(method, async () => {
        const response = await this.server.request(method, "/openapi/v1.json");
        assertProblem(response, 405, "InvalidRequest", "Method Not Allowed");
        equal(response.header("allow"), "GET");
      });
  }

  async test_head_answers_without_a_body() {
    for (const [path, status] of [
      ["/convert", 405], ["/openapi/v1.json", 405], ["/nowhere", 404],
      ["/health/live", 200], ["/health/ready", 200], ["/health/details", 200],
    ] as const) {
      await this.part(path, async () => {
        const connection = this.closing(this.server.connect());
        connection.sendRequest("HEAD", path);
        equal((await connection.readResponse(true)).status, status);
        // Had the server sent a body, the next answer would not parse.
        connection.sendRequest("GET", "/health/live");
        equal((await connection.readResponse()).json(), { status: "Healthy" });
      });
    }
  }

  async test_health_endpoints_answer_any_method() {
    for (const method of ["POST", "PUT", "DELETE", "OPTIONS"])
      await this.part(method, async () => {
        const response = await this.server.request(method, "/health/live");
        equal([response.status, response.json()], [200, { status: "Healthy" }]);
      });
  }

  async test_paths_ignore_letter_case_a_final_slash_and_the_query() {
    for (const path of ["/Convert", "/CONVERT/", "/convert/", "/convert?a=b", "/conver%74"])
      await this.part(path, async () => assertConverted(await this.server.post({ html: "<p>x" }, [], { path })));
    for (const path of ["/HEALTH/Live", "/health/live/", "/health/live?x", "/OpenAPI/V1.json"])
      await this.part(path, async () => equal((await this.server.get(path)).status, 200));
  }

  async test_trace_ids_are_unique_and_follow_the_callers_trace() {
    const [first, second] = await Promise.all(range(2).map(async (_) => (await this.server.get("/nowhere")).json().traceId));
    differs(first.split("-")[1], second.split("-")[1]);
    const trace = "0af7651916cd43dd8448eb211c80319c";
    const parent = `00-${trace}-b7ad6b7169203331-01`;
    const got = (await this.server.get("/nowhere", [["traceparent", parent]])).json().traceId;
    matches(got, TRACE_ID);
    equal(got.split("-")[1], trace);
    differs(got.split("-")[2], "b7ad6b7169203331");
  }

  @deviates("an unknown OpenAPI document")
  async test_an_unknown_openapi_document() {
    const response = await this.server.get("/openapi/v2.json");
    equal([response.status, response.mediaType], [404, "text/plain"]);
    equal(String(response.body), "No OpenAPI document with the name 'v2' was found.");
  }
}

/** Problem details when the caller accepts only something else, such as the PDF it asked for. */
export class AcceptTests extends Case {
  override env = {};
  readonly ALWAYS = "Every error is documented as problem details with a trace ID, whatever the caller accepts.";

  async test_errors_outside_the_endpoint() {
    const unsupported = "The request body must be JSON, sent with Content-Type: application/json.";
    for (const accept of ["application/pdf", "text/html"]) {
      const headers: Headers = [["Accept", accept]];
      for (const [response, status, title, detail] of [
        [await this.server.get("/nowhere", headers), 404, "Not Found", undefined],
        [await this.server.post("{}", headers, { type: "text/plain" }), 415, "Unsupported Media Type", unsupported],
      ] as const)
        await this.part({ accept, status }, () =>
            either({
              rust: () => assertProblem(response, status, "InvalidRequest", title, detail),
              dotnet: () => this.assertPlainText(response, status), because: this.ALWAYS,
            })());
      await this.part({ accept, status: 400 }, async () => {
        const response = await this.server.post("{", headers);
        either({ rust: () => equal([response.status, response.json().detail], [400, NOT_A_REQUEST]),
          dotnet: () => this.assertPlainText(response, 400), because: this.ALWAYS }
        )();
      });
    }
  }

  assertPlainText(response: Response, status: number) {
    equal([response.status, response.mediaType], [status, "text/plain"]);
    matches(String(response.body), new RegExp(`^Status Code: ${status}; [A-Z][A-Za-z ]+$`));
  }

  async test_errors_of_the_endpoint() {
    const response = await this.server.convert(" ", {}, [["Accept", "application/pdf"]]);
    equal([response.status, response.mediaType], [400, "application/problem+json"]);
    const { traceId, type, ...problem } = response.json();
    equal(traceId !== undefined, either({ rust: true, dotnet: false, because: this.ALWAYS }));
    matches(type, /rfc9110/);
    equal(problem, {
      title: INVALID, status: 400, detail: "HTML content is required.", kind: "InvalidRequest",
    });
  }

  async test_ranges_that_include_json_get_problem_details() {
    for (const accept of ["*/*", "application/*", "application/json", "application/problem+json",
      "application/pdf, application/problem+json;q=0.5", "application/pdf, */*;q=0.1"])
    await this.part(accept, async () => {
      assertProblem(await this.server.get("/nowhere", [["Accept", accept]]), 404, "InvalidRequest", "Not Found");
    });
  }
}
