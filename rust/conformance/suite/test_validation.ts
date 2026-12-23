/** Which bodies are conversion requests, and the 400, 413, and 415 of those that are not. */

import { equal } from "./assert.ts";
import { assertConverted, assertInvalid, assertProblem, Case, deviates, either, NOT_A_REQUEST } from "./case.ts";
import type { Headers, Response } from "./http.ts";
import { Pdf } from "./pdf.ts";
import { encode, jsonHeaders } from "./server.ts";
import { range } from "./tools.ts";

const HTML = '"html":"<title>ok</title>"';
const INVALID_SIZE = "paperWidth and paperHeight must be set together, in inches, and be greater than zero.";

function options(text: string) {
  return `{${HTML},"options":{${text}}}`;
}

// Body, and where the parser reports the problem.
const MALFORMED: Record<string, readonly [body: string | Buffer, path: string]> = {
  "white space": [" ", "$"],
  "not JSON": ["not json", "$"],
  "an array": ["[]", "$"],
  "a number": ["5", "$"],
  "a string": ['"x"', "$"],
  "no html": ["{}", "$"],
  "no html, only options": ['{"options":{"paperSize":"a4"}}', "$"],
  "a second value": [`{${HTML}}{}`, "$"],
  "text after the value": [`{${HTML}}x`, "$"],
  "a trailing comma": [`{${HTML},}`, "$"],
  "a comment": [`{/**/${HTML}}`, "$"],
  "single quotes": ["{'html':'x'}", "$"],
  "html as a number": ['{"html":5}', "$.html"],
  "html as an array": ['{"html":["x"]}', "$.html"],
  "html as an object": ['{"html":{}}', "$.html"],
  "html as a boolean": ['{"html":true}', "$.html"],
  "a raw line break in a string": [`{"html":"a\nb"}`, "$.html"],
  "an unknown escape": ['{"html":"\\q"}', "$.html"],
  "a short unicode escape": ['{"html":"\\u12"}', "$.html"],
  "a lone high surrogate": ['{"html":"\\ud800"}', "$.html"],
  "surrogates in the wrong order": ['{"html":"\\udc00\\ud800"}', "$.html"],
  "invalid UTF-8": [Buffer.from('{"html":"\u00ff\u00fe"}', "latin1"), "$.html"],
  "options as an array": [`{${HTML},"options":[]}`, "$.options"],
  "options as a string": [`{${HTML},"options":"a4"}`, "$.options"],
  "margins as a number": [options('"margins":1'), "$.options.margins"],
  "a margin as a boolean": [options('"margins":{"top":true}'), "$.options.margins.top"],
  "a number as text": [options('"scale":"large"'), "$.options.scale"],
  "a number as a boolean": [options('"scale":true'), "$.options.scale"],
  "a leading zero": [options('"scale":01'), "$.options.scale"],
  "a plus sign": [options('"scale":+1'), "$.options.scale"],
  "a bare NaN": [options('"scale":NaN'), "$.options.scale"],
  "a boolean as text": [options('"printBackground":"true"'), "$.options.printBackground"],
  "a boolean as a number": [options('"displayHeaderFooter":1'), "$.options.displayHeaderFooter"],
  "text as a number": [options('"orientation":5'), "$.options.orientation"],
  "page ranges as a number": [options('"pageRanges":5'), "$.options.pageRanges"],
  "a signal as a number": [options('"waitForSignal":5'), "$.options.waitForSignal"],
  "a timeout as text": [options('"waitTimeoutSeconds":"soon"'), "$.options.waitTimeoutSeconds"],
  "html twice": ['{"html":"a","html":"b"}', "$.html"],
  "html twice in another case": ['{"html":"a","Html":"b"}', "$.Html"],
  "options twice": [`{${HTML},"options":{},"OPTIONS":{}}`, "$.OPTIONS"],
  "an option twice": [options('"scale":1,"scale":2'), "$.options.scale"],
  "an option twice, once null": [options('"scale":null,"Scale":2'), "$.options.Scale"],
  "a margin twice": [options('"margins":{"top":1,"TOP":1}'), "$.options.margins.TOP"],
  "nesting deeper than 64": [`{${HTML},"x":${"[".repeat(64)}${"]".repeat(64)}}`, "$.x"],
};
const VALID: Record<string, string> = {
  "only html": `{${HTML}}`,
  "null options": `{${HTML},"options":null}`,
  "empty options": options(""),
  "null and empty margins": options('"margins":null'),
  "an unknown member": `{${HTML},"extra":{"a":[1,{"b":null}],"c":1.5e-3}}`,
  "an unknown option": options('"extra":[true]'),
  "white space around": ` \r\n\t{ ${HTML} }\n\n`,
  "an escaped member name": '{"h\\u0074ml":"<title>ok</title>"}',
  "escaped slashes": '{"html":"<title>ok<\\/title>"}',
  "an exponent": options('"scale":1E0'),
  "nesting of 64": `{${HTML},"x":${"[".repeat(63)}${"]".repeat(63)}}`,
  "a byte order mark": "\ufeff" + `{${HTML}}`,
};

export class BodyTests extends Case {
  override env = {};

  assertOk(response: Response, title: string = "ok") {
    assertConverted(response);
    equal(new Pdf(response.body).title, title);
  }

  async test_a_body_that_is_not_a_request() {
    await this.each(MALFORMED, async ([body, _]) => {
      const response = await this.server.post(body);
      equal([response.status, response.mediaType], [400, "application/problem+json"]);
      const problem = response.json();
      equal([problem.kind, problem.detail], ["InvalidRequest", NOT_A_REQUEST]);
    });
  }

  async test_the_problem_names_where_the_parser_stopped() {
    // Apart from the test above, so that an implementation that only differs here says so.
    await this.each(MALFORMED, async ([body, path]) => {
      assertProblem(
        await this.server.post(body), 400, "InvalidRequest", "One or more validation errors occurred.",
        NOT_A_REQUEST, { errors: [path] }
      );
    });
  }

  async test_an_empty_or_null_body() {
    for (const [label, body, contentType] of [
      ["null", "null", "application/json"], ["empty", "", "application/json"], ["empty, no type", "", null],
    ] as const)
      await this.part(label, async () => {
        const response = await this.server.post(body, [], { type: contentType });
        assertProblem(response, 400, "InvalidRequest", "Bad Request", NOT_A_REQUEST);
      });
    const response = await this.server.request("POST", "/convert");
    assertProblem(response, 400, "InvalidRequest", "Bad Request", NOT_A_REQUEST);
  }

  async test_unusual_but_valid_bodies() {
    await this.each(VALID, async (body) => this.assertOk(await this.server.post(body)));
  }

  @deviates("repeated unknown members")
  async test_an_unknown_member_may_repeat() {
    for (const body of [`{${HTML},"x":1,"x":2}`, `{${HTML},"x":1,"X":{"a":1,"a":2}}`, options('"x":1,"x":1')])
      await this.part(body, async () => this.assertOk(await this.server.post(body)));
  }

  async test_surrogate_pairs_and_control_characters() {
    this.assertOk(await this.server.post('{"html":"<title>\\ud83d\\ude00</title>"}'), "\u{1f600}");
    this.assertOk(await this.server.post('{"html":"<title>a\\u0000b</title>"}'), "a\ufffdb");
    this.assertOk(await this.server.post('{"html":"<title>\\u00e9</title>"}'), "é");
  }

  async test_blank_html() {
    for (const html of ["null", '""', '"  "', '"\\r\\n\\t"', '"\\u00a0\\u2003\\u3000"'])
      await this.part(html, async () => assertInvalid(await this.server.post(`{"html":${html}}`), "HTML content is required."));
  }

  async test_invisible_characters_are_not_blank() {
    for (const html of ["\u200b", "\ufeff"])
      await this.part(JSON.stringify(html), async () => assertConverted(await this.server.convert(html)));
  }

  async test_unknown_names() {
    for (const value of ["sideways", "", " portrait", "portrait ", '<b>é "q"'])
      await this.part({ orientation: value }, async () => {
        assertInvalid(
          await this.server.convert("<p>x", { orientation: value }),
          `Unknown orientation '${value}'. Use portrait or landscape.`,
        );
      });
    for (const value of ["tabloid", "", "a5", "A 4"])
      await this.part({ paperSize: value }, async () => {
        assertInvalid(
          await this.server.convert("<p>x", { paperSize: value }),
          `Unknown paper size '${value}'. ` +
            "Use letter, legal, a4, or a3, or set paperWidth and paperHeight.",
        );
      });
  }

  async test_incomplete_or_impossible_custom_sizes() {
    for (const text of [
      '"paperWidth":5', '"paperHeight":5', '"paperWidth":0,"paperHeight":5', '"paperWidth":5,"paperHeight":0',
      '"paperWidth":-1,"paperHeight":5', '"paperWidth":null,"paperHeight":5', '"paperWidth":"NaN","paperHeight":5',
      '"paperSize":"a4","paperWidth":5',
    ])
    await this.part(text, async () => assertInvalid(await this.server.post(options(text)), INVALID_SIZE));
  }

  async test_the_first_problem_is_reported() {
    assertInvalid(await this.server.convert(" ", { orientation: "x" }), "HTML content is required.");
    const unknown = "Unknown orientation 'x'. Use portrait or landscape.";
    assertInvalid(await this.server.convert("x", { paperSize: "x", orientation: "x", waitForSignal: "" }), unknown);
    // An unknown name is refused even where a custom size would override it.
    const response = await this.server.convert("x", { paperSize: "x", paperWidth: 5, paperHeight: 5 });
    equal(response.status, 400);
  }
}

export class ContentTypeTests extends Case {
  override env = {};

  assertUnsupported(response: Response) {
    assertProblem(
      response, 415, "InvalidRequest", "Unsupported Media Type",
      "The request body must be JSON, sent with Content-Type: application/json.",
    );
  }

  async test_other_media_types() {
    for (const contentType of [
      null, "", "text/plain", "text/json", "application/jsonp", "application/xml", "json", "*/*",
      "application/*", "application/x-www-form-urlencoded", "multipart/form-data; boundary=x",
      "application/json, text/plain",
    ])
    await this.part(contentType, async () => this.assertUnsupported(await this.server.post(`{${HTML}}`, [], { type: contentType })));
  }

  async test_parameters_and_letter_case() {
    for (const contentType of [
      "application/json", "APPLICATION/JSON", "application/json; charset=utf-8", "application/json;charset=UTF-8",
      "application/json; profile=x", 'application/json; charset=utf-8; v="1"', "application/json;",
    ])
    await this.part(contentType, async () => assertConverted(await this.server.post(`{${HTML}}`, [], { type: contentType })));
  }

  @deviates("other JSON media types")
  async test_types_with_a_json_suffix() {
    for (const contentType of ["application/vnd.api+json", "application/problem+json"])
      await this.part(contentType, async () => assertConverted(await this.server.post(`{${HTML}}`, [], { type: contentType })));
  }

  async test_other_charsets_are_decoded() {
    const body = '{"html":"<title>é</title>"}';
    for (const [charset, encoding] of [["utf-16", "utf16le"], ["iso-8859-1", "latin1"], ["us-ascii", null]] as const)
      await this.part(charset, async () => {
        const data = encoding ? Buffer.from(body, encoding) : Buffer.from(body.replaceAll("é", "e"));
        const response = await this.server.post(data, [], { type: `application/json; charset=${charset}` });
        assertConverted(response);
        equal(new Pdf(response.body).title, encoding ? "é" : "e");
      });
  }

  assertServerError(response: Response) {
    assertProblem(response, 500, "RenderFailed", "Internal Server Error");
  }

  async test_unknown_and_quoted_charsets() {
    for (const [charset, assertion] of [
      ["bogus", this.assertUnsupported], ["utf-7", this.assertUnsupported], ['"utf-8"', assertConverted],
    ] as const)
      await this.part(charset, async () => {
        const expected = either({ rust: assertion, dotnet: this.assertServerError,
          because: "An unknown charset is the client's mistake, and a quoted one is none." });
        expected(await this.server.post(`{${HTML}}`, [], { type: `application/json; charset=${charset}` }));
      });
  }

  async test_utf_16_without_a_charset() {
    const response = await this.server.post(Buffer.from("{%s}", "utf16le"));
    equal(response.status, 400);
  }

  async test_the_content_type_is_checked_before_the_body() {
    this.assertUnsupported(await this.server.post("not json", [], { type: "text/plain" }));
  }
}

/** The transport's limit; admission's own is in test_admission. */
export class BodyLimitTests extends Case {
  override env = { Kestrel__Limits__MaxRequestBodySize: 500 };

  assertTooLarge(response: Response) {
    assertProblem(response, 413, "InvalidRequest", "Content Too Large", "The request body is larger than the server accepts.");
  }

  body(size: number) {
    const [start, end] = ['{"html":"', '"}'];
    return encode(start + "x".repeat(size - start.length - end.length) + end);
  }

  async test_the_limit_is_inclusive() {
    equal(this.body(500).length, 500);
    assertConverted(await this.server.post(this.body(500)));
    this.assertTooLarge(await this.server.post(this.body(501)));
  }

  async test_a_chunked_body_is_cut_off_at_the_limit() {
    for (const [size, status] of [[400, 200], [900, 413]] as const) {
      await this.part(size, async () => {
        const connection = this.closing(this.server.connect());
        const headers: Headers = jsonHeaders([["Transfer-Encoding", "chunked"]]);
        connection.sendHead("POST", "/convert", headers);
        const body = this.body(size);
        for (const start of range(0, size, 200)) connection.sendChunk(body.slice(start, start + 200));
        connection.endChunks();
        const response = await connection.readResponse();
        equal(response.status, status, response);
        if (status === 413) this.assertTooLarge(response);
      });
    }
  }

  async test_a_body_declared_too_large_is_refused_unread() {
    const connection = this.closing(this.server.connect(20));
    connection.sendHead("POST", "/convert", jsonHeaders([["Content-Length", "100000000"]]));
    this.assertTooLarge(await connection.readResponse());
    connection.close();
  }
}
