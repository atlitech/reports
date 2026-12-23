# Improving the Rust server

The Rust server is the direction for the Reports server. The comparison with .NET is finished
([results](../benchmarks/results/2026-12-22-rust-vs-dotnet.md)) and its branch stays as it was measured. From here on
the Rust server is compared with its own previous version.

## What it is for

- **Many small Kubernetes pods** that scale out and in, not a few big ones. What counts is CPU per PDF, memory per pod,
  time from start to the first PDF, and no lost request while pods come and go.
- **More ways to send a document** than one JSON body, later. Which ones is not decided. Taking a document in must
  therefore be separate from converting it.
- **The .NET engine stays** for Blazor and applications that embed it. `POST /convert`, its problem kinds, and its
  settings keep working for `Atli.Reports.Client`.

## Rules

1. **Isolation between documents is not for sale.** One browser context per conversion, Chromium's sandbox on, no
   network by default. A faster design that weakens these is rejected, however fast.
2. **Measure first.** A change made for speed or memory needs a number before and after, from `bench/`, by the rules of
   [EXPERIMENT.md](EXPERIMENT.md). No measurable gain and more code: revert it.
3. **Behaviour is pinned** by `conformance/`. A deliberate difference from .NET goes into
   [DIFFERENCES.md](DIFFERENCES.md) with its reason.
4. **Simple wins.** Fewer moving parts, fewer dependencies, no abstraction for a feature that does not exist yet.
5. Every round ends green: format, lint, all tests, conformance with both transports, and the image smoke test.

## Rounds

### Round 1 (2026-12-23)

Five experts looked at architecture, performance, security, reliability in Kubernetes, and measurement. What they found
and what was decided:

| Finding | Evidence | Decision |
| --- | --- | --- |
| Chrome draws frames nobody sees | An invoice costs 62 ms of CPU, 49 without them; same PDF bytes | Minimize the window, only for documents that cannot run a script, and only with networking disabled |
| Chrome sends every `data:` image back twice | 175 to 140 ms for the document with 11 images | No `Network` domain for the same documents. Scripts could open WebSockets, which only it reports |
| Two conversions at once on one CPU | The 49-page table peaks at 1,088 MB, 576 one at a time, same speed | One at a time below 2 CPUs |
| The next page is prepared while a document renders | 26 to 20 ms for a single invoice at half a CPU | Prepare it when the conversion ends |
| One document can end the connection all share | A `fetch` of a huge `data:` URL: 503 for everybody in the pod | Bound messages, skip the oversized one, fail only its session |
| Memory: one document can kill the pod | Kubernetes kills the whole container; neighbours lost 9 requests | A data limit for Chrome's processes, from the container's limit |
| Bad documents make pods unready | Three `scale: 9` requests; both pods out for 110 s | Only the browser's own failures count. A hung browser is detected and replaced |
| Input that can never work is a 500 | `scale: 9`, `NaN` | 400 `InvalidRequest` |
| Rolling updates lose requests | 6 of 1,017 and 8 of 951 | Drain: keep accepting for a few seconds, closing connections after their response |
| New pods get no work from old connections | 0 conversions on two new pods | Close connections by age, and with every 429 and 503 |
| One caller can fill the queue | A 0.02 s conversion waited 30 s | Turns by caller |
| An unreachable identity provider hangs requests | Each of 40 requests waited 3 s longer than the last | One shared fetch, bounded, inside the deadline |
| Two verdicts on how a response ends | 54 to 72 of 20,000 | One atomic decision per request |
| Intake, limits, and response are one function | New ways to send a document would touch all of it | `intake.rs`: one place that turns a request into a document |
| Spans are made when nothing exports them | 6 to 17% of the server's instructions | Fixed with the new metrics |
| Chrome's download is not verified, the Rust image is outside CI | | Checksums, `cargo deny`, one workflow |

Decided against, for now: Chrome's network service inside the browser process (saves 10 MB, but a crash there takes the
browser down), a self-test document for readiness (hang detection covers it with less), a byte budget for waiting
documents, and an intake trait or registry. The pipe becomes the default only once oversized messages are bounded and
its cost for large PDFs is measured again.

Measured against the state before it, on GitHub's ARM64 runners (`rust-performance.yml`, run 51313140618, ten alternating
pairs in each scenario):

| | Before | After | Change |
| --- | ---: | ---: | ---: |
| PDFs per second, invoice at 1 CPU | 8.69 | 10.71 | +22% |
| PDFs per second, 11 images at 1 CPU | 4.44 | 5.92 | +33% |
| PDFs per second, scripted chart at 1 CPU | 9.28 | 9.41 | +1% |
| PDFs per second, 49 pages at 2 CPUs | 0.593 | 0.616 | +4% |
| CPU per PDF, all scenarios | | | -14% |
| 95th percentile latency | 334 ms | 239 ms | -29% |
| Container memory, peak | 185 MB | 140 MB | -24% |
| Image, compressed | 271 MB | 176 MB | -35% |
| Start to ready | 173 ms | 229 ms | **+32%, worse** |
| Server CPU per PDF | 2.2 ms | 3.1 ms | **+37%, worse** |

### Round 2 (2026-12-23)

Testing round 1 found an old bug that matters more than speed. **The page is printed before it has finished.**
`document.readyState` is `complete` as soon as `Page.setDocumentContent` returns, so the engine never waited for the load
event. An image slower than about two seconds is missing from a `200`, and content that an animation or a transition
brings in is missing almost always: 0 to 1 of 40 prints showed text that a 1 ms animation makes visible, with Rust and
with .NET.

| Decision | Why |
| --- | --- |
| Wait for the real load, then settle animations that end | A PDF that lacks content is wrong, whatever it cost |
| One pass over the document to decide whether it is static | The check took 40% of the server's instructions for the longest document |
| The pipe becomes the default | An oversized message fails one document there and everybody's over a WebSocket; no port is open |
| A PDF too large for `/tmp` is the document's fault | It was a 503, which clients retry on another pod |
| Round 1 is reviewed by people who did not write it | It changed 5,500 lines in one night |

The two reviewers of round 1 found no way out of the sandbox or the network policy, and eleven problems with availability
and accounting. They are round 3.

### Round 3 (2026-12-23)

| Problem in round 1 | Decision |
| --- | --- |
| A pod that cannot open any page stays ready | What fails before the page is open is the browser's failure |
| A document that kills the browser makes the pod unready | What fails later is not, once a new browser runs |
| Chrome's main process has no memory limit; 200 blobs or `pushState` exhaust the pod | A limit of its own |
| Start to ready got 55 ms slower | Find it and undo it |
| `MaxProcessMemory=512` is accepted as 512 bytes | Refuse what cannot work, name the unit |
| A slow reader is taken for a hung browser | No probe from the writer |
| A hung browser delays the 504 by half a minute | Answer at the deadline, clean up after it |
| Renderer CPU time is counted twice at every recycling | Count it once |
| Leftover profiles are recognized by `/proc`, which another container does not share | A lock file |
| One caller's endless waits hold the only slot | A limit for waiting on signals that is shorter than the queue's patience |
| `javascript:` URLs are invisible to the tripwire; WebRTC sends multicast | Close both |


### After round 3 (2026-12-23)

Measured against the state before round 1 on GitHub's ARM64 runners (run 51365532793): PDFs per second +16%, CPU per PDF
-14%, 95th percentile latency -26%, container memory -24%, first PDF of a new pod -12%, start to ready unchanged. Scripted
documents paid for waiting until they are finished: +11% median latency, +2.5% CPU.

### Round 4 (2026-12-23)

Two reviewers read rounds 2 and 3. Nine problems, all fixed:

| Problem | Decision |
| --- | --- |
| An asset that the page itself gave up was a policy violation | Nothing was served, so it is over |
| An iframe that is written to and never closed was a 504 after 30 s | With networking off, a load that nothing moves is given up after 2 s |
| Chrome's memory limit meant less on hosts with large thread stacks; there a big PDF ended the browser | The same 8 MiB stacks everywhere |
| `ConversionTimeout` answered 40 s late with a hung browser | Answer first, clean up after |
| A browser that keeps dying was relaunched without a pause while the pod stayed ready | It counts as a failed launch |
| Half a request head, a silent name server, or a silent collector held up the exit | Each has a bound, and the grace period covers their sum |
| A dead prepared page failed the next document; ending animations was quadratic | Replaced; looked at first and ended after |

Measuring got faster, so that ideas can be tried at once: `bench/quick.ts` lets two running servers take turns under load
and sees a change of 2% in CPU per PDF in about a minute for each document. The scripts moved from Python to Bun.

### Round 5 (2026-12-23)

A second performance study, about scripted documents. Three small changes from it:

| Change | Why |
| --- | --- |
| Blink's compositing is off | Nobody sees the frames. A chart costs 14 to 18% less CPU, and WebGL canvases are printed, which were empty |
| The next page is opened while a scripted one waits for its frames | The wait of about 30 ms is needed, but the processor is idle: 20% more charts per second at 1 CPU, together with the change above |
| One allocation arena and a smaller log queue | 10 MB less in each idle pod |

What the study tried in vain is worth knowing: minimizing after settling, a faster frame rate, a tiny window, sending the
enable commands together, answering before disposal, and a warm-up conversion gained nothing or made it worse. Most of what
is left is Chrome creating a page, the price of isolation.

On GitHub (ARM64) against round 3: 4.4% more PDFs per second over all documents, 3.6% less CPU for each, 7.6% less memory,
and nothing worse. Charts gained most: 20% more per second and 17% less median latency at 1 CPU. The quick tool had shown 42%
on a busy Mac, so it says which change is better, not by how much. The server itself allocates 27% more for a chart, which
costs less than it gains.

Two tests failed there over WebSocket, and showed a race that was there before: when a document killed a browser younger than
ten seconds, its conversion could end before the engine noticed the death. The engine then took it for a browser that dies by
itself, and the pod was unready until the next one worked. A conversion that returns a dead browser now says so.

### Round 6 (2026-12-23)

Speed is good enough; this round is about running it. One reviewer looked for more races like the one above and proved each
with a failing test, another read everything as the person who would be on call.

| Change | Why |
| --- | --- |
| Four races are gone: a document that kills the browser during a check, a recycled browser that opens no page, the idle time of a new browser, and requests that arrive while the server stops | The first two made a healthy pod unready for a second or more, the last lost requests without a drain delay |
| The log says why a key or a token was refused, warns of settings without effect, and ends each audit line with the trace | "401" and "error sending request" were all there was |
| `atli_reports_browser_failures_total` and `target_info` | A browser that opened no page was in no metric, and nothing said which version answered |
| Metrics are on in the manifests, with six alerts and what to do about each | Nothing would have called anybody |
| `deploy/beside-dotnet` | The manifests have the .NET server's names, so applying them would have replaced it |
| `minReadySeconds`, and a limit per caller above the queue's | A bad version could finish its rollout. `Atli.Reports.Client` retries the queue's 503, not the limit's 429 |
| `check.sh` runs its parts side by side | One minute instead of two for the same tests |

Left alone: a PDF is finished only when its page is closed, which takes up to 30 s if Chrome hangs just then. No document is
known to cause it.

For the owner to decide: publishing the image, whether `Atli.Reports.Client` should retry `429` too, and whether a server
that cannot reach the identity provider should answer `503` instead of `401`. The recommendation is yes for all three.

On GitHub (ARM64) against round 5: no difference that users would notice, in either direction. The trace in each audit line
costs the server four or five allocations and up to 0.9% more instructions for each PDF, out of the 2.5 ms of its own
that a PDF takes.
