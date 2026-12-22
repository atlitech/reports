# Conformance suite

Decides from outside, over HTTP, whether a Reports server behaves like the .NET one. It starts the
server itself, once per test class and with that class's settings, and knows nothing of its language.

```bash
rust/conformance/run.py --image atli-reports-server:bench      # everything, about a minute
rust/conformance/run.py --image <image> -k gateway -v          # by test ID; -v shows durations
rust/conformance/run.py --command "target/release/reports-server"
rust/conformance/selfcheck.py --image <image>                  # proves that the tests can fail
```

It needs Python 3.10+, `openssl`, and Docker for `--image`. There is nothing to install.

| Option | Meaning |
| --- | --- |
| `-k PATTERN` | Only tests whose ID contains the pattern, or matches it when it has a `*`; repeatable |
| `-j N` | Test classes to run at once (4) |
| `-e NAME=VALUE` | A setting forced onto every server, such as the browser's path for `--command` |
| `--record` | Rewrite the OpenAPI documents in `golden/`; only against the .NET server |

**Prefer `--image`.** It runs the container as documented, with `deploy/seccomp/chromium.json`. With
`--command` the network policy tests are skipped, because they need a public-looking address, and the
token tests need a server that trusts `SSL_CERT_FILE` (.NET on macOS does not).

## Reading a failure

- The .NET server is the specification. Where its documentation says otherwise, the test pins the
  server and its failure is labelled `.NET deviates from its documentation here`: the other
  implementation may be the one that is right. [NOTES.md](NOTES.md) lists each case.
- Not compared, because it says nothing about behaviour: the `Server` and `Date` headers, reason
  phrases, log text, trace ID values, and the wording of JSON parser messages. Where the parser
  stopped (`errors`) has a test of its own.
- A test never retries. If one fails now and then, the suite or the server has a race.

## Layout

| File | Contents |
| --- | --- |
| `suite/server.py` | Starts, inspects, and removes servers |
| `suite/http.py`, `suite/pdf.py` | A raw-socket HTTP client; a PDF reader for pages, text, fills, and tags |
| `suite/gate.py` | Documents that convert for exactly as long as a test wants |
| `suite/renderer.py`, `suite/issuer.py`, `suite/assets.pl` | Fake renderer and provisioning service, token issuer, asset server |
| `suite/faults.py`, `selfcheck.py` | Deliberate defects, and the tests that must notice them |

Everything it creates in Docker is named `rustexp-conformance-*` and removed at the end, also after
an interrupt.
