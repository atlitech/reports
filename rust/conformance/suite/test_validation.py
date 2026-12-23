"""Which bodies are conversion requests, and the 400, 413, and 415 of those that are not."""

from . import pdf
from .case import NOT_A_REQUEST, Case, deviates, either
from .server import encode, json_headers

HTML = '"html":"<title>ok</title>"'
INVALID_SIZE = "paperWidth and paperHeight must be set together, in inches, and be greater than zero."


def options(text):
    return "{%s,\"options\":{%s}}" % (HTML, text)


# Body, and where the parser reports the problem.
MALFORMED = {
    "white space": (" ", "$"),
    "not JSON": ("not json", "$"),
    "an array": ("[]", "$"),
    "a number": ("5", "$"),
    "a string": ('"x"', "$"),
    "no html": ("{}", "$"),
    "no html, only options": ('{"options":{"paperSize":"a4"}}', "$"),
    "a second value": ("{%s}{}" % HTML, "$"),
    "text after the value": ("{%s}x" % HTML, "$"),
    "a trailing comma": ("{%s,}" % HTML, "$"),
    "a comment": ("{/**/%s}" % HTML, "$"),
    "single quotes": ("{'html':'x'}", "$"),
    "html as a number": ('{"html":5}', "$.html"),
    "html as an array": ('{"html":["x"]}', "$.html"),
    "html as an object": ('{"html":{}}', "$.html"),
    "html as a boolean": ('{"html":true}', "$.html"),
    "a raw line break in a string": ('{"html":"a\nb"}', "$.html"),
    "an unknown escape": ('{"html":"\\q"}', "$.html"),
    "a short unicode escape": ('{"html":"\\u12"}', "$.html"),
    "a lone high surrogate": ('{"html":"\\ud800"}', "$.html"),
    "surrogates in the wrong order": ('{"html":"\\udc00\\ud800"}', "$.html"),
    "invalid UTF-8": (b'{"html":"\xff\xfe"}', "$.html"),
    "options as an array": ("{%s,\"options\":[]}" % HTML, "$.options"),
    "options as a string": ("{%s,\"options\":\"a4\"}" % HTML, "$.options"),
    "margins as a number": (options('"margins":1'), "$.options.margins"),
    "a margin as a boolean": (options('"margins":{"top":true}'), "$.options.margins.top"),
    "a number as text": (options('"scale":"large"'), "$.options.scale"),
    "a number as a boolean": (options('"scale":true'), "$.options.scale"),
    "a leading zero": (options('"scale":01'), "$.options.scale"),
    "a plus sign": (options('"scale":+1'), "$.options.scale"),
    "a bare NaN": (options('"scale":NaN'), "$.options.scale"),
    "a boolean as text": (options('"printBackground":"true"'), "$.options.printBackground"),
    "a boolean as a number": (options('"displayHeaderFooter":1'), "$.options.displayHeaderFooter"),
    "text as a number": (options('"orientation":5'), "$.options.orientation"),
    "page ranges as a number": (options('"pageRanges":5'), "$.options.pageRanges"),
    "a signal as a number": (options('"waitForSignal":5'), "$.options.waitForSignal"),
    "a timeout as text": (options('"waitTimeoutSeconds":"soon"'), "$.options.waitTimeoutSeconds"),
    "html twice": ('{"html":"a","html":"b"}', "$.html"),
    "html twice in another case": ('{"html":"a","Html":"b"}', "$.Html"),
    "options twice": ('{%s,"options":{},"OPTIONS":{}}' % HTML, "$.OPTIONS"),
    "an option twice": (options('"scale":1,"scale":2'), "$.options.scale"),
    "an option twice, once null": (options('"scale":null,"Scale":2'), "$.options.Scale"),
    "a margin twice": (options('"margins":{"top":1,"TOP":1}'), "$.options.margins.TOP"),
    "nesting deeper than 64": ('{%s,"x":%s%s}' % (HTML, "[" * 64, "]" * 64), "$.x"),
}
VALID = {
    "only html": "{%s}" % HTML,
    "null options": "{%s,\"options\":null}" % HTML,
    "empty options": options(""),
    "null and empty margins": options('"margins":null'),
    "an unknown member": '{%s,"extra":{"a":[1,{"b":null}],"c":1.5e-3}}' % HTML,
    "an unknown option": options('"extra":[true]'),
    "white space around": " \r\n\t{ %s }\n\n" % HTML,
    "an escaped member name": '{"h\\u0074ml":"<title>ok</title>"}',
    "escaped slashes": '{"html":"<title>ok<\\/title>"}',
    "an exponent": options('"scale":1E0'),
    "nesting of 64": '{%s,"x":%s%s}' % (HTML, "[" * 63, "]" * 63),
    "a byte order mark": b"\xef\xbb\xbf" + encode("{%s}" % HTML),
}


class BodyTests(Case):
    env = {}

    def assert_ok(self, response, title="ok"):
        self.assert_converted(response)
        self.assertEqual(pdf.Pdf(response.body).title, title)

    def test_a_body_that_is_not_a_request(self):
        for label, (body, _) in MALFORMED.items():
            with self.subTest(label):
                response = self.server.post(body)
                self.assertEqual((response.status, response.media_type), (400, "application/problem+json"))
                problem = response.json()
                self.assertEqual((problem["kind"], problem["detail"]), ("InvalidRequest", NOT_A_REQUEST))

    def test_the_problem_names_where_the_parser_stopped(self):
        # Apart from the test above, so that an implementation that only differs here says so.
        for label, (body, path) in MALFORMED.items():
            with self.subTest(label):
                self.assert_problem(
                    self.server.post(body), 400, "InvalidRequest", "One or more validation errors occurred.",
                    NOT_A_REQUEST, errors=[path],
                )

    def test_an_empty_or_null_body(self):
        for label, body, content_type in (
            ("null", "null", "application/json"), ("empty", "", "application/json"), ("empty, no type", "", None),
        ):
            with self.subTest(label):
                response = self.server.post(body, content_type=content_type)
                self.assert_problem(response, 400, "InvalidRequest", "Bad Request", NOT_A_REQUEST)
        response = self.server.request("POST", "/convert")
        self.assert_problem(response, 400, "InvalidRequest", "Bad Request", NOT_A_REQUEST)

    def test_unusual_but_valid_bodies(self):
        for label, body in VALID.items():
            with self.subTest(label):
                self.assert_ok(self.server.post(body))

    @deviates("repeated unknown members")
    def test_an_unknown_member_may_repeat(self):
        for body in ('{%s,"x":1,"x":2}' % HTML, '{%s,"x":1,"X":{"a":1,"a":2}}' % HTML, options('"x":1,"x":1')):
            with self.subTest(body):
                self.assert_ok(self.server.post(body))

    def test_surrogate_pairs_and_control_characters(self):
        self.assert_ok(self.server.post('{"html":"<title>\\ud83d\\ude00</title>"}'), "\U0001f600")
        self.assert_ok(self.server.post('{"html":"<title>a\\u0000b</title>"}'), "a\ufffdb")
        self.assert_ok(self.server.post('{"html":"<title>\\u00e9</title>"}'), "é")

    def test_blank_html(self):
        for html in ("null", '""', '"  "', '"\\r\\n\\t"', '"\\u00a0\\u2003\\u3000"'):
            with self.subTest(html):
                self.assert_invalid(self.server.post('{"html":%s}' % html), "HTML content is required.")

    def test_invisible_characters_are_not_blank(self):
        for html in ("\u200b", "\ufeff"):
            with self.subTest(ascii(html)):
                self.assert_converted(self.server.convert(html))

    def test_unknown_names(self):
        for value in ("sideways", "", " portrait", "portrait ", "<b>é \"q\""):
            with self.subTest(orientation=value):
                self.assert_invalid(
                    self.server.convert("<p>x", orientation=value),
                    f"Unknown orientation '{value}'. Use portrait or landscape.",
                )
        for value in ("tabloid", "", "a5", "A 4"):
            with self.subTest(paperSize=value):
                self.assert_invalid(
                    self.server.convert("<p>x", paperSize=value),
                    f"Unknown paper size '{value}'. "
                    "Use letter, legal, a4, or a3, or set paperWidth and paperHeight.",
                )

    def test_incomplete_or_impossible_custom_sizes(self):
        for text in (
            '"paperWidth":5', '"paperHeight":5', '"paperWidth":0,"paperHeight":5', '"paperWidth":5,"paperHeight":0',
            '"paperWidth":-1,"paperHeight":5', '"paperWidth":null,"paperHeight":5', '"paperWidth":"NaN","paperHeight":5',
            '"paperSize":"a4","paperWidth":5',
        ):
            with self.subTest(text):
                self.assert_invalid(self.server.post(options(text)), INVALID_SIZE)

    def test_the_first_problem_is_reported(self):
        self.assert_invalid(self.server.convert(" ", orientation="x"), "HTML content is required.")
        unknown = "Unknown orientation 'x'. Use portrait or landscape."
        self.assert_invalid(self.server.convert("x", paperSize="x", orientation="x", waitForSignal=""), unknown)
        # An unknown name is refused even where a custom size would override it.
        response = self.server.convert("x", paperSize="x", paperWidth=5, paperHeight=5)
        self.assertEqual(response.status, 400)


class ContentTypeTests(Case):
    env = {}

    def assert_unsupported(self, response):
        self.assert_problem(
            response, 415, "InvalidRequest", "Unsupported Media Type",
            "The request body must be JSON, sent with Content-Type: application/json.",
        )

    def test_other_media_types(self):
        for content_type in (
            None, "", "text/plain", "text/json", "application/jsonp", "application/xml", "json", "*/*",
            "application/*", "application/x-www-form-urlencoded", "multipart/form-data; boundary=x",
            "application/json, text/plain",
        ):
            with self.subTest(content_type):
                self.assert_unsupported(self.server.post("{%s}" % HTML, content_type=content_type))

    def test_parameters_and_letter_case(self):
        for content_type in (
            "application/json", "APPLICATION/JSON", "application/json; charset=utf-8", "application/json;charset=UTF-8",
            "application/json; profile=x", 'application/json; charset=utf-8; v="1"', "application/json;",
        ):
            with self.subTest(content_type):
                self.assert_converted(self.server.post("{%s}" % HTML, content_type=content_type))

    @deviates("other JSON media types")
    def test_types_with_a_json_suffix(self):
        for content_type in ("application/vnd.api+json", "application/problem+json"):
            with self.subTest(content_type):
                self.assert_converted(self.server.post("{%s}" % HTML, content_type=content_type))

    def test_other_charsets_are_decoded(self):
        body = '{"html":"<title>é</title>"}'
        for charset, encoding in (("utf-16", "utf-16-le"), ("iso-8859-1", "latin-1"), ("us-ascii", None)):
            with self.subTest(charset):
                data = body.encode(encoding) if encoding else body.replace("é", "e").encode()
                response = self.server.post(data, content_type=f"application/json; charset={charset}")
                self.assert_converted(response)
                self.assertEqual(pdf.Pdf(response.body).title, "é" if encoding else "e")

    def assert_server_error(self, response):
        self.assert_problem(response, 500, "RenderFailed", "Internal Server Error")

    def test_unknown_and_quoted_charsets(self):
        for charset, assertion in (
            ("bogus", self.assert_unsupported), ("utf-7", self.assert_unsupported), ('"utf-8"', self.assert_converted),
        ):
            with self.subTest(charset):
                expected = either(
                    rust=assertion, dotnet=self.assert_server_error,
                    because="An unknown charset is the client's mistake, and a quoted one is none.",
                )
                expected(self.server.post("{%s}" % HTML, content_type=f"application/json; charset={charset}"))

    def test_utf_16_without_a_charset(self):
        response = self.server.post("{%s}".encode("utf-16-le"))
        self.assertEqual(response.status, 400)

    def test_the_content_type_is_checked_before_the_body(self):
        self.assert_unsupported(self.server.post("not json", content_type="text/plain"))


class BodyLimitTests(Case):
    """The transport's limit; admission's own is in test_admission."""

    env = {"Kestrel__Limits__MaxRequestBodySize": 500}

    def assert_too_large(self, response):
        self.assert_problem(
            response, 413, "InvalidRequest", "Content Too Large", "The request body is larger than the server accepts."
        )

    def body(self, size):
        text = '{"html":"%s"}'
        return encode(text % ("x" * (size - len(text) + 2)))

    def test_the_limit_is_inclusive(self):
        self.assertEqual(len(self.body(500)), 500)
        self.assert_converted(self.server.post(self.body(500)))
        self.assert_too_large(self.server.post(self.body(501)))

    def test_a_chunked_body_is_cut_off_at_the_limit(self):
        for size, status in ((400, 200), (900, 413)):
            with self.subTest(size), self.server.connect() as connection:
                headers = json_headers("application/json", [("Transfer-Encoding", "chunked")])
                connection.send_head("POST", "/convert", headers)
                body = self.body(size)
                for start in range(0, size, 200):
                    connection.send_chunk(body[start:start + 200])
                connection.end_chunks()
                response = connection.read_response()
                self.assertEqual(response.status, status, response)
                if status == 413:
                    self.assert_too_large(response)

    def test_a_body_declared_too_large_is_refused_unread(self):
        with self.server.connect(timeout=20) as connection:
            connection.send_head("POST", "/convert", json_headers("application/json", [("Content-Length", "100000000")]))
            self.assert_too_large(connection.read_response())
