/** Documents in which something moves: what comes to an end by itself is printed at its end. */

import { equal } from "./assert.ts";
import { assertConverted, Case, only } from "./case.ts";
import { Pdf } from "./pdf.ts";
import { percent } from "./test_static.ts";
import { range } from "./tools.ts";

const KEYFRAMES = "@keyframes show{from{visibility:hidden}to{visibility:visible}}@keyframes move{from{translate:9px}to{translate:0}}";

function style(animation: string) {
  return `<style>${KEYFRAMES}p{animation:${animation}}</style><p>shown</p>`;
}

function frame(document: string) {
  return `<iframe srcdoc="${Bun.escapeHTML(document)}"></iframe>`;
}

/** The script calls `on()`, which starts the transition. */
function transition(script: string) {
  return "<style>p{visibility:hidden;transition:visibility 2s 1s}.on{visibility:visible}</style><p id=p>shown</p>" +
    `<script>const on = () => p.className = 'on'; ${script}</script>`;
}

/** The script calls `show()`, at the end of whatever it does with the element `b`. */
function chain(script: string) {
  return `<style>${KEYFRAMES}</style><p id=p style='display:none'>shown</p><b id=b></b>` +
    `<script>const show = () => p.style.display = ''; ${script}</script>`;
}

const ENDING = {
  "one that is over at once": style("show 1ms forwards"),
  "a long one": style("show 1000s both"),
  "one that begins late": style("show 1s 1000s both"),
  "one that repeats": style("show 2s 5 alternate both"),
  "one of a pseudo-element": `<style>${KEYFRAMES}p::before{content:'shown';animation:show 9s both}</style><p></p>`,
  "one in a frame": frame(style("show 9s both")),
  "one in a frame in a frame": frame(frame(style("show 9s both"))),
  "one in a frame from a URL": `<iframe src="data:text/html,${percent(style("show 9s both"))}"></iframe>`,
  "one in a shadow tree": `<div><template shadowrootmode=open>${style("show 9s both")}</template></div>`,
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
    "let n = 0; b.style.animation = 'move 2s'; b.onanimationend = () => { if (++n == 6) return show();" +
      " b.style.animation = 'none'; b.offsetWidth; b.style.animation = 'move 2s' }"),
};
const WITHOUT_END = {
  "an animation": `<style>${KEYFRAMES}p{animation:move 1s infinite}</style><p>shown</p>`,
  "an animation of a script": "<p id=p>shown</p><script>p.animate([{translate: '9px'}, {}], {duration: 9, iterations: Infinity})</script>",
  "an animation in a drawing": "<svg><text y=20>shown<animate attributeName=x to=9 dur=1s repeatCount=indefinite /></text></svg>",
  "a chain": "<p id=p>shown</p><script>(function again() { p.animate([{translate: '9px'}, {}], 9).onfinish = again })()</script>",
  frames: "<p>shown</p><script>(function again() { requestAnimationFrame(again) })()</script>",
  "a paused animation": style("move 9s -5s paused"),
};
// Whatever the page does to these, the server finds its own as they were.
const BROKEN = {
  Promise: "Promise = undefined",
  "timers and frames": "setTimeout = requestAnimationFrame = undefined",
  "document.fonts": "Object.defineProperty(document, 'fonts', {value: {ready: new Promise(() => 0)}})",
  getAnimations: "Document.prototype.getAnimations = Element.prototype.getAnimations = () => []",
  finish: "Animation.prototype.finish = () => { throw 'broken' }",
  arrays: "Array.prototype.filter = Array.prototype.some = Array.prototype.flatMap = Array.prototype[Symbol.iterator] = undefined",
};

export class MovingTests extends Case {
  override env = {};

  async check(documents: Record<string, string>) {
    // Each twice.
    const all = [...Object.entries(documents), ...Object.entries(documents)];
    const responses = await this.convertMany(all.map(([, document]) => [`<!DOCTYPE html>${document}`]));
    for (const [n, [label]] of all.entries())
      await this.part(label, () => {
        assertConverted(responses[n]!);
        equal(new Pdf(responses[n]!.body).text, "shown");
      });
  }

  @only("rust", "The .NET server prints whatever shows at the moment, which is a race: NOTES.md.")
  async test_what_ends_is_printed_at_its_end() {
    await this.check(ENDING);
  }

  async test_what_does_not_end_is_printed_all_the_same() {
    await this.check(WITHOUT_END);
  }

  @only("rust", "The .NET server prints whatever shows at the moment, which is a race: NOTES.md.")
  async test_a_page_that_breaks_its_globals() {
    await this.check({
      ...Object.fromEntries(Object.entries(BROKEN).map(([label, code]) => [label, `<script>${code}</script>` + style("show 9s both")])),
      names: "<div style='display:none'><form name=fonts></form><form name=getAnimations></form><img name=images></div>"
        + style("show 9s both"),
    });
  }

  @only("rust", "The .NET server's Chrome has mostly drawn it and thrown it away when it prints.")
  async test_a_canvas_of_the_graphics_processor() {
    // Red from edge to edge. Chrome may drop what it has shown, unless it is told to keep it.
    const red = String.fromCharCode(255, 0, 0).repeat(50 * 50);
    for (const attributes of ["{}", "{preserveDrawingBuffer: true}"])
      for (const when of ["(paint => paint())", "onload = "])
        await this.part(`${attributes} ${when}`, async () => {
          const document = await this.server.pdf(
            "<!DOCTYPE html><canvas id=c width=50 height=50></canvas>" +
              `<script>${when}(() => { const gl = c.getContext('webgl', ${attributes}); gl.clearColor(1, 0, 0, 1); gl.clear(gl.COLOR_BUFFER_BIT) })</script>`,
          );
          equal(document.page.bitmaps, [red]);
        });
  }

  @only("rust", "The .NET server prints whatever shows at the moment, which is a race: NOTES.md.")
  async test_after_a_signal_too() {
    const document = `<style>${KEYFRAMES}</style><p id=p>shown</p><script>p.style.animation = 'show 9s both'; done()</script>`;
    for (const _ of range(3))
      equal((await this.server.pdf("<!DOCTYPE html>" + document, { waitForSignal: "done" })).text, "shown");
  }
}
