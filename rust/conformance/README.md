# Conformance suite

Decides from outside, over HTTP, whether a Reports server behaves as it should. It starts the server
itself, once per test class and with that class's settings, and knows nothing of its language.

One suite covers both servers. Nearly all tests expect the same of each, and where the Rust server
differs on purpose, the test states both expectations and the reason. Each server must pass completely.

```bash
rust/conformance/run.py --image <image>                        # everything, about a minute
rust/conformance/run.py --image <image> --server dotnet        # the same for the .NET server
rust/conformance/run.py --image <image> -k gateway -v          # by test ID; -v shows durations
rust/conformance/run.py --image <image> --env ReportsEngine__Browser__Transport=WebSocket   # instead of the pipe
rust/conformance/run.py --command "target/release/reports-server"
rust/conformance/selfcheck.py --image <image> --other <image of the .NET server>   # proves that the tests can fail
```

It needs Python 3.10+, `openssl`, and Docker for `--image`. There is nothing to install.

| Option | Meaning |
| --- | --- |
| `--server NAME` | `rust` (the default) or `dotnet`: what to expect where the two differ |
| `-k PATTERN` | Only tests whose ID contains the pattern, or matches it when it has a `*`; repeatable |
| `-j N` | Test classes to run at once (6); the longest start first, by their `cost` |
| `-e NAME=VALUE` | A setting forced onto every server, such as the browser's path for `--command` |
| `--record` | Rewrite the OpenAPI documents in `golden/`; only with `--server dotnet` |

**Prefer `--image`.** It runs the container as documented, with `deploy/seccomp/chromium.json`. With
`--command` the network policy tests are skipped, because they need a public-looking address, as are
those that limit memory or read `/proc`, and the token tests need a server that trusts `SSL_CERT_FILE` (.NET on macOS does not).

## Reading a failure

- What both servers do is pinned as observed. Where the documentation says otherwise, the failure is
  labelled `the documentation says otherwise` and names the entry in [NOTES.md](NOTES.md).
- Not compared, because it says nothing about behaviour: the `Server` and `Date` headers, reason
  phrases, log text, trace ID values, and the wording of JSON parser messages. Where the parser
  stopped (`errors`) has a test of its own.
- A test never retries. If one fails now and then, the suite or the server has a race.

## Where the servers differ

```python
self.assertEqual(server.get("/health/ready").status, either(
    rust=200, dotnet=503, because="One caller's documents must not take the server from all others."))

@only("rust", because="The .NET server has no HostOptions:DrainDelay.")
class DrainTests(Case): ...
```

`either` gives the expectation for the server under test, a value or a function that asserts. `only`
is for what the other server does not have, or where it has no behaviour worth pinning. A new
difference belongs into [DIFFERENCES.md](../DIFFERENCES.md) too, and into `DIFFERENT` or `OWN` in
`selfcheck.py`, which passes one server off as the other and expects the test to notice.

## Layout

| File | Contents |
| --- | --- |
| `suite/server.py` | Starts, inspects, and removes servers |
| `suite/http.py`, `suite/pdf.py` | A raw-socket HTTP client; a PDF reader for pages, text, fills, and tags |
| `suite/case.py` | What tests share: `either` and `only`, assertions on problems, API keys |
| `suite/gate.py` | Documents that convert for exactly as long as a test wants |
| `suite/renderer.py`, `suite/issuer.py`, `suite/assets.pl` | Fake renderer and provisioning service, token issuer, asset server |
| `suite/faults.py`, `selfcheck.py` | Deliberate defects, and the tests that must notice them |

Everything it creates in Docker is named `rustexp-conformance-*`, or by `CONFORMANCE_PREFIX`, and
removed at the end, also after an interrupt.
