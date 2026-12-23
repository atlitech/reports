# What the .NET server does that its documentation does not say

Observed on 2026-12-22 against an image built from commit d7a65f8 (0.26.2, Chrome 158.0.8127.91,
Linux arm64). The suite pins each case. **Rust differs** marks those where the Rust server does what is
documented, or something better; it does the rest as well. The other headings are labels the runner
prints.

## Contradictions

### Waiting for load (Rust differs)

`waitForSignal` documents that without it the PDF is printed "once the document has loaded". It is
not. After `Page.setDocumentContent`, `document.readyState` is `complete` at once, so the engine's
script (`IsolatedPage.LoadedScript`) returns before the `load` event. What is waited for:

| Pending resource | Printed |
| --- | --- |
| Script that blocks the parser, web font in use | Once it arrives |
| Style sheet in the body | Once it arrives, because the wait for fonts includes it |
| Image, any other style sheet | Once it arrives, but after about 2 seconds without it |
| Frame, `async` script | At once, without it |

The 2 seconds are Chromium's own (`PrintRenderFrameHelper::SetupOnStopLoadingTimeout`): printing waits that long for
what still loads. So under `AllowList` or `Unrestricted`, an image slower than 2 seconds is silently missing from a
`200`. The engine's own test passes because its image takes 0.7 seconds.

The Rust server waits for all of these, and answers `504` when the command timeout passes first. Under `AllowList` it
also waits for what is first asked for after the load event or by the print itself. Under `Unrestricted` it does not see
these requests, so a background or a style sheet that a script adds after the load event, or a background only for
print, still has Chromium's 2 seconds.

### Animations (Rust differs)

Whatever an animation or a transition brings in is missing from the PDF nearly always, also when it takes a
millisecond: printing does not wait for a frame, and the first one shows the beginning. How many of 40 prints showed
the content, on a quiet machine in two runs (Rust: 40 every time):

| The content appears | .NET |
| --- | --- |
| within 1, 50, or 300 ms, in a page, a pseudo-element, a frame, or a shadow tree | 0 to 3 |
| by a transition that a script starts in the next frame, or when the content comes into view | 12 to 20 |
| by one that it starts in the frame after | 0 to 4 |
| when an `animationend` handler runs, by `element.animate`, or in SVG | 0 |

The Rust server takes everything that ends by itself to its end. What repeats for ever or is paused stays as it is.

### The deadline during an upload (Rust differs)

`Limits:RequestTimeout` documents that it covers body reading. An upload that keeps sending is not
interrupted: with a deadline of 1.5 seconds, a client sending 4 kB/s was still connected after 30, and
held its admission slot. One that stalls gets its `504` only when Kestrel's minimum data rate ends
the read, after about 5 seconds. At that minimum (240 bytes/s), a 10 MiB body holds a slot for 12
hours.

### Accept without JSON (Rust differs)

Every error is documented as problem details. When `Accept` admits no JSON, as in `application/pdf`,
errors raised outside the endpoint (400 for a malformed body, 401, 403, 404, 405, 413, 415) are
`text/plain`: `Status Code: 400; Bad Request`, padded with spaces. Errors written by the endpoint
stay problem details, but without `traceId`.

### Unknown charsets (Rust differs)

`application/json` with a `charset` that .NET does not know, or a quoted one (`charset="utf-8"`,
which RFC 9110 allows), is a `500` `RenderFailed`. A client's mistake, or none at all, is reported as
the server's.

### Workers under AllowList

"Browser worker networking is unavailable in restricted modes." Under `AllowList`, a dedicated
worker's `fetch` of a listed origin succeeds. Under `Disabled` it is refused, as documented.

### Numbers as strings

"A field of the wrong type is a `400`", but `"scale": "2"` is accepted as 2.

### Repeated unknown members

"A property given twice is a `400`", but only a known one. Unknown members may repeat.

### Other JSON media types

"Another content type is a `415`", but any `application/*+json` is accepted. A request with neither a
body nor a content type is a `400`.

### An unknown OpenAPI document

`GET /openapi/v2.json` is a plain-text `404`, where any `404` is documented as problem details.

### Signal checks in a gateway

"The gateway validates the request as above", but a blank signal name or a negative signal timeout is
forwarded. The renderer, if it is this server, refuses it.

## Not contradictions, but worth knowing

- `Content-Disposition` is `attachment; filename=output.pdf; filename*=UTF-8''output.pdf`; the
  documentation leaves the last part out.
- A `429` is the only problem without a `type`.
- A body that stalls is a `408` with the kind `Timeout`, which the table of errors does not list.
- Routing comes before authentication: an anonymous request can get `404`, `405`, or `415`.
- The health endpoints answer every method.
- Numbers that are not finite (`"scale": "NaN"`, `1e400`) pass validation and end as
  `500 RenderFailed`, with the detail `PDF generation failed`. (Rust differs.)
- Chromium reads page ranges leniently: `1,,2`, `9,1`, `-`, and `,` all print, the last two everything.
  A range past the end is an error only when it leaves no page to print.
- A `<source media=print>` in a `<picture>` is chosen too late: the picture for the screen is printed,
  or none.
- Lazy images do not delay loading, so a document may be printed without them. (Rust differs.)
- A policy violation found while the PDF is being sent breaks off the response, after its status 200.
  One that comes at the last moment, from a frame, a `fetch` nobody waits for, `onbeforeprint`, or `autofocus`, may
  be missed: the request is refused all the same, but the answer is a `200`. (Rust differs: it asks the page once more
  after printing, and sends nothing before the answer. What is left is a request that starts while the page prints, such
  as a `sendBeacon` in `onbeforeprint`: 5 of 900 were reported too late.)
- On a very busy machine, a violation can end as `500 RenderFailed`, `The page crashed or was closed while
  it was rendering`, instead of `422`.
- `chrome://crash` does not crash a page: Chromium refuses the navigation. The suite kills the
  renderer process instead.

## Defects that no test pins

- **`HTTP_PROXY` stops the server.** The engine's DevTools connection to `127.0.0.1` goes through the
  proxy named in the environment, so every launch fails and the server never becomes ready. With
  `NO_PROXY=127.0.0.1` it works.

## Defects the Rust server does not have

The tests state what .NET does, or are `only` for Rust where that is no behaviour to pin.

- **Any caller can make the server unready.** Print options the browser rejects, signals that never
  come, endless scripts, and `window.close()` count as failed conversions. Three requests with
  `"scale": 9` turn `/health/ready` to `503`.
- **A page that dies before it has a document fails the next one.** It is opened in advance, and nobody looks at it again.
- **A browser that hangs is never replaced.** Stopped with SIGSTOP, it fails every conversion with a
  `504` for as long as it exists.
- **A dialog blocks.** `alert(1)` fails the conversion after the command timeout of 30 seconds.
- **A peer connection reaches the network.** `new RTCPeerConnection()` sends multicast (IGMP and mDNS), whatever the network
  policy.
- **An asset that nobody wants any more is a violation.** When a page removes an image that the server still fetches, the
  conversion ends with a `422`.
- **A silent identity provider holds up everyone in turn.** Requests with a token ask it one after the
  other, 60 seconds each: the second waits 120.
- **A PDF that does not fit** into `/tmp` is a failed read, `500`, and so is a full `/tmp`. Rust tells them apart: a full
  one is a `503`, because another server may have room.
- **Messages of any size.** `fetch` of a `data:` URL of 200 MB, three times, takes the server's process
  from 100 MB to 1.2 GB.
- **A memory bomb is the kernel's to end.** In a container of 1 GiB it kills a process, here always the
  page's; Kubernetes may end the whole container instead. The same happens with 200 blobs of 10 MB, which are in the
  browser's own process.
- **One caller can fill the queue.** Turns come in order of arrival, whoever asks.
- **A busy or leaving server keeps its connections.** No refusal closes one, none is too old, and at
  shutdown the server stops accepting at once.

## Not covered

| Behaviour | Why |
| --- | --- |
| `KeyVault` record store | Needs Azure credentials |
| Failures by an unavailable sandbox | Needs a container without the seccomp profile; the image smoke test covers it |
| Telemetry over OTLP, log events | Not HTTP behaviour; the suite only checks that secrets stay out of the log |
| Expiry of failures after 2 minutes, forgetting known tenants after 10, readiness of a store that fails after it answered (30 seconds) | Too slow for a suite of a minute |
| Which signal, page, or process a crash inside Chrome comes from | The suite kills the page's process with SIGKILL; other signals wait in Chrome's crash handler for 5 seconds, because the page's process is the first of its PID namespace, which a signal from outside does not end |
| That Kubernetes kills the whole container for one process | Docker leaves `memory.oom.group` off; the suite asserts that the kernel had to kill nothing |
| Content that only the print reveals by an animation (`@media print { p { animation: … } }`), or that is skipped until then (`content-visibility: auto`) | Printed at its beginning by both servers, every time: Chromium starts these when it prints |
| Closed shadow trees with animations | Out of reach for both servers |
| A page that calls `window.stop()` while it loads, under `AllowList` or `Unrestricted` | Rust answers `504` after the command timeout: Chromium then never reports the end of loading, and something may still arrive |
| Names looked up for a document (`dns-prefetch`) | Needs a DNS server; checked by hand on 2026-12-23, nothing is asked |
| Whether frames are drawn or images sent back for nothing | Not visible in the PDF; `bench/` measures it |
| `499` | No client sees it. The suite checks that a client that leaves frees its slot |
| HTTP/2 and TLS | The container serves HTTP/1.1 |
| IPv6 answers and DNS names that resolve to mixed public and private addresses | Need a DNS server; private literals and `localhost` are covered |
