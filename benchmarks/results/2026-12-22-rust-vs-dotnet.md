# The Reports server in Rust and in .NET 11 — 2026-12-22

A Rust port of `Atli.Reports.Server` and its engine against the .NET original, by the protocol in
[rust/EXPERIMENT.md](../../rust/EXPERIMENT.md). Known behaviour differences are in
[rust/DIFFERENCES.md](../../rust/DIFFERENCES.md).

**Rust needs far less memory and starts sooner. It does not produce PDFs much faster,** because Chrome does
91 to 99% of the work and is the same in both.

## Rust compared with .NET NativeAOT

The range over documents, client counts, and runs. Negative means less.

| | x86-64 (GitHub, 2 runs) | ARM64 (GitHub, 2 runs) | ARM64 (Mac, 1 run) |
| --- | ---: | ---: | ---: |
| Throughput, real Chrome | -4 to +6% | -1 to +6% | -2 to +6% |
| CPU per PDF, Chrome included | -6 to +3% | -6 to +1% | -6 to +0% |
| Server CPU per PDF, real Chrome | -68 to -35% | -66 to -36% | -70 to -33% |
| Server CPU per request, Chrome replaced by a stub | -62 to -27% | -63 to -24% | -58 to -33% |
| Server memory while converting | -80 to -58% | -84 to -68% | -84 to -68% |
| Container memory, one-page documents | -22 to -16% | -36 to -29% | -39 to -34% |
| Container memory, 11 images | -37 to -31% | -45 to -42% | -44 to -40% |
| Container memory, 49 pages | -6 to -4% | -13 to -6% | -12 to -7% |
| Idle server memory | -78% | -81% | -81% |
| Container memory after a load | -45% | -57% | -56% |
| Container start to ready | -23% | -24% | -27% |

- **Throughput.** Every clear difference favoured Rust, by 1 to 6%. The 49-page table showed none.
- **Memory.** The server's own memory falls by more than half everywhere. The container's falls less, and hardly
  at all for the 49-page table, where Chrome needs about 1 GB.
- **CPU.** The server's work falls clearly, but it is 1 to 9% of a PDF's CPU time. The gain is smallest for PDFs
  of several megabytes.
- **JIT.** On CoreCLR the .NET server is about as fast as with NativeAOT, with more memory and more than twice the
  start-up time.

## Throughput with real Chrome

`c1` and `c16` are the clients. `*` marks a clear difference from .NET. GitHub's machines differ between runs, so
compare within a run only.

| PDFs per second | x86-64 run 1: .NET | Rust | x86-64 run 2: .NET | Rust | ARM64 run 1: .NET | Rust | ARM64 run 2: .NET | Rust | Mac: .NET | Rust |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| invoice-c1 | 28.2 | 29.7 | 17.8 | 18.2* | 19.4 | 19.9 | 18.6 | 19.2 | 32.6 | 34 |
| invoice-c16 | 26.3 | 26.6 | 16.9 | 17.2* | 19.2 | 19.9 | 18.8 | 19.3 | 31.9 | 33.9 |
| chart-c1 | 17.1 | 17.1 | 15.7 | 16.3* | 15 | 15 | 15 | 15 | 18 | 19 |
| chart-c16 | 19.6 | 20.1 | 15.9 | 16.1* | 17.7 | 17.8 | 16.9 | 17.6 | 30.2 | 31.4 |
| assets-c1 | 9.95 | 10.4* | 10.2 | 10.5* | 7.66 | 8.03* | 7.35 | 7.73 | 9.84 | 10.3* |
| assets-c16 | 10.4 | 11 | 10.6 | 11.3* | 8.62 | 9.12* | 8.26 | 8.53* | 12.4 | 12.5 |
| long-table-c1 | 0.378 | 0.378 | 0.464 | 0.446 | 0.334 | 0.329 | 0.328 | 0.332 | 0.649 | 0.667 |
| long-table-c16 | 0.567 | 0.569 | 0.686 | 0.687 | 0.578 | 0.574 | 0.565 | 0.574 | 1.1 | 1.08 |

## Footprint

The range over all five runs.

| | .NET NativeAOT | .NET JIT | Rust |
| --- | ---: | ---: | ---: |
| Start to ready (ms) | 148 to 265 | 353 to 611 | 108 to 205 |
| Start to live without a browser (ms) | 112 to 192 | 274 to 486 | 74 to 135 |
| Idle server (MB) | 47 to 81 | 87 to 128 | 10 to 16 |
| Idle container (MB) | 69 to 99 | 78 to 113 | 55 to 59 |
| Container after a load (MB) | 160 to 211 | 187 to 255 | 88 to 91 |
| Own image layers, compressed (MB) | 13.3 to 14.1 | 49.4 to 52.0 | 4.7 to 5.0 |

A server that only answers needs 72 to 132 ms to be live. Rust needs 2 to 4 ms more than that, and .NET 40 to 60.
Both images are about 700 MB unpacked, nearly all of it Chrome.

## Build

GitHub's runners, four CPUs:

| Seconds | NativeAOT publish | JIT publish | `dotnet build` | `dotnet build`, no analyzers | Rust debug | Rust release |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Clean, dependencies downloaded | 53.7 to 76.9 | 10.9 to 16.7 | 12.7 to 18.4 | 8.2 to 12.1 | 50.2 to 73.3 | 131.3 to 168.9 |
| Server's own code, dependencies compiled | 52.3 to 74.9 | 9.6 to 14.5 | 11.4 to 16.4 | 6.9 to 10.2 | 8.0 to 12.9 | 67.6 to 81.9 |
| After a one-line engine change | 51.7 to 72.0 | 6.9 to 10.4 | 8.5 to 12.8 | 4.9 to 7.1 | 1.8 to 5.6 | 65.7 to 79.0 |
| Peak memory (GB) | 2.7 to 3.1 | 0.5 to 0.8 | 0.6 to 0.9 | 0.5 to 0.8 | 0.8 to 1.1 | 1.2 to 2.0 |

The Mac, eight CPUs:

| Seconds | NativeAOT publish | JIT publish | `dotnet build` | `dotnet build`, no analyzers | Rust debug | Rust release |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Clean, dependencies downloaded | 35.0 | 5.9 | 7.0 | 4.7 | 23.4 | 76.4 |
| Server's own code, dependencies compiled | 33.9 | 5.0 | 6.1 | 3.7 | 8.0 | 51.2 |
| After a one-line engine change | 33.2 | 3.1 | 4.3 | 2.7 | 3.9 | 49.9 |
| Peak memory (GB) | 3.2 | 0.9 | 0.9 | 0.8 | 1.2 | 2.0 |

NuGet packages arrive compiled and crates as source, so a clean Rust build includes its dependencies. After a small
change a Rust debug build beats `dotnet build` with its analyzers; without them the two are close, and on ARM64 .NET
is slightly ahead.

## Behaviour

The black-box suite has 256 tests pinned to the .NET server. .NET passes all of them on every machine. Rust passes
252; the other four pin places where .NET contradicts its documentation and Rust follows it.

## What was expected

| Hypothesis | Outcome |
| --- | --- |
| Within 10% in throughput and CPU per document | **Right.** At most 6% |
| At most half the server CPU per request | **Partly.** 24 to 63% less: over half for the smallest requests and usually for the largest document, not for large PDFs |
| Server memory at most a third | **Mostly.** Not for the image-heavy and 49-page documents with 16 clients on x86-64 |
| Container memory falls much less than the server's | **Right** |
| Start-up about equal | **Wrong.** Rust is ready 23 to 27% sooner |
| A Rust release build is slower than the JIT's and comparable to NativeAOT's | **Half right.** It takes about twice as long as NativeAOT's |

## How far to trust this

- **Noise.** `atli` ran under two names in every suite. Of about 650 such comparisons, two differed by the rank test:
  settled memory in one cell of one run.
- **The Mac was busy.** Other programs ran during much of it, above all during start-up and memory, and one suite was
  interrupted and resumed. Its results agree with GitHub's.
- **Discarded.** On x86-64, two cells of the stub suite have no Rust number: Rust kept the stub too busy.
- **Limits of the setup.** Every container had two CPUs and 2 GB. Smaller ones were not tested, and neither was
  production traffic.
- **The Rust server is new.** It was written by a model from the .NET source and has not run in production.

## Data

Runs: GitHub Actions [first](https://github.com/atlitech/reports/actions/runs/51203185563) (`2d5d503`) and
[second](https://github.com/atlitech/reports/actions/runs/51203811242) (`0b5a5ad`, which changed only a test and the workflow), and an Apple
M1 Max. Medians, ranges, and verdicts of every metric:

- [github-amd64-run1](2026-12-22-rust-vs-dotnet-github-amd64-run1.csv)
- [github-amd64-run2](2026-12-22-rust-vs-dotnet-github-amd64-run2.csv)
- [github-arm64-run1](2026-12-22-rust-vs-dotnet-github-arm64-run1.csv)
- [github-arm64-run2](2026-12-22-rust-vs-dotnet-github-arm64-run2.csv)
- [mac-arm64](2026-12-22-rust-vs-dotnet-mac-arm64.csv)
