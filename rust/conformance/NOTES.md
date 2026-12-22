# What the .NET server does that its documentation does not say

Observed on 2026-12-22 against an image built from commit d7a65f8 (0.26.2, Chrome 158.0.8127.91,
Linux arm64). The suite pins the server's behaviour in each case. The headings are the labels the
runner prints.

## Contradictions

### Waiting for load

`waitForSignal` documents that without it the PDF is printed "once the document has loaded". It is
not. After `Page.setDocumentContent`, `document.readyState` is `complete` at once, so the engine's
script (`IsolatedPage.LoadedScript`) returns before the `load` event. What is waited for:

| Pending resource | Printed |
| --- | --- |
| Script that blocks the parser, web font in use | Once it arrives |
| Image, style sheet | Once it arrives, but after about 2 seconds without it |
| Frame, `async` script | At once, without it |

So under `AllowList` or `Unrestricted`, an image slower than 2 seconds is silently missing from a
`200`. The engine's own test passes because its image takes 0.7 seconds.

### The deadline during an upload

`Limits:RequestTimeout` documents that it covers body reading. An upload that keeps sending is not
interrupted: with a deadline of 1.5 seconds, a client sending 4 kB/s was still connected after 30, and
held its admission slot. One that stalls gets its `504` only when Kestrel's minimum data rate ends
the read, after about 5 seconds. At that minimum (240 bytes/s), a 10 MiB body holds a slot for 12
hours.

### Accept without JSON

Every error is documented as problem details. When `Accept` admits no JSON, as in `application/pdf`,
errors raised outside the endpoint (400 for a malformed body, 401, 403, 404, 405, 413, 415) are
`text/plain`: `Status Code: 400; Bad Request`, padded with spaces. Errors written by the endpoint
stay problem details, but without `traceId`.

### Unknown charsets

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
  `500 RenderFailed`, with the detail `PDF generation failed`.
- `chrome://crash` does not crash a page: Chromium refuses the navigation. The suite kills the
  renderer process instead.

## Defects that no test pins

- **`HTTP_PROXY` stops the server.** The engine's DevTools connection to `127.0.0.1` goes through the
  proxy named in the environment, so every launch fails and the server never becomes ready. With
  `NO_PROXY=127.0.0.1` it works.
- **Any caller can make the server unready.** Print options the browser rejects, and signals that
  never come, count as failed conversions. Three requests with `"scale": 9` turn `/health/ready` to
  `503`. (That they count is pinned; that this is wise is not.)

## Not covered

| Behaviour | Why |
| --- | --- |
| `KeyVault` record store | Needs Azure credentials |
| Failures by an unavailable sandbox | Needs a container without the seccomp profile; the image smoke test covers it |
| Telemetry over OTLP, log events | Not HTTP behaviour; the suite only checks that secrets stay out of the log |
| Expiry of failures after 2 minutes, forgetting known tenants after 10, readiness of a store that fails after it answered (30 seconds) | Too slow for a suite of a minute |
| `499` | No client sees it. The suite checks that a client that leaves frees its slot |
| HTTP/2 and TLS | The container serves HTTP/1.1 |
| IPv6 answers and DNS names that resolve to mixed public and private addresses | Need a DNS server; private literals and `localhost` are covered |
