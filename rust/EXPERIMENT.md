# Experiment: the Reports server in Rust

Written on 2026-12-22, before any Rust number existed. Results are in
[benchmarks/results](../benchmarks/results/2026-12-22-rust-vs-dotnet.md); changes to this protocol after the first measurement are listed under [Amendments](#amendments).

The experiments are finished. To repeat them, check out the tag `rust-round-3`: it has their runner, `rust/bench/run.py`, and
their workflow, `rust-benchmark.yml`, which later versions do not. [bench/README.md](bench/README.md) says how the server is
measured now, against .NET too.

## Question

What does a Rust implementation of the Reports server change, compared with the .NET 11 one, in
throughput, latency, memory, CPU, start-up, binary and image size, and build time?

## What is ported

| In scope | Out of scope, and why |
| --- | --- |
| `Atli.Reports.Engine`: browser lifecycle, DevTools transport, isolation, queueing, streaming, network policy, health, telemetry | `Atli.Reports.Blazor*`: renders Razor components, which only exist in .NET |
| `Atli.Reports.Server`, integrated mode: `/convert`, authentication, admission, OpenAPI, health | `Atli.Reports.Blazor.Tailwind*`: MSBuild tasks and Roslyn analysis |
| `Atli.Reports.Server`, gateway mode, and the parts of `Atli.Reports.Hosting` and `Atli.Reports.Client` it uses | `Atli.Reports.Aspire.*`: Aspire integrations are .NET packages |
| | `Atli.Reports.Provisioner`: a separate Azure control-plane service, not on the conversion path |

The gateway is in scope although no benchmark calls it, because the .NET binary contains it. Without
it, binary size and build time would compare different programs.

## Variants

| Name | Server |
| --- | --- |
| `atli` | .NET 11, NativeAOT: the image that ships |
| `atli-jit` | The same source, framework-dependent on CoreCLR |
| `rust` | The Rust port, release profile |

All run in the same runtime base image with the same Chrome, fonts, seccomp profile, user, and limits.
Only `/app` (and, for `atli-jit`, the shared framework) differs.

## Hypotheses

1. **End to end, the difference is small.** Chromium does most of the work, so `rust` is within 10% of
   `atli` in docs/s and CPU per document on every fixture.
2. **Server overhead falls clearly.** With the browser replaced by a stub, `rust` uses at most half the
   server CPU per request of `atli`.
3. **Server memory falls the most.** The server process's own resident memory under load is at most a
   third of `atli`'s.
4. **Container memory falls much less** than process memory, because the browser holds most of it.
5. **Start-up to ready is about equal**, since launching Chrome dominates.
6. **A clean release build of `rust` is slower to compile than the .NET JIT build,** and comparable to
   the NativeAOT publish. No direction is predicted for incremental builds.

A hypothesis that turns out wrong is reported as wrong.

## Measurements

**Parity comes first.** `conformance/` holds black-box HTTP tests that start a server binary and know
nothing of its language. They must pass against the .NET server before they count as a specification,
and then against the Rust server. No performance number is reported for behaviour that fails them;
known differences are listed with the results.

| Suite | Measures | Browser |
| --- | --- | --- |
| A. End to end | docs/s, latency percentiles, CPU s/doc, container memory; the four fixtures, concurrency 1, 4, 16 | Real Chrome |
| B. Server overhead | requests/s, latency, *server-process* CPU per request and resident memory, by PDF size and HTML size | `fake-browser`, a DevTools stub |
| C. Footprint | Idle and loaded server memory, time to live and to ready, binary size, image size without the shared layers | Real Chrome |
| D. Build | Clean with dependencies cached, clean without, and incremental after an engine edit; debug and release | None |

Suite B is what compares the two servers. Suite A says how much of that a user would notice.

## Rules

- **Order.** Variants are interleaved (A B C, C B A, …), never one variant's runs in a block, so drift
  in the machine's load hits all of them.
- **Repeats.** At least five per cell. Report the median and the full range. A difference smaller than
  the ranges' overlap is reported as "no measurable difference".
- **Noise floor.** `atli` is also measured against itself under a second name. A difference below that
  A/A spread is not a result.
- **Isolation.** Nothing else is built or tested during a measurement. The load average is recorded.
- **No tuning asymmetry.** Each server runs its shipped defaults. An optimization found for one side
  that applies to the other is noted. Allocator and profile choices for `rust` are chosen on suite B and
  reported with the alternatives.
- **The stub must not be the bottleneck.** Suite B reports the stub's CPU as well; a cell where the stub
  or the load generator is saturated is discarded.
- **Browser CPU is separated** from server CPU by reading per-process counters, not the container's.

## Threats to validity

- Docker on macOS runs in a Linux VM; absolute numbers will differ from a Linux host's.
- The host has eight fast and two slow cores, and the VM's CPUs are not tied to either. Other programs of its
  owner keep running.
- Results are for ARM64. The shipped NativeAOT build uses the SDK's default optimization (`-O`), the Rust
  build fat LTO and one codegen unit. Both target the baseline CPU; the JIT uses what it finds.
- Throughput in suite B is not a server's capacity: every conversion shares one connection to a stub with one
  thread. CPU per request is the number to read. In suite A, the CPUs are busy in nearly every cell, so
  throughput and CPU per document are one finding, not two.
- The .NET code has had months of tuning, and the Rust code is a first version.
- The Rust code was written by a model with the .NET source as its reference, so its design follows the
  .NET one. It answers "this design in Rust", not "the best Rust server".
- Lines of code and development time are not comparable for the same reason, and are not claimed.

## Amendments

Made on 2026-12-22, before the measured runs. Short trial runs had been made on a busy machine to test
the tooling; their results were deleted, but the trials had already shown that .NET binds its port only
after launching Chrome, and that the Rust server's bare start was faster.

1. **Verdicts.** The rule "a difference smaller than the ranges' overlap" weakens with every added run,
   since one slow run widens a range for good. Instead, a difference counts when an exact two-sided
   Mann-Whitney test gives p ≤ 0.01 (with five runs each: every run of one side above every run of the
   other) *and* the medians differ by more than the noise floor.
2. **Noise floor.** The larger of `atli` against `atli-b` in that cell and the median of that difference
   over the suite's cells.
3. **Start-up.** .NET launches the browser before it listens, so "live" and "ready" are the same moment.
   A second cell with `WarmUpOnStartup=false` times the server's own start.
4. **Suite B settings.** Conversion concurrency 32, caller limit 128, and no browser recycling, for every
   variant, so that neither queueing nor relaunching the stub is what gets measured.
5. **Suite D.** `atli` is built with `-p:NuGetAudit=false`: a security advisory published for
   `Microsoft.Bcl.Cryptography` 10.0.2 (NU1903) makes an uncached restore fail. Builds have no A/A
   control, so they are reported as ranges without verdicts.
6. **Allocator.** Chosen on three concurrent cells of suite B, five runs each, in a run of its own
   (`--name allocator`), so the choice is not made on the numbers that are reported. The rule, fixed
   before that run: keep glibc's allocator unless another lowers the median server CPU per request by more
   than 10% in at least two of the three cells without raising peak RSS by more than 25% in any.
7. **Known behaviour differences** are listed in [DIFFERENCES.md](DIFFERENCES.md).
8. **Independent review.** Two reviewers read the port and the benchmark before the measured runs. The port
   had two defects in how a response ends, now fixed and tested. The changes to the benchmark follow.
9. **Warm-up.** `atli-jit` is warmed for 30 s in suite A and 10 s in suite B, because it was still compiling
   after less; its server CPU per document fell from 10–17 ms to 3 ms between 3 s and 30 s. The compiled
   variants get 3 s. The JIT's first seconds are therefore not in the results.
10. **Repeats.** Seven per cell instead of five, so that one slow run cannot hide a difference.
11. **Suite A.** Concurrency 1 and 16; at 4 the servers already queue as at 16, since two conversions run at
    once. A 95th percentile needs 100 samples in a run, so slow documents have none.
12. **Suite C.** A server that only answers is started as well. The part of a start-up time it also needs is
    Docker's.
13. **Suite D.** `dotnet build` runs analyzers and style rules, `cargo build` runs no lints, so
    `dotnet-build-bare` leaves them out. NuGet packages arrive compiled and crates as source, so a clean
    Rust build includes its dependencies, and a further step times the server's own crates alone.
14. **Wording.** A failed test reads "not distinguished", which is not proof of equality. Suites A and B make
    about 250 comparisons, so one or two false differences are to be expected.
15. **A second set of measurements** runs on GitHub's Linux runners, x86-64 and ARM64
    (`rust-benchmark.yml`, in the tag `rust-round-3`). A cell is measured on one runner with all variants
    interleaved, and runners are never compared with each other. With four CPUs, suite B gives the server
    two, and the stub and the generator one each. The .NET image is built with the audit off, as in suite D.

The allocator run (amendment 6) kept glibc's: against it, mimalloc used 2 to 7% less CPU per request and
1.8 to 1.9 times the peak memory, and jemalloc the same CPU and 1.3 to 1.6 times the memory.

## Follow-up: a pipe instead of the WebSocket

Written on 2026-12-22, after the first results on GitHub's runners and before any measurement of the pipe.

Chromium also takes DevTools commands over two inherited descriptors (`--remote-debugging-pipe`), with a
zero byte after each JSON message instead of WebSocket frames. `ReportsEngine:Browser:Transport=Pipe` makes
the Rust engine use that, over a Unix socket pair. The default stays `WebSocket`, so the comparison with .NET
does not change.

`rust-pipe` is the `rust` image with that setting, compared with `rust` and its second name `rust-b` in suites
A, B, and C, by the rules above. In suite B the stub writes to the pipe in the pieces Chromium's source shows:
at most 64 KiB, and the terminator by itself.

Expected:

1. End to end, no document gets measurably faster: the Rust server is 1 to 4% of the CPU time of a PDF, and
   the transport only a part of that.
2. In suite B, large documents cost the server less CPU, because nothing is masked. Large PDFs can cost more,
   because they arrive in more pieces.
3. Memory and start-up do not change.

What it is for, apart from speed: no debugging port is open, and Chromium exits when the server's end of the
pipe closes, even if the server was killed.

## Follow-up: small containers

Written on 2026-12-22, after the results above and before any run of this one. The server will run in small
Kubernetes pods that scale out, and everything so far had two CPUs and 2 GB.

- **Speed.** The one-page invoice, the document with 11 images, and the 49-page table, with 0.5, 1, and 2 CPUs, 2 GB,
  and four clients. Seven runs, with `atli-b` as the control.
- **Start-up.** Container start to ready with the same CPUs and 1 GB. Twenty starts.
- **Fit.** One CPU and less and less memory, three runs each. A size fits when every request succeeds and the kernel
  kills no process.

On GitHub's runners, x86-64 and ARM64, by the rules above. `docker run --cpus` sets the same CPU quota as a pod's
limit; a pod without a CPU limit can use more.

Expected:

1. The gain in speed stays at a few percent at every size, because the server's share of a PDF's CPU time does not
   depend on how much CPU there is.
2. The gain in start-up grows as CPUs shrink, because .NET has more work to do before it listens.
3. Rust fits one-page and image-heavy documents into less memory. The 49-page table needs the same for both.
