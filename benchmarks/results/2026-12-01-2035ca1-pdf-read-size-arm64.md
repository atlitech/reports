# Chromium PDF read size on Linux ARM64

**Keep the 1 MiB default.** With 720 KiB reads, median paired peak memory rose 3.58% with one client and fell 0.88% with sixteen. At sixteen clients, two runs of the identical control already differed by 2.26% in peak memory. At one client the smaller reads also reduced throughput by more than 3% in two of five comparisons. The shared default has to serve both workloads.

A full 1 MiB read encodes to 1,398,104 bytes of Base64 in a Chromium DevTools reply. The receive loop grows a pooled buffer to 2 MiB for that message and releases it after dispatch. A 720 KiB read encodes to 983,040 bytes and leaves room for the reply envelope in a 1 MiB buffer. The 7,186,708-byte fixture needs ten data chunks at the smaller size versus seven at the default. [Receive loop](../../src/Atli.Reports.Engine/Chromium/Connection/DevToolsConnection.cs) · [PDF transfer](../../src/Atli.Reports.Engine/Pdf/ChromiumPdfGenerator.cs)

## Results

All 860 measured PDFs and 107 warm-ups were 49 pages and 7,186,708 bytes. The 24 containers recorded zero OOM kills and zero restarts. Each read-size column is the median of five runs. Paired change is the median of the five within-pair percentage changes. The last column is the change between two additional runs of the 1 MiB control. [Per-run data](2026-12-01-2035ca1-pdf-read-size-arm64.csv)

| Clients | Metric | 1 MiB | 720 KiB | Paired change | Paired range | Control repeat |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | Peak cgroup memory (MiB) | 687.0 | 702.4 | +3.58% | -4.89% to +15.22% | -4.08% |
| 1 | PDFs/s | 0.724 | 0.707 | -2.49% | -5.88% to +1.14% | +1.13% |
| 1 | CPU seconds/PDF | 1.600 | 1.635 | +2.18% | -1.86% to +6.21% | -1.58% |
| 1 | First body p95 (ms) | 1,410 | 1,439 | +2.26% | -5.10% to +9.84% | -4.16% |
| 1 | Completion p95 (ms) | 1,475 | 1,479 | +2.08% | -5.02% to +7.67% | -4.11% |
| 16 | Peak cgroup memory (MiB) | 1,228.1 | 1,210.8 | -0.88% | -4.99% to +1.44% | -2.26% |
| 16 | PDFs/s | 1.145 | 1.158 | +1.31% | -1.66% to +3.52% | -1.65% |
| 16 | CPU seconds/PDF | 1.743 | 1.729 | -0.85% | -2.19% to +1.60% | +1.10% |
| 16 | First body p95 (ms) | 14,108 | 13,872 | -1.64% | -3.54% to +1.16% | +4.09% |
| 16 | Completion p95 (ms) | 14,214 | 14,000 | -1.72% | -3.63% to +1.03% | +3.95% |

Each run measured 21–23 requests at one client or 48–50 at sixteen. The memory figures include Chromium and startup. The experiment addresses the end-to-end behavior of this tagged ledger workload on Linux ARM64. Pool allocation counts and other report shapes would require separate measurements.

## Method

Both Linux ARM64 NativeAOT images were built from commit `2035ca1` with .NET SDK 11.0.100 and the release Dockerfile. The candidate changed `ChromiumPdfGenerator.DefaultReadChunkSize` from `1024 * 1024` to `720 * 1024`. Both used the same Chrome for Testing 158.0.8127.91 binary, Chromium seccomp profile, two CPUs, and 2 GiB of container memory with swap disabled. The host was an Apple M1 Max with 64 GiB of RAM running OrbStack. [Engine read size](../../src/Atli.Reports.Engine/Pdf/ChromiumPdfGenerator.cs) · [Load methodology](../README.md#methodology)

The HTTP load driver used the 2,400-row long-table fixture and tagged A4 output. Each run used a fresh container for each concurrency level, warmed for three seconds, drained the warm-up requests, then issued requests for thirty seconds and drained outstanding work. Two runs of the 1 MiB build measured run-to-run variation. Five pairs compared the two sizes, alternating which build ran first. [Fixture](../fixtures/long-table.html) · [Per-run measurements](2026-12-01-2035ca1-pdf-read-size-arm64.csv)

Peak memory is the lifetime cgroup high-water mark for the server and Chromium, including startup and warm-up. CPU seconds per PDF and throughput cover the measured requests. Completion p95 is the nearest-rank percentile of request duration. The load driver also recorded first-body p95 at the first nonempty HTTP response read. Each PDF was checked for its header, trailer, page count and size.

To repeat the comparison, build the release server at the measured commit and build a second image with the one-line read-size change. Run the following command for each image in the order recorded in the CSV, using a unique run name each time. The standard driver records completion, throughput, CPU and cgroup peak. First-body timing used an instrumented driver.

```sh
ATLI_IMAGE="$image" benchmarks/run.sh --no-build --targets atli --fixtures long-table \
  --concurrency 1,16 --warmup 3 --duration 30 --cpus 2 --memory 2g --name "$run_name"
```
