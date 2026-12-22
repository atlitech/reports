"""The options' effect, read from the PDF itself."""

from .case import FAILED, Case, deviates

INCH = 72
MARGIN = 0.4 * INCH  # the default
# A red square of one inch in the corner of the content area: where it lands tells the margins, its
# size the scale.
SQUARE = (
    "<!DOCTYPE html><style>*{margin:0}div{position:absolute;left:0;top:0;width:96px;height:96px;"
    "background:#f00}</style><div></div>"
)
RED = (1, 0, 0)
THREE_PAGES = "<!DOCTYPE html><title>pages</title><style>p{break-after:page}</style><p>one</p><p>two</p><p>three</p><p>four"


class PdfOptionTests(Case):
    env = {}

    def square(self, **options):
        """The page's size and the square's left, top, and width, all in points."""
        page = self.server.pdf(SQUARE, **options).pages[0]
        boxes = [box for color, box in page.fills if color == RED]
        self.assertEqual(len(boxes), 1, page.fills)
        (x, y, width, height), size = boxes[0], page.size
        self.assertAlmostEqual(width, height, delta=0.2)
        return size, (x, round(size[1] - y - height, 1), width)

    def assert_square(self, actual, expected):
        for got, wanted in zip(actual, expected, strict=True):
            self.assertAlmostEqual(got, wanted, delta=1.2)  # Chromium rounds to its own pixels

    def test_defaults(self):
        size, square = self.square()
        self.assertEqual(size, (612, 792))
        self.assert_square(square, (MARGIN, MARGIN, INCH))

    def test_null_options_are_the_defaults(self):
        names = (
            "orientation paperSize paperWidth paperHeight margins printBackground scale headerTemplate "
            "footerTemplate displayHeaderFooter pageRanges preferCSSPageSize generateTaggedPdf "
            "waitForSignal waitTimeoutSeconds"
        ).split()
        size, square = self.square(**dict.fromkeys(names))
        self.assertEqual(size, (612, 792))
        self.assert_square(square, (MARGIN, MARGIN, INCH))

    def test_paper_sizes(self):
        for name, expected in {
            "letter": (612, 792), "legal": (612, 1008), "a4": (595.92, 841.92), "a3": (841.92, 1191.12),
            "Letter": (612, 792), "LEGAL": (612, 1008), "A4": (595.92, 841.92),
        }.items():
            with self.subTest(name):
                self.assertEqual(self.square(paperSize=name)[0], expected)

    def test_a_custom_size_overrides_the_named_one(self):
        self.assertEqual(self.square(paperWidth=5, paperHeight=7.5)[0], (360, 540))
        self.assertEqual(self.square(paperWidth=5, paperHeight=7.5, paperSize="a4")[0], (360, 540))

    def test_orientation(self):
        for value in ("landscape", "Landscape", "LANDSCAPE"):
            with self.subTest(value):
                self.assertEqual(self.square(orientation=value)[0], (792, 612))
        self.assertEqual(self.square(orientation="Portrait")[0], (612, 792))
        self.assertEqual(
            self.square(orientation="landscape", paperWidth=5, paperHeight=7.5)[0], (540, 360)
        )

    def test_margins(self):
        _, square = self.square(margins={"top": 1, "left": 2, "bottom": 0, "right": 0})
        self.assert_square(square, (2 * INCH, INCH, INCH))
        _, square = self.square(margins={"top": 0, "left": 0, "bottom": 0, "right": 0})
        self.assert_square(square, (0, 0, INCH))

    def test_an_omitted_margin_keeps_its_default(self):
        for margins, expected in (
            ({}, (MARGIN, MARGIN)), ({"top": 1}, (MARGIN, INCH)), ({"left": 1}, (INCH, MARGIN)),
            ({"top": None, "left": 1}, (INCH, MARGIN)),
        ):
            with self.subTest(margins):
                self.assert_square(self.square(margins=margins)[1], (*expected, INCH))

    def test_right_and_bottom_margins(self):
        # The square now sits in the opposite corner.
        html = SQUARE.replace("left:0;top:0", "right:0;top:calc(100vh - 96px)")
        page = self.server.pdf(html, margins={"top": 0, "left": 0, "right": 1, "bottom": 0}).pages[0]
        x, _, width, _ = next(box for color, box in page.fills if color == RED)
        self.assertAlmostEqual(x + width, 612 - INCH, delta=1)
        lines = "<!DOCTYPE html><style>*{margin:0}</style>" + "<div style='height:1in'>x</div>" * 8
        self.assertEqual(len(self.server.pdf(lines, margins={"top": 1, "bottom": 1}).pages), 1)
        self.assertEqual(len(self.server.pdf(lines, margins={"top": 1, "bottom": 3}).pages), 2)

    def test_scale(self):
        for scale, side in ((0.5, 36), (1, 72), (1.5, 108), (2, 144)):
            with self.subTest(scale):
                self.assert_square(self.square(scale=scale)[1], (MARGIN, MARGIN, side))

    def test_page_ranges(self):
        for ranges, expected in {
            "2": ["two"], "1-2": ["one", "two"], "1, 3": ["one", "three"], " 2-3 ": ["two", "three"],
            "3-": ["three", "four"], "-2": ["one", "two"], "1,1-2": ["one", "two"], "2,1": ["one", "two"],
            "": ["one", "two", "three", "four"],
        }.items():
            with self.subTest(ranges):
                document = self.server.pdf(THREE_PAGES, pageRanges=ranges)
                self.assertEqual([page.text for page in document.pages], expected)

    def test_css_page_size(self):
        html = SQUARE + "<style>@page{size:5in 6in}</style>"
        self.assertEqual(self.server.pdf(html).pages[0].size, (612, 792))
        self.assertEqual(self.server.pdf(html, preferCSSPageSize=False).pages[0].size, (612, 792))
        self.assertEqual(self.server.pdf(html, preferCSSPageSize=True).pages[0].size, (360, 432))
        self.assertEqual(self.server.pdf(SQUARE, preferCSSPageSize=True).pages[0].size, (612, 792))

    def test_print_background(self):
        self.square(printBackground=True)
        fills = self.server.pdf(SQUARE, printBackground=False).pages[0].fills
        self.assertNotIn(RED, [color for color, _ in fills])

    def test_header_and_footer(self):
        templates = {
            "headerTemplate": "<div style='font-size:12px'>Top <span class=title></span></div>",
            "footerTemplate": "<div style='font-size:12px'>Page <span class=pageNumber></span>"
                              " of <span class=totalPages></span></div>",
            "margins": {"top": 1, "bottom": 1},
        }
        pages = self.server.pdf(THREE_PAGES, displayHeaderFooter=True, **templates).pages
        self.assertEqual(len(pages), 4)
        for number, page in enumerate(pages, 1):
            in_top = "".join(text for text, _, y in page.spans if y > 720)
            in_bottom = "".join(text for text, _, y in page.spans if y < 72)
            self.assertEqual((in_top, in_bottom), ("Top pages", f"Page {number} of 4"))
        for shown in ({}, {"displayHeaderFooter": False}):
            with self.subTest(shown):
                self.assertEqual(self.server.pdf(THREE_PAGES, **shown, **templates).pages[0].text, "one")

    def test_only_a_header_or_only_a_footer(self):
        big = "<span style='font-size:12px'>%s</span>"
        text = self.server.pdf("<title>t</title>x", displayHeaderFooter=True,
                               headerTemplate=big % "HEAD", footerTemplate=big % "").text
        self.assertIn("HEAD", text)
        # Without a template, Chromium prints its own: date and title above, address and page below.
        text = self.server.pdf("<title>mytitle</title>x", displayHeaderFooter=True, footerTemplate=big % "FOOT").text
        self.assertIn("mytitle", text)
        self.assertIn("FOOT", text)
        self.assertNotIn("1/1", text)

    def test_tagging(self):
        html = "<!DOCTYPE html><html lang=en><title>t</title><h1>Head</h1><p>Text<table border=1>"\
               "<tr><th>A<th>B<tr><td>1<td>2</table>"
        for value in ({}, {"generateTaggedPdf": None}, {"generateTaggedPdf": True}):
            with self.subTest(value):
                document = self.server.pdf(html, **value)
                self.assertTrue(document.tagged)
                self.assertLessEqual({"H1", "P", "Table", "TR", "TH", "TD"}, set(document.roles))
        document = self.server.pdf(html, generateTaggedPdf=False)
        self.assertFalse(document.tagged)
        self.assertEqual(document.text, "HeadTextAB12")

    def test_options_combine(self):
        page = self.server.pdf(
            THREE_PAGES, orientation="landscape", paperSize="legal", pageRanges="3", scale=2,
            margins={"left": 1}, generateTaggedPdf=False,
        ).pages
        self.assertEqual([p.text for p in page], ["three"])
        self.assertEqual(page[0].size, (1008, 612))
        self.assertAlmostEqual(page[0].spans[0][1], INCH, delta=20)

    @deviates("numbers as strings")
    def test_numbers_may_be_strings(self):
        self.assertEqual(self.square(paperWidth="5", paperHeight="7.5")[0], (360, 540))
        self.assert_square(self.square(scale="2")[1], (MARGIN, MARGIN, 144))
        self.assert_square(self.square(margins={"top": "1"})[1], (MARGIN, INCH, INCH))

    def test_member_names_match_in_any_letter_case(self):
        body = {"HTML": SQUARE, "Options": {"PAPERSIZE": "legal", "PreferCssPageSize": True, "Margins": {"TOP": 1}}}
        self.assert_converted(self.server.post(body))


class RejectedOptionTests(Case):
    """Values the server passes on and the browser refuses."""

    env = {}

    def test_the_browsers_refusal_is_a_failed_rendering(self):
        printing = "PDF generation failed: Page.printToPDF failed: "
        scale = printing + "scale is outside of [0.1 - 2] range (-32602)"
        empty = printing + "invalid print parameters: content area is empty (-32602)"
        for options, detail in (
            ({"scale": 0}, scale), ({"scale": 0.05}, scale), ({"scale": 2.5}, scale), ({"scale": -1}, scale),
            ({"margins": {"top": -1}}, printing + "top margin is negative (-32602)"),
            ({"margins": {"top": 20}}, empty), ({"paperWidth": 0.01, "paperHeight": 0.01}, empty),
            ({"pageRanges": "x"}, printing + "Page range syntax error (-32000)"),
            ({"pageRanges": "2-1"}, printing + "Page range is invalid (start > end) (-32000)"),
            ({"pageRanges": "5"}, printing + "Page range exceeds page count (-32000)"),
        ):
            with self.subTest(options):
                self.assert_problem(self.server.convert("<p>x", **options), 500, "RenderFailed", FAILED, detail)

    def test_numbers_that_are_not_finite(self):
        # Accepted by the parser, then impossible to send to the browser.
        for options in ('{"scale":"NaN"}', '{"scale":1e400}', '{"margins":{"left":"Infinity"}}',
                        '{"paperWidth":"Infinity","paperHeight":5}'):
            with self.subTest(options):
                response = self.server.post('{"html":"<p>x","options":%s}' % options)
                self.assert_problem(response, 500, "RenderFailed", FAILED, "PDF generation failed")
