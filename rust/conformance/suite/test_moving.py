"""Documents in which something moves: what comes to an end by itself is printed at its end."""

import html
from urllib.parse import quote

from . import pdf
from .case import Case, only

KEYFRAMES = "@keyframes show{from{visibility:hidden}to{visibility:visible}}@keyframes move{from{translate:9px}to{translate:0}}"


def style(animation):
    return f"<style>{KEYFRAMES}p{{animation:{animation}}}</style><p>shown</p>"


def frame(document):
    return f'<iframe srcdoc="{html.escape(document)}"></iframe>'


def transition(script):
    """The script calls `on()`, which starts the transition."""
    return ("<style>p{visibility:hidden;transition:visibility 2s 1s}.on{visibility:visible}</style><p id=p>shown</p>"
            f"<script>const on = () => p.className = 'on'; {script}</script>")


def chain(script):
    """The script calls `show()`, at the end of whatever it does with the element `b`."""
    return (f"<style>{KEYFRAMES}</style><p id=p style='display:none'>shown</p><b id=b></b>"
            f"<script>const show = () => p.style.display = ''; {script}</script>")


ENDING = {
    "one that is over at once": style("show 1ms forwards"),
    "a long one": style("show 1000s both"),
    "one that begins late": style("show 1s 1000s both"),
    "one that repeats": style("show 2s 5 alternate both"),
    "one of a pseudo-element": f"<style>{KEYFRAMES}p::before{{content:'shown';animation:show 9s both}}</style><p></p>",
    "one in a frame": frame(style("show 9s both")),
    "one in a frame in a frame": frame(frame(style("show 9s both"))),
    "one in a frame from a URL": f'<iframe src="data:text/html,{quote(style("show 9s both"))}"></iframe>',
    "one in a shadow tree": f"<div><template shadowrootmode=open>{style('show 9s both')}</template></div>",
    "one of a script": "<p id=p>shown</p><script>p.animate([{visibility: 'hidden'}, {}], 9000)</script>",
    "one in a drawing": "<svg><text y=20 visibility=hidden>shown<set attributeName=visibility to=visible begin=3s /></text></svg>",
    "one beside one without end": style("show 9s both") + "<style>i{animation:move 1s infinite}</style><i></i>",
    "a transition": transition("onload = on"),
    "a transition in the next frame": transition("requestAnimationFrame(on)"),
    "a transition in the frame after": transition("requestAnimationFrame(() => requestAnimationFrame(on))"),
    "a transition for what comes into view": transition("new IntersectionObserver(on).observe(p)"),
    "the end of an animation": chain("b.style.animation = 'move 2s'; b.onanimationend = show"),
    "the end of a transition": chain("b.style.transition = 'opacity 2s'; b.offsetWidth; b.style.opacity = 0; b.ontransitionend = show"),
    "a chain": chain(
        "let n = 0; b.style.animation = 'move 2s'; b.onanimationend = () => { if (++n == 6) return show();"
        " b.style.animation = 'none'; b.offsetWidth; b.style.animation = 'move 2s' }"),
}
WITHOUT_END = {
    "an animation": f"<style>{KEYFRAMES}p{{animation:move 1s infinite}}</style><p>shown</p>",
    "an animation of a script": "<p id=p>shown</p><script>p.animate([{translate: '9px'}, {}], {duration: 9, iterations: Infinity})</script>",
    "an animation in a drawing": "<svg><text y=20>shown<animate attributeName=x to=9 dur=1s repeatCount=indefinite /></text></svg>",
    "a chain": "<p id=p>shown</p><script>(function again() { p.animate([{translate: '9px'}, {}], 9).onfinish = again })()</script>",
    "frames": "<p>shown</p><script>(function again() { requestAnimationFrame(again) })()</script>",
    "a paused animation": style("move 9s -5s paused"),
}
# Whatever the page does to these, the server finds its own as they were.
BROKEN = {
    "Promise": "Promise = undefined",
    "timers and frames": "setTimeout = requestAnimationFrame = undefined",
    "document.fonts": "Object.defineProperty(document, 'fonts', {value: {ready: new Promise(() => 0)}})",
    "getAnimations": "Document.prototype.getAnimations = Element.prototype.getAnimations = () => []",
    "finish": "Animation.prototype.finish = () => { throw 'broken' }",
    "arrays": "Array.prototype.filter = Array.prototype.some = Array.prototype.flatMap = Array.prototype[Symbol.iterator] = undefined",
}


class MovingTests(Case):
    env = {}

    def check(self, documents):
        for label, response in self.convert_all({
            (label, n): ("<!DOCTYPE html>" + document, {}) for label, document in documents.items() for n in range(2)
        }).items():
            with self.subTest(label):
                self.assert_converted(response)
                self.assertEqual(pdf.Pdf(response.body).text, "shown")

    @only("rust", because="The .NET server prints whatever shows at the moment, which is a race: NOTES.md.")
    def test_what_ends_is_printed_at_its_end(self):
        self.check(ENDING)

    def test_what_does_not_end_is_printed_all_the_same(self):
        self.check(WITHOUT_END)

    @only("rust", because="The .NET server prints whatever shows at the moment, which is a race: NOTES.md.")
    def test_a_page_that_breaks_its_globals(self):
        self.check({label: f"<script>{code}</script>" + style("show 9s both") for label, code in BROKEN.items()} | {
            "names": "<div style='display:none'><form name=fonts></form><form name=getAnimations></form><img name=images></div>"
                     + style("show 9s both")})

    @only("rust", because="The .NET server prints whatever shows at the moment, which is a race: NOTES.md.")
    def test_after_a_signal_too(self):
        document = f"<style>{KEYFRAMES}</style><p id=p>shown</p><script>p.style.animation = 'show 9s both'; done()</script>"
        for _ in range(3):
            self.assertEqual(self.server.pdf("<!DOCTYPE html>" + document, waitForSignal="done").text, "shown")
