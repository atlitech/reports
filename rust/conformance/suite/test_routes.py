"""Paths, methods, and problem details for requests that reach no endpoint."""

import re

from .case import INVALID, NOT_A_REQUEST, TRACE_ID, Case, deviates, either


class RouteTests(Case):
    env = {}

    def assert_not_found(self, response):
        self.assert_problem(response, 404, "InvalidRequest", "Not Found")

    def test_unknown_paths(self):
        for method, path in (
            ("GET", "/"), ("GET", "/nowhere"), ("POST", "/nowhere"), ("OPTIONS", "/nowhere"), ("DELETE", "/x/y"),
            ("GET", "/health"), ("GET", "/health/other"), ("GET", "/openapi"), ("GET", "/openapi/v1"),
            ("GET", "/openapi/v1.yaml"), ("POST", "//convert"), ("POST", "/convert/x"), ("GET", "/favicon.ico"),
        ):
            with self.subTest(f"{method} {path}"):
                self.assert_not_found(self.server.request(method, path, body=b"" if method == "POST" else None))

    def test_deleting_tenants_needs_gateway_mode(self):
        self.assert_not_found(self.server.request("DELETE", "/tenants/acme"))

    def test_other_methods_on_convert(self):
        for method in ("GET", "PUT", "PATCH", "DELETE", "OPTIONS"):
            with self.subTest(method):
                response = self.server.request(method, "/convert")
                self.assert_problem(response, 405, "InvalidRequest", "Method Not Allowed")
                self.assertEqual(response.header("allow"), "POST")

    def test_other_methods_on_the_openapi_document(self):
        for method in ("POST", "DELETE", "OPTIONS"):
            with self.subTest(method):
                response = self.server.request(method, "/openapi/v1.json")
                self.assert_problem(response, 405, "InvalidRequest", "Method Not Allowed")
                self.assertEqual(response.header("allow"), "GET")

    def test_head_answers_without_a_body(self):
        for path, status in (
            ("/convert", 405), ("/openapi/v1.json", 405), ("/nowhere", 404),
            ("/health/live", 200), ("/health/ready", 200), ("/health/details", 200),
        ):
            with self.subTest(path), self.server.connect() as connection:
                connection.send_request("HEAD", path)
                self.assertEqual(connection.read_response(head=True).status, status)
                # Had the server sent a body, the next answer would not parse.
                connection.send_request("GET", "/health/live")
                self.assertEqual(connection.read_response().json(), {"status": "Healthy"})

    def test_health_endpoints_answer_any_method(self):
        for method in ("POST", "PUT", "DELETE", "OPTIONS"):
            with self.subTest(method):
                response = self.server.request(method, "/health/live")
                self.assertEqual((response.status, response.json()), (200, {"status": "Healthy"}))

    def test_paths_ignore_letter_case_a_final_slash_and_the_query(self):
        for path in ("/Convert", "/CONVERT/", "/convert/", "/convert?a=b", "/conver%74"):
            with self.subTest(path):
                self.assert_converted(self.server.post({"html": "<p>x"}, path=path))
        for path in ("/HEALTH/Live", "/health/live/", "/health/live?x", "/OpenAPI/V1.json"):
            with self.subTest(path):
                self.assertEqual(self.server.get(path).status, 200)

    def test_trace_ids_are_unique_and_follow_the_callers_trace(self):
        first, second = (self.server.get("/nowhere").json()["traceId"] for _ in range(2))
        self.assertNotEqual(first.split("-")[1], second.split("-")[1])
        trace = "0af7651916cd43dd8448eb211c80319c"
        parent = f"00-{trace}-b7ad6b7169203331-01"
        got = self.server.get("/nowhere", headers=[("traceparent", parent)]).json()["traceId"]
        self.assertRegex(got, TRACE_ID)
        self.assertEqual(got.split("-")[1], trace)
        self.assertNotEqual(got.split("-")[2], "b7ad6b7169203331")

    @deviates("an unknown OpenAPI document")
    def test_an_unknown_openapi_document(self):
        response = self.server.get("/openapi/v2.json")
        self.assertEqual((response.status, response.media_type), (404, "text/plain"))
        self.assertEqual(response.body, b"No OpenAPI document with the name 'v2' was found.")


class AcceptTests(Case):
    """Problem details when the caller accepts only something else, such as the PDF it asked for."""

    env = {}
    ALWAYS = "Every error is documented as problem details with a trace ID, whatever the caller accepts."

    def test_errors_outside_the_endpoint(self):
        unsupported = "The request body must be JSON, sent with Content-Type: application/json."
        for accept in ("application/pdf", "text/html"):
            headers = [("Accept", accept)]
            for response, *problem in (
                (self.server.get("/nowhere", headers), 404, "InvalidRequest", "Not Found"),
                (self.server.post("{}", headers, content_type="text/plain"), 415, "InvalidRequest",
                 "Unsupported Media Type", unsupported),
            ):
                with self.subTest(accept=accept, status=problem[0]):
                    either(
                        rust=lambda: self.assert_problem(response, *problem),
                        dotnet=lambda: self.assert_plain_text(response, problem[0]), because=self.ALWAYS,
                    )()
            with self.subTest(accept=accept, status=400):
                response = self.server.post("{", headers)
                either(
                    rust=lambda: self.assertEqual((response.status, response.json()["detail"]), (400, NOT_A_REQUEST)),
                    dotnet=lambda: self.assert_plain_text(response, 400), because=self.ALWAYS,
                )()

    def assert_plain_text(self, response, status):
        self.assertEqual((response.status, response.media_type), (status, "text/plain"))
        self.assertRegex(response.body, rb"\AStatus Code: %d; [A-Z][A-Za-z ]+\Z" % status)

    def test_errors_of_the_endpoint(self):
        response = self.server.convert(" ", headers=[("Accept", "application/pdf")])
        self.assertEqual((response.status, response.media_type), (400, "application/problem+json"))
        problem = response.json()
        self.assertEqual("traceId" in problem, either(rust=True, dotnet=False, because=self.ALWAYS))
        problem.pop("traceId", None)
        self.assertRegex(problem.pop("type"), re.compile("rfc9110"))
        self.assertEqual(problem, {
            "title": INVALID, "status": 400, "detail": "HTML content is required.", "kind": "InvalidRequest",
        })

    def test_ranges_that_include_json_get_problem_details(self):
        for accept in ("*/*", "application/*", "application/json", "application/problem+json",
                       "application/pdf, application/problem+json;q=0.5", "application/pdf, */*;q=0.1"):
            with self.subTest(accept):
                self.assert_problem(
                    self.server.get("/nowhere", [("Accept", accept)]), 404, "InvalidRequest", "Not Found"
                )
