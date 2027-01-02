# Where the Rust server differs from the .NET one

The .NET server was the image up to 0.26.2. This is everything known to be different, for whoever moves from it. The conformance
suite pins the .NET server's behaviour; the tests it fails on the Rust server are the ones marked **C**.

## Follows the documentation where .NET does not

- **C** The request deadline also stops a steady upload. .NET keeps reading.
- **C** Errors are always problem JSON with a `traceId`. .NET writes plain text, or leaves the ID out,
  when `Accept` excludes JSON.
- **C** `charset="utf-8"` in quotes works, and an unknown charset is a 415. .NET answers 500 to both.
- **C** Without a signal, a PDF is printed once the document has loaded: every frame, with its images (lazy ones as well),
  style sheets, scripts, and fonts. .NET prints an image or a style sheet that takes longer than 2 s without it, and does
  not wait for frames, scripts marked `async`, or a navigation. Something that never arrives is now a `504 Timeout`,
  `The document did not finish loading`, after `Browser:CommandTimeout` (30 s), where .NET answers 200 without it. What
  fails to load, such as a 404, holds nothing up. [NOTES.md](conformance/NOTES.md#waiting-for-load-rust-differs) names
  what `Unrestricted` still misses. Timers and requests of scripts are not waited for: that is what the
  signal is for. Under `Disabled` nothing can arrive late, so there a load event that never comes is given up: after
  `window.stop()`, for a frame that a script writes into and never closes, or one that loads anew whenever it has loaded.
  The PDF is printed once nothing has been under way for 2 s and the page has time to answer.
- A renderer record lookup that hits its own 30 s limit is the documented 503. .NET appears to answer 500.

## Better on purpose

- **C** Options that can never work are `400 InvalidRequest` with a message that says what is allowed. .NET hands
  them to Chrome and answers 500, which also counts as a failed conversion. They are: `scale` outside 0.1 to 2;
  margins that are negative, not finite, or leave no room on the page as it is printed; malformed `pageRanges`, by
  Chromium's own syntax; and paper sides outside 0.01 to 910 inches. Chrome prints nothing larger than that, and a side
  close to zero crashed the whole browser. A page range past the end of the document is still a 500, because only
  printing can tell.
- **C** WebGL canvases are printed. With the .NET server they are mostly empty, unless the page keeps the drawing buffer
  (`preserveDrawingBuffer`).
- Names print in most of the world's scripts, since 0.28.0: [the list](../docs/engine/server.md#scripts-and-fonts). The .NET
  server's image has fonts for Latin, Cyrillic, Greek, Hebrew, and emoji, and prints empty boxes for everything else.
  For bold text in the other scripts, and for a document in two of Chinese, Japanese, and Korean, the engine adds fonts to the
  `style` of the elements with that text, right before it prints. A script that watches `style` sees that.
- **C** What moves is printed at its end: CSS animations and transitions, those of scripts (`element.animate`), and those in
  SVG, also in frames and open shadow trees. Handlers such as `onanimationend` run first, and what they start is ended as
  well, up to ten times in a row. What repeats for ever, is paused, or follows the scroll position stays as it is. This
  holds after a signal, too: a signal says that the content is there, not which frame of a fade to print. .NET prints
  whatever shows at the moment, nearly always the beginning. It costs style sheets that animate about 2 ms. A document
  with a script that no signal ends takes about 30 ms longer, and 70 ms if it moves: Chrome draws 60 frames a second, and
  the wait is for two of them. That is time, not CPU.
- **C** A document that breaks the network policy is always told so, with a 422 and never a PDF that breaks off. .NET may
  print it first. The exception is a request that starts while Chrome prints.
- **C** Under `AllowList`, a page may give up an approved asset that is still on its way, by removing the image for example.
  .NET answers 422 when the asset arrives and nobody wants it any more.
- **C** A PDF that does not fit into the browser's temporary directory is `500 RenderFailed` with a message that says how much
  room there is. When something else fills the directory, it is `503 BrowserUnavailable`, so that clients try another
  server. .NET answers 500 to both.
- **C** A `waitForSignal` longer than 256 characters is a 400.
- **C** `ReportsEngine:MaxSignalWait` caps `waitTimeoutSeconds` for the whole server; not set, there is no cap, as with .NET.
  Documents that never signal hold a conversion's slot for as long as they ask, and a small pod has one slot. A request
  for more is not refused, only cut short, and its error says so: `Timed out waiting for signal 'x' after 10s, the longest
  this server waits`.
- **C** Readiness asks whether the browser opens pages, not how conversions went. What fails before a document has its page
  is the browser's failure and makes the server unready at once; what fails later is the document's, also if it takes the
  browser along. The engine then starts another browser by itself, has it open a page, and is unready only if that fails
  or takes more than 2 s. A browser that exits within 10 s, while no document uses it, is a failed launch as well. The engine
  tries again after 1 s, then up to every 10 s, so an unready pod recovers without a request. .NET counts failed
  conversions, so three bad documents make it unready, and it never replaces a browser that runs but opens no page.
  `conversion_health` still shows the recent conversions, but is always healthy.
- **C** On Linux, Chrome's processes have a memory limit, so that a document ends its page, or at worst the browser, before the
  kernel ends the pod. See [Memory](#memory).
- **C** Documents send no multicast. With .NET, `new RTCPeerConnection()` joins a multicast group and announces a name for
  the pod's address (mDNS), also with networking disabled. The feature is turned off together with those that a
  `--disable-features` in `Browser:ExtraArguments` names, because Chrome takes only one such argument.
- The request deadline includes authentication, so an identity provider that hangs costs a 504 at the deadline. All
  requests that wait share one metadata fetch, which may take 10 s. A failed one is logged as a warning and
  answers for the next 5 s; without metadata a token is a 401.
- A failed refresh for an unknown signing key can be tried again after 5 s. Only a successful one starts the
  5 minutes in which another unknown key asks for nothing.
- `Connection: close` goes with every 429 and 503, with the next response of a connection older than
  `Kestrel:Limits:MaxConnectionAge` (30 s by default, 20% more or less for each connection, `-00:00:00.001` for no
  limit), and with every response while the server drains. So clients spread over new pods.
- `Kestrel:Limits:MaxConcurrentConnections` is 1000 by default and counts all listeners together; an empty value
  means no limit. At the limit a new connection takes the place of the oldest one without a request under way.
  Kestrel has no limit by default, and refuses the new one. Only when every connection has a request under way is a
  new one, a health probe included, refused.
- `HostOptions:DrainDelay` (default 0) keeps the server accepting after the first signal, unready, until the delay is
  over or a second signal comes. `HostOptions:ShutdownTimeout` starts after it.
- On Linux the process is not dumpable: no core dumps, and debuggers and profilers need `CAP_SYS_PTRACE`. See
  [ARCHITECTURE.md](ARCHITECTURE.md#the-process).

## Memory

`ReportsEngine:Browser:MaxProcessMemory` is the most memory that the process of one page may map, **in bytes**: at least
268435456 (256 MiB), or 0 for no limits at all. The limits are Linux's data limit, which counts private memory whether it is
used or not, so a page can use about 100 MiB less. On other systems nothing is limited. The stacks of Chrome's threads count
in full. They get 8 MiB each, whatever the container allows: with the 16 MiB of some machines, they took most of the
main process's limit.

| Limit | Default, from the container's limit (cgroup v2) | 512 MiB | 1 GiB | 2 GiB |
| --- | --- | ---: | ---: | ---: |
| A page | What is left after 200 MiB, divided by `Concurrency:MaxConcurrentConversions`; at least 256 MiB | 312 | 824 | 1848 |
| Chrome's main process, which all pages share | Half, and 128 MiB; at least 384 MiB. Not configurable | 384 | 640 | 1152 |

Without a limit of the container there is none for Chrome either. The table is for one conversion at a time.

- A page over its limit is a `500 RenderFailed` that names the limit. Blobs and the state of `history.pushState` are in the
  main process. A document that fills that ends the browser: a `503` for everybody in it, and a new browser. Without the
  limit, 200 blobs of 10 MB made the kernel kill processes in a pod of 1 GiB, which in Kubernetes can end the pod.
- **How large a PDF can be.** In 1 GiB, 100 MB, for which the container needs 700 MiB. 150 MB need 950 MiB and work only if
  nothing else takes much; 190 MB are too many for the page. 2 GiB are enough for 290 MB. Measured with pages full of
  noise, the largest a document can make them. While it stores a PDF, the main process holds it twice, besides the
  290 MiB it maps anyway, and once more in shared memory.
- **Not covered:** shared memory, which no such limit counts. A `BroadcastChannel` with 200 arrays of 10 MB, or 300 frames with
  a canvas each, still make the kernel kill processes in 1 GiB. Nor do Chrome's GPU and network processes have a limit,
  and the limits together are more than the container has, because hardly any document needs both.
- Chrome's processes leave no core dumps. Where a node hands dumps to a program, as with `systemd-coredump` or `apport`, the
  kernel would write all memory of a crashed page, a caller's document included, before anybody learns of the crash. With
  .NET the conversion hangs for that long, more than half a minute on GitHub's machines.

## HTTP

- No `Server` header; header names are lower case; responses that are not streamed have a
  `Content-Length`; problem members are in alphabetical order.
- HTTP/1.0 requests get an HTTP/1.0 status line. A slow request head closes the connection instead of
  getting a 408.
- A refused upload closes the connection after draining for up to 5 s.
- The body is read in full before it is parsed, so malformed JSON in a slow upload fails later.
- Some JSON syntax messages are worded differently; their paths are the same.
- A PDF cut off at the request deadline is audited with status 200, the status that was sent. .NET logs 499.
- A closed response ends the conversion at once as `Canceled`. .NET rethrows the stream's exception.
- At the request deadline the client gets its 504, and the caller's place is free, at once. The engine's slot is free
  when the conversion has unwound. .NET answers after that.

## Configuration

- Unix only, and HTTP only: an `https://` listen URL fails at start-up.
- Ignored: buffer sizes, HTTP/2 and HTTP/3 limits, forwarded headers, and
  `Logging:Console:FormatterName`. Development mode changes nothing.
- `appsettings.json` may not contain comments. An API key expiry without an offset is UTC.
- Start-up failures exit with 1, not 134.
- The default concurrency rounds a fractional CPU limit down; .NET rounds up.
- ES512 tokens are not supported.
- Errors about numbers, times, and addresses name the key, the value, and what is allowed.
- `Kestrel:Limits` times over one day are refused, except `-00:00:00.001` for no limit where that is allowed: a bare
  number means days. So are `MaxRequestBodySize=0`, a request line under 256 bytes, and headers under 1024 bytes.
- An unreadable or zero OTLP timeout or metric export interval stops the start.

## Engine

- **Favours Rust slightly.** The server reads up to about two 1 MiB chunks ahead of the client and frees
  the engine's slot while the last ones are still being sent; .NET keeps the slot until all but 64 KB is
  written. It matters for PDFs over 1 MiB when conversions queue. Caller and tenant limits and the request
  deadline last until the response is sent on both.
- **Favours Rust slightly.** The HTTP client for approved assets is created on the first asset. .NET creates
  one for every page, also with networking disabled; it could do the same.
- The browser is killed as a process group instead of by walking the process tree, and is also killed if
  the runtime ends without a shutdown.
- **C** `Browser:Transport` is a setting .NET does not have. The default is `Pipe`: Chrome opens no port, and exits when the
  server does. `WebSocket` works as .NET does, at a price: a DevTools message of more than 64 MiB, which a document with a
  script can cause, ends the connection and every conversion in that browser with a 503. Over a pipe it fails only its
  document. .NET accepts messages up to 512 MB and stores them.
- Browser profiles are called `reports-engine-profile-*`, and are locked while their browser lives. At its start the server
  deletes those that nobody has locked any more, also when several containers share the temporary directory. .NET's
  `atli-reports-*` stay behind when it is killed, and the Rust server does not touch them.
- A worker's WebSocket is stopped inside Chrome under `Disabled` and `AllowList`, without a packet, but the document is
  printed and not refused with a 422, as with .NET. Only a page's own are reported; hearing of a worker's would cost every
  conversion a debugging session per worker.
- Signal waits longer than 49.7 days work.
- Operating system error text inside otherwise identical messages can differ.
- DevTools envelopes are scanned for their routing fields, not fully validated.

## Gateway

- Key Vault identity comes from workload identity or managed identity only, not from environment client
  secrets or developer sign-ins. A missing workload identity token file fails the start.
- Proxy variables apply to `https` renderers only, and only through `http://` proxies.
- HTTP clients are renewed every 5 minutes; .NET renews renderer connections every 2.
- `Content-Type` parameters of a renderer's answer are not validated.
- Sanitizing also removes formatting characters outside the Basic Multilingual Plane.

## Telemetry and OpenAPI

- The log says why an API key or a token was refused, where .NET says only that it was, or nothing. The audit line of
  a conversion ends with its trace, the `traceId` of its problem. A setting under `ReportsEngine` or `ReportsServer` that
  the server did not read is a warning at the start.
- `OTEL_METRICS_EXPORTER` may be `otlp` or `prometheus`. Anything else, `none` too, stops the start.
- Logged errors have no stack trace. A defect that panics is event 23 of `Atli.Reports.Server`, with its place in the source. There are no `System.Runtime` or Kestrel metrics, and all spans
  share one instrumentation scope.
- The OpenAPI document is the .NET server's own output, embedded, instead of generated from types.

## Not included

The Sandboxes client, writing renderer records, and the `Atli.Reports.Client` converter itself, all of
which the .NET server's build references. NativeAOT trims what the server does not call, but the .NET
build still compiles it: 3,609 lines in `Atli.Reports.Hosting` and 1,335 in `Atli.Reports.Client`, against
the parts of them that gateway mode uses for Rust.
