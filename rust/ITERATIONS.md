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

Results are added when both servers have been measured on GitHub's runners.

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

