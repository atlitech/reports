# Where the Rust server differs from the .NET one

Everything known, so that a benchmark number can be read with it. The conformance suite pins the .NET
server's behaviour; the tests it fails on the Rust server are the ones marked **C**.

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
  signal is for.
- A renderer record lookup that hits its own 30 s limit is the documented 503. .NET appears to answer 500.

## Better on purpose

- **C** Options that can never work are `400 InvalidRequest` with a message that says what is allowed. .NET hands
  them to Chrome and answers 500, which also counts as a failed conversion. They are: `scale` outside 0.1 to 2;
  margins that are negative, not finite, or leave no room on the page as it is printed; malformed `pageRanges`, by
  Chromium's own syntax; and paper sides outside 0.01 to 910 inches. Chrome prints nothing larger than that, and a side
  close to zero crashed the whole browser. A page range past the end of the document is still a 500, because only
  printing can tell.
- **C** What moves is printed at its end: CSS animations and transitions, those of scripts (`element.animate`), and those in
  SVG, also in frames and open shadow trees. Handlers such as `onanimationend` run first, and what they start is ended as
  well, up to ten times in a row. What repeats for ever, is paused, or follows the scroll position stays as it is. This
  holds after a signal, too: a signal says that the content is there, not which frame of a fade to print. .NET prints
  whatever shows at the moment, nearly always the beginning. It costs style sheets that animate about 2 ms. A document
  with a script that no signal ends takes about 30 ms longer, and 70 ms if it moves: Chrome draws 60 frames a second, and
  the wait is for two of them. That is time, not CPU.
- **C** A document that breaks the network policy is always told so, with a 422 and never a PDF that breaks off. .NET may
  print it first. The exception is a request that starts while Chrome prints.
- **C** A PDF that does not fit into the browser's temporary directory is `500 RenderFailed` with a message that says how much
  room there is. When something else fills the directory, it is `503 BrowserUnavailable`, so that clients try another
  server. .NET answers 500 to both.
- **C** A `waitForSignal` longer than 256 characters is a 400.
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

## Configuration

- Unix only, and HTTP only: an `https://` listen URL fails at start-up.
- Ignored: buffer sizes, HTTP/2 and HTTP/3 limits, forwarded headers, and
  `Logging:Console:FormatterName`. Development mode changes nothing.
- `appsettings.json` may not contain comments. An API key expiry without an offset is UTC.
- Start-up failures exit with 1, not 134.
- The default concurrency rounds a fractional CPU limit down; .NET rounds up.
- ES512 tokens are not supported.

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

- Logged errors have no stack trace. There are no `System.Runtime` or Kestrel metrics, and all spans
  share one instrumentation scope.
- The OpenAPI document is the .NET server's own output, embedded, instead of generated from types.

## Not included

The Sandboxes client, writing renderer records, and the `Atli.Reports.Client` converter itself, all of
which the .NET server's build references. NativeAOT trims what the server does not call, but the .NET
build still compiles it: 3,609 lines in `Atli.Reports.Hosting` and 1,335 in `Atli.Reports.Client`, against
the parts of them that gateway mode uses for Rust.
