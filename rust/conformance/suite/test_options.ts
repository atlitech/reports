/** The options' effect, read from the PDF itself. */

import { equal, excludes, includes, near, ok } from "./assert.ts";
import { assertConverted, assertInvalid, assertProblem, Case, deviates, either, FAILED } from "./case.ts";
import type { Response } from "./http.ts";
import type { Options } from "./server.ts";

const INCH = 72;
const MARGIN = 0.4 * INCH; // the default
// A red square of one inch in the corner of the content area: where it lands tells the margins, its
// size the scale.
const SQUARE = "<!DOCTYPE html><style>*{margin:0}div{position:absolute;left:0;top:0;width:96px;height:96px;" +
  "background:#f00}</style><div></div>";
const RED = "1 0 0";
const THREE_PAGES = "<!DOCTYPE html><title>pages</title><style>p{break-after:page}</style><p>one</p><p>two</p><p>three</p><p>four";

export class PdfOptionTests extends Case {
  override env = {};

  /** The page's size and where the square is: its left, top, and width, all in points. */
  async square(options: Options = {}) {
    const page = (await this.server.pdf(SQUARE, options)).page;
    const [square, ...others] = page.fills.filter(({ color }) => color === RED);
    ok(square && !others.length, Bun.inspect(page.fills));
    near(square.width, square.height, 0.2);
    return { size: page.size, square: [square.x, page.size[1] - square.y - square.height, square.width] };
  }

  assertSquare(actual: number[], expected: number[]) {
    equal(actual.length, expected.length);
    for (const [n, value] of actual.entries()) near(value, expected[n]!, 1.2); // Chromium rounds to its own pixels
  }

  async test_defaults() {
    const { size, square } = await this.square();
    equal(size, [612, 792]);
    this.assertSquare(square, [MARGIN, MARGIN, INCH]);
  }

  async test_null_options_are_the_defaults() {
    const names = [
      "orientation", "paperSize", "paperWidth", "paperHeight", "margins", "printBackground", "scale", "headerTemplate",
      "footerTemplate", "displayHeaderFooter", "pageRanges", "preferCSSPageSize", "generateTaggedPdf", "waitForSignal",
      "waitTimeoutSeconds",
    ];
    const { size, square } = await this.square(Object.fromEntries(names.map((name) => [name, null])));
    equal(size, [612, 792]);
    this.assertSquare(square, [MARGIN, MARGIN, INCH]);
  }

  async test_paper_sizes() {
    await this.each({
      letter: [612, 792], legal: [612, 1008], a4: [595.92, 841.92], a3: [841.92, 1191.12],
      Letter: [612, 792], LEGAL: [612, 1008], A4: [595.92, 841.92],
    }, async (expected, name) => equal((await this.square({ paperSize: name })).size, expected));
  }

  async test_a_custom_size_overrides_the_named_one() {
    equal((await this.square({ paperWidth: 5, paperHeight: 7.5 })).size, [360, 540]);
    equal((await this.square({ paperWidth: 5, paperHeight: 7.5, paperSize: "a4" })).size, [360, 540]);
  }

  async test_orientation() {
    for (const value of ["landscape", "Landscape", "LANDSCAPE"])
      await this.part(value, async () => equal((await this.square({ orientation: value })).size, [792, 612]));
    equal((await this.square({ orientation: "Portrait" })).size, [612, 792]);
    equal((await this.square({ orientation: "landscape", paperWidth: 5, paperHeight: 7.5 })).size, [540, 360]);
  }

  async test_margins() {
    this.assertSquare((await this.square({ margins: { top: 1, left: 2, bottom: 0, right: 0 } })).square, [2 * INCH, INCH, INCH]);
    this.assertSquare((await this.square({ margins: { top: 0, left: 0, bottom: 0, right: 0 } })).square, [0, 0, INCH]);
  }

  async test_an_omitted_margin_keeps_its_default() {
    for (const [margins, expected] of [
      [{}, [MARGIN, MARGIN]], [{ top: 1 }, [MARGIN, INCH]], [{ left: 1 }, [INCH, MARGIN]],
      [{ top: null, left: 1 }, [INCH, MARGIN]],
    ] as const)
      await this.part(margins, async () => this.assertSquare((await this.square({ margins })).square, [...expected, INCH]));
  }

  async test_right_and_bottom_margins() {
    // The square now sits in the opposite corner.
    const html = SQUARE.replaceAll("left:0;top:0", "right:0;top:calc(100vh - 96px)");
    const page = (await this.server.pdf(html, { margins: { top: 0, left: 0, right: 1, bottom: 0 } })).page;
    const { x, width } = page.fills.find(({ color }) => color === RED)!;
    near(x + width, 612 - INCH, 1);
    const lines = "<!DOCTYPE html><style>*{margin:0}</style>" + "<div style='height:1in'>x</div>".repeat(8);
    equal((await this.server.pdf(lines, { margins: { top: 1, bottom: 1 } })).pages.length, 1);
    equal((await this.server.pdf(lines, { margins: { top: 1, bottom: 3 } })).pages.length, 2);
  }

  async test_scale() {
    for (const [scale, side] of [[0.5, 36], [1, 72], [1.5, 108], [2, 144]] as const)
      await this.part(scale, async () => this.assertSquare((await this.square({ scale })).square, [MARGIN, MARGIN, side]));
  }

  async test_page_ranges() {
    await this.each({
      "2": ["two"], "1-2": ["one", "two"], "1, 3": ["one", "three"], " 2-3 ": ["two", "three"],
      "3-": ["three", "four"], "-2": ["one", "two"], "1,1-2": ["one", "two"], "2,1": ["one", "two"],
      "": ["one", "two", "three", "four"],
    }, async (expected, ranges) => {
      const document = await this.server.pdf(THREE_PAGES, { pageRanges: ranges });
      equal(document.pages.map((page) => page.text), expected);
    });
  }

  async test_unusual_page_ranges() {
    // The browser is lenient, and so must be whatever looks at the ranges before it.
    await this.each({
      "1,": ["one"], ",1": ["one"], "1,,2": ["one", "two"], "1 - 2": ["one", "two"], "\t2": ["two"], "1\n": ["one"],
      "2-2": ["two"], "3-99": ["three", "four"], "9,1": ["one"], "1,9": ["one"], "-99": ["one", "two", "three", "four"],
      "-": ["one", "two", "three", "four"], ",": ["one", "two", "three", "four"], " ": ["one", "two", "three", "four"],
    }, async (expected, ranges) => {
      equal((await this.server.pdf(THREE_PAGES, { pageRanges: ranges })).pages.map((page) => page.text), expected);
    });
  }

  async test_the_last_values_that_work() {
    for (const options of [
      { scale: 0.1 }, { scale: 2 }, { margins: { top: 5.5, bottom: 5.49 } },
      // The margins are those of the page as it is turned.
      { margins: { left: 9 }, orientation: "landscape" }, { margins: { top: 9 } },
      { paperWidth: 0.5, paperHeight: 0.5, margins: { top: 0, bottom: 0, left: 0, right: 0 } },
      { paperWidth: 910, paperHeight: 910 }, { margins: { top: 0.0 } },
    ] as const)
      await this.part(options, async () => assertConverted(await this.server.convert("<p>x", options)));
    // JSON.stringify would drop the sign.
    assertConverted(await this.server.post(
      '{"html":"<p>x","options":{"margins":{"left":8.5,"right":-0.0},"paperWidth":8.6,"paperHeight":5}}'));
  }

  async test_enormous_paper() {
    const response = await this.server.convert("<p>x", { paperWidth: 1000, paperHeight: 1000 });
    either({ rust: () => assertInvalid(response, /paper/), dotnet: () => assertConverted(response),
      because: "The Rust server has a limit of 910 inches, which is over four times what most readers open." })();
  }

  async test_css_page_size() {
    const html = SQUARE + "<style>@page{size:5in 6in}</style>";
    equal((await this.server.pdf(html)).page.size, [612, 792]);
    equal((await this.server.pdf(html, { preferCSSPageSize: false })).page.size, [612, 792]);
    equal((await this.server.pdf(html, { preferCSSPageSize: true })).page.size, [360, 432]);
    equal((await this.server.pdf(SQUARE, { preferCSSPageSize: true })).page.size, [612, 792]);
  }

  async test_print_background() {
    await this.square({ printBackground: true });
    excludes((await this.server.pdf(SQUARE, { printBackground: false })).page.colors, RED);
  }

  async test_header_and_footer() {
    const templates = {
      headerTemplate: "<div style='font-size:12px'>Top <span class=title></span></div>",
      footerTemplate: "<div style='font-size:12px'>Page <span class=pageNumber></span>" +
        " of <span class=totalPages></span></div>",
      margins: { top: 1, bottom: 1 },
    };
    const pages = (await this.server.pdf(THREE_PAGES, { displayHeaderFooter: true, ...templates })).pages;
    equal(pages.length, 4);
    for (const [n, page] of pages.entries()) {
      const inTop = page.spans.filter(({ y }) => y > 720).map(({ text }) => text).join("");
      const inBottom = page.spans.filter(({ y }) => y < 72).map(({ text }) => text).join("");
      equal([inTop, inBottom], ["Top pages", `Page ${n + 1} of 4`]);
    }
    for (const shown of [{}, { displayHeaderFooter: false }])
      await this.part(shown, async () => equal((await this.server.pdf(THREE_PAGES, { ...shown, ...templates })).page.text, "one"));
  }

  async test_only_a_header_or_only_a_footer() {
    const big = (text: string) => `<span style='font-size:12px'>${text}</span>`;
    let text = (await this.server.pdf("<title>t</title>x", { displayHeaderFooter: true, headerTemplate: big("HEAD"), footerTemplate: big("") })).text;
    includes(text, "HEAD");
    // Without a template, Chromium prints its own: date and title above, address and page below.
    text = (await this.server.pdf("<title>mytitle</title>x", { displayHeaderFooter: true, footerTemplate: big("FOOT") })).text;
    includes(text, "mytitle");
    includes(text, "FOOT");
    excludes(text, "1/1");
  }

  async test_tagging() {
    const html = "<!DOCTYPE html><html lang=en><title>t</title><h1>Head</h1><p>Text<table border=1>" +
      "<tr><th>A<th>B<tr><td>1<td>2</table>";
    for (const value of [{}, { generateTaggedPdf: null }, { generateTaggedPdf: true }])
      await this.part(value, async () => {
        const document = await this.server.pdf(html, value);
        ok(document.tagged);
        for (const role of ["H1", "P", "Table", "TR", "TH", "TD"]) includes(document.roles, role);
      });
    const document = await this.server.pdf(html, { generateTaggedPdf: false });
    ok(!document.tagged);
    equal(document.text, "HeadTextAB12");
  }

  async test_options_combine() {
    const page = (await this.server.pdf(THREE_PAGES, { orientation: "landscape", paperSize: "legal", pageRanges: "3", scale: 2, margins: { left: 1 }, generateTaggedPdf: false })).pages;
    equal(page.map((p) => p.text), ["three"]);
    equal(page[0]!.size, [1008, 612]);
    near(page[0]!.spans[0]!.x, INCH, 20);
  }

  @deviates("numbers as strings")
  async test_numbers_may_be_strings() {
    equal((await this.square({ paperWidth: "5", paperHeight: "7.5" })).size, [360, 540]);
    this.assertSquare((await this.square({ scale: "2" })).square, [MARGIN, MARGIN, 144]);
    this.assertSquare((await this.square({ margins: { top: "1" } })).square, [MARGIN, INCH, INCH]);
  }

  async test_member_names_match_in_any_letter_case() {
    const body = { HTML: SQUARE, Options: { PAPERSIZE: "legal", PreferCssPageSize: true, Margins: { TOP: 1 } } };
    assertConverted(await this.server.post(body));
  }
}

/** Values that cannot be printed with. */
export class RejectedOptionTests extends Case {
  override env = {};

  /** No document can be printed with these options. `names` is what a refusal should mention. */
  assertNeverWorks(response: Response, names: string, browserSays: string) {
    either({ rust: () => assertInvalid(response, new RegExp(names, "i")),
      dotnet: () => assertProblem(response, 500, "RenderFailed", FAILED, browserSays),
      because: "The mistake is the caller's, who learns nothing from a 500 and might try again." })();
  }

  async test_values_out_of_range() {
    const printing = "PDF generation failed: Page.printToPDF failed: ";
    const scale = ["scale", printing + "scale is outside of [0.1 - 2] range (-32602)"] as const;
    const empty = ["margin", printing + "invalid print parameters: content area is empty (-32602)"] as const;
    const syntax = ["page ?range", printing + "Page range syntax error (-32000)"] as const;
    const backwards = ["page ?range", printing + "Page range is invalid (start > end) (-32000)"] as const;
    for (const [options, [names, browserSays]] of [
      [{ scale: 0 }, scale], [{ scale: 0.0999 }, scale], [{ scale: 2.0001 }, scale], [{ scale: -1 }, scale],
      [{ margins: { top: -1 } }, ["margin", printing + "top margin is negative (-32602)"]],
      [{ margins: { top: 20 } }, empty], [{ margins: { top: 5.5, bottom: 5.5 } }, empty],
      [{ margins: { left: 8.5 } }, empty], [{ margins: { top: 9 }, orientation: "landscape" }, empty],
      [{ margins: { top: 12 }, preferCSSPageSize: true }, empty], [{ paperWidth: 0.01, paperHeight: 0.01 }, empty],
      [{ pageRanges: "x" }, syntax], [{ pageRanges: "1,x" }, syntax], [{ pageRanges: "1.5" }, syntax],
      [{ pageRanges: "1;2" }, syntax], [{ pageRanges: "1 2" }, syntax], [{ pageRanges: "1-2-3" }, syntax],
      [{ pageRanges: "99999999999" }, syntax], [{ pageRanges: "2-1" }, backwards], [{ pageRanges: "0" }, backwards],
    ] as const)
      await this.part(options, async () => this.assertNeverWorks(await this.server.convert("<p>x", options), names, browserSays));
  }

  async test_numbers_that_are_not_finite() {
    // Accepted by the parser, then impossible to send to the browser.
    for (const [options, names] of [
      ['{"scale":"NaN"}', "scale"], ['{"scale":1e400}', "scale"], ['{"margins":{"left":"Infinity"}}', "margin"],
      ['{"paperWidth":"Infinity","paperHeight":5}', "paper"],
    ] as const)
      await this.part(options, async () => {
        const response = await this.server.post(`{"html":"<p>x","options":${options}}`);
        this.assertNeverWorks(response, names, "PDF generation failed");
      });
  }

  async test_pages_the_document_does_not_have() {
    // Only the browser knows how many there are.
    const detail = "PDF generation failed: Page.printToPDF failed: Page range exceeds page count (-32000)";
    for (const ranges of ["5", "5-"])
      await this.part(ranges, async () => {
        assertProblem(await this.server.convert("<p>x", { pageRanges: ranges }), 500, "RenderFailed", FAILED, detail);
      });
  }
}
