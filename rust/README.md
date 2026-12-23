# The Reports server in Rust

An HTTP server that turns HTML into PDF: `POST /convert` with a document, and Chrome prints it. It is built to run as many
small Kubernetes pods. What counts is CPU for each PDF, memory for each pod, the time from start to the first PDF, and that
no request is lost while pods come and go. Each document gets a browser context of its own, inside Chrome's sandbox,
without a network.

```bash
curl http://localhost:8080/convert --output hello.pdf \
  --header 'Content-Type: application/json' --data '{"html": "<h1>Hello</h1>"}'
```

## State

**Not in production, and not published.** The workflows on GitHub check every change and keep nothing for users. What is
missing first: a pipeline that publishes the image, and runs on AMD64 nodes, on a managed cluster, and for days.
[deploy/README.md](deploy/README.md#publishing) has the steps, and beside them what was measured and what was not.

The [.NET server](../src/Atli.Reports.Server) is the one that is released. This one started as its port and is meant to
replace it as the server. The .NET *engine* stays, for Blazor and for applications that embed it. Both servers have the same
`POST /convert`, kinds of error, and names of settings, so `Atli.Reports.Client` works with either, which
[a check](conformance-dotnet-client/run.sh) proves on every change. [DIFFERENCES.md](DIFFERENCES.md) has everything that
is not the same.

## Build and run

With Docker, from the repository's root. Chrome comes with the image, and its sandbox needs the seccomp profile:

```bash
docker build --file rust/Dockerfile --tag reports-server-rust .
docker run --rm --publish 127.0.0.1:8080:8080 --security-opt seccomp=deploy/seccomp/chromium.json \
  --env ReportsServer__Authentication__Mode=None reports-server-rust
```

Without Docker, with Rust (`rust-toolchain.toml` picks the version) and an installed Chrome:

```bash
cd rust
cargo run --package reports-server -- --ReportsServer:Authentication:Mode=None --urls=http://localhost:8080
```

`Mode=None` lets everybody convert. [docs/security.md](../docs/security.md) says how to use API keys or tokens, and
[docs/engine/server.md](../docs/engine/server.md) describes the endpoints and settings. A setting is an environment
variable (`ReportsEngine__ConversionTimeout`) or an argument (`--ReportsEngine:ConversionTimeout=00:00:30`). One that
cannot work stops the start and is named with its value and what is allowed; one that does nothing, for example because it
is misspelled, is a warning in the log. Where [DIFFERENCES.md](DIFFERENCES.md) disagrees with those documents, it is right.

## Test

| What | Command | Needs |
| --- | --- | --- |
| Format, lint, and all tests | `rust/check.sh`, or for one crate `rust/check.sh -p reports-server`; with `--quick` first, without the tests that start Chrome | Rust and [Bun](https://bun.sh) 1.5.0; tests with a browser pass without one and say so |
| The engine on Linux, with an image's Chrome | `rust/check-linux.sh reports-server-rust` | Docker |
| What clients see, against an image | `bun rust/conformance/run.ts --server rust --image reports-server-rust` | Docker and Bun |
| The .NET client, against an image | `rust/conformance-dotnet-client/run.sh reports-server-rust` | Docker and the .NET SDK |
| The image itself | `.github/scripts/smoke-test-rust-image.sh reports-server-rust` | Docker |

## Measure

`bun rust/bench/quick.ts` gives a first answer in a minute for each document: is the working tree better or worse than the last
round? `bun rust/bench/compare.ts` has the last word: first what users notice, which decides, then where it comes from. [bench/README.md](bench/README.md) has the rest, profiles included.

## Deploy

[deploy/README.md](deploy/README.md) has the Kubernetes manifests, sizes for pods, the reason for each value, and what to
do with tenants that distrust each other.

## Where to read on

| | |
| --- | --- |
| [ARCHITECTURE.md](ARCHITECTURE.md) | The crates, the way of a request, and the conventions of the code. Read it before changing something |
| [ITERATIONS.md](ITERATIONS.md) | The goals, the rules, and what each round of improvements decided and achieved |
| [DIFFERENCES.md](DIFFERENCES.md) | Where it differs from the .NET server, and why |
| [conformance/README.md](conformance/README.md) | How the tests of its behaviour work |
| [EXPERIMENT.md](EXPERIMENT.md) | The rules by which it was compared with .NET, and still those of a fair measurement |
