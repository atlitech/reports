# Conformance suite

Decides from outside, over HTTP, whether a Reports server behaves as it should. It starts the server
itself, once per test class and with that class's settings, and knows nothing of its language.

One suite covers both servers. Nearly all tests expect the same of each, and where the Rust server
differs on purpose, the test states both expectations and the reason. Each server must pass completely.

```bash
bun rust/conformance/run.ts --image <image>                        # everything, about a minute
bun rust/conformance/run.ts --image <image> --server dotnet        # the same for the .NET server
bun rust/conformance/run.ts --image <image> -k gateway -v          # by test ID; -v shows durations
bun rust/conformance/run.ts --image <image> --env ReportsEngine__Browser__Transport=WebSocket   # instead of the pipe
bun rust/conformance/run.ts --command "target/release/reports-server"
bun rust/conformance/selfcheck.ts --image <image> --other <image of the .NET server>   # proves that the tests can fail
bun test rust/conformance                                          # the suite's own tools, without a server
```

It needs [Bun](https://bun.sh) 1.5.0 and Docker for `--image`. There is nothing to install; only the type check
needs `bun install`.

| Option | Meaning |
| --- | --- |
| `--server NAME` | `rust` (the default) or `dotnet`: what to expect where the two differ |
| `-k PATTERN` | Only tests whose ID contains the pattern, or matches it when it has a `*`; repeatable |
| `-j N` | Test classes to run at once (6); the longest start first, by their `cost` |
| `-e NAME=VALUE` | A setting forced onto every server, such as the browser's path for `--command` |
| `--record` | Rewrite the OpenAPI documents in `golden/`; only with `--server dotnet` |

**Prefer `--image`.** It runs the container as documented, with `deploy/seccomp/chromium.json`. With
`--command` the network policy tests are skipped, because they need a public-looking address, as are
those that limit memory or read `/proc`, and the token tests need a server that trusts `SSL_CERT_FILE` (on macOS neither server does).

## Reading a failure

- What both servers do is pinned as observed. Where the documentation says otherwise, the failure is
  labelled `the documentation says otherwise` and names the entry in [NOTES.md](NOTES.md).
- Not compared, because it says nothing about behaviour: the `Server` and `Date` headers, reason
  phrases, log text, trace ID values, and the wording of JSON parser messages. Where the parser
  stopped (`errors`) has a test of its own.
- A test never retries. If one fails now and then, the suite or the server has a race.

## Where the servers differ

```ts
equal((await server.get("/health/ready")).status, either({
  rust: 200, dotnet: 503, because: "One caller's documents must not take the server from all others." }));

@only("rust", "The .NET server has no HostOptions:DrainDelay.")
export class DrainTests extends Case { ... }
```

`either` gives the expectation for the server under test, a value or a function that asserts. `only`
is for what the other server does not have, or where it has no behaviour worth pinning. A new
difference belongs into [DIFFERENCES.md](../DIFFERENCES.md) too, and into `DIFFERENT` or `OWN` in
`selfcheck.ts`, which passes one server off as the other and expects the test to notice.

## Writing a test

A test is a method whose name begins with `test_`, in an exported class that extends `Case`, in `suite/test_*.ts`; its
ID is made of these names. A class with an `env` has one server for all of its tests; others start their own with
`this.serve()`. Whatever a test opens through `this`, or hands to `this.cleanup()`, ends with it. `this.part()` and
`this.each()` go on after a failure, and report each by its label. Do not forget an `await`: a promise is always true.

## Layout

| File | Contents |
| --- | --- |
| `run.ts` | The runner: classes side by side, the longest first, and what they leave behind |
| `suite/server.ts` | Starts, inspects, and removes servers |
| `suite/http.ts`, `suite/pdf.ts` | A raw-socket HTTP client; a PDF reader for pages, text, fills, and tags |
| `suite/case.ts`, `suite/assert.ts`, `suite/tools.ts` | What tests share: `either` and `only`, assertions on problems, API keys |
| `suite/gate.ts` | Documents that convert for exactly as long as a test wants |
| `suite/renderer.ts`, `suite/issuer.ts`, `suite/assets.pl` | Fake renderer and provisioning service, token issuer, asset server |
| `suite/faults.ts`, `selfcheck.ts` | Deliberate defects, and the tests that must notice them |
| `conformance.test.ts` | Tests of these tools |

Everything it creates in Docker is named `rustexp-conformance-*`, or by `CONFORMANCE_PREFIX`, and
removed at the end, also after an interrupt.
`assets.pl` is in Perl because it runs inside the image under test, which has nothing else.
