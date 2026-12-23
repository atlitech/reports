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

