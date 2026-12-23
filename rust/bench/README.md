# Measuring the Rust server

| Question | Command |
| --- | --- |
| Is my change better or worse? A first answer | `bun rust/bench/quick.ts` (a minute for each document, and the build) |
| Better or worse than the last round? The last word | `bun rust/bench/compare.ts` (15 minutes) |
| While others use the machine? | `compare.ts --only counts,size` (1 to 3 minutes; needs no quiet) |
| For one kind of document, or one pod size? | `compare.ts --only load --cells images@1` (4 minutes a cell) |
| Everything? | `compare.ts --set full`, or start the workflow [Rust performance](../../.github/workflows/rust-performance.yml) |
| Between two versions? | `compare.ts --base REV --candidate REV`; names of images work as well |
| Against .NET? | `compare.ts --base dotnet` |
| What cost the CPU, the instructions, the memory? | `profile.sh cpu`, `instructions`, or `allocations` |
| Which DevTools command does a PDF wait for? | `profile.sh devtools --document images` |
| Can I trust the tool? | `selftest.ts` (7 minutes): a handicap must be found, the same image must not differ |
| Does the stub still do what Chrome does? | `trace.ts` |

Each needs Docker and [Bun](https://bun.sh) 1.5.0, says more with `--help`, and builds the rest. Raw results and summaries are
in `work/`, which Git ignores.

## The quick comparison

`quick.ts` runs both servers at the same time and lets them take turns of a second, A B B A. It cannot see changes of the
Dockerfile, of start-up, or of the server's own instructions.

Two containers of the same server differ by more than their turns do, so each pair of containers counts as one sample. How
much pairs differ was measured on GitHub's runners of both architectures with 48 pairs of the same server: by 1.1% in CPU per
PDF, 1.7% in PDFs per second, 2.3% in median latency, and 1.4% in memory (standard deviations; `long` has its own). Three
pairs therefore see a change from 1.8% in CPU per PDF, 2.8% in PDFs per second, 3.8% in latency, and 2.3% in memory, and call
the same server different in under 1% of the comparisons. A change of just that size shows every second time, and one half as
large again nine times in ten. When the pairs of a run differ more, its intervals grow, and beyond
three times that it says that the machine is too busy. The constants are at the top of [quick.ts](quick.ts), and
[its test](quick.test.ts) repeats the check on recorded turns.

## Reading the summary of compare.ts

The first line is the verdict, and then come two groups of numbers:

- **What users notice** decides: CPU for each PDF, PDFs per second, latency, container memory, and start. One of these over
  its allowance in [budget.toml](budget.toml), in one scenario or in all together, is `FAIL`.
- **What explains it** only warns: the server's own CPU, memory, instructions, and allocations, and sizes. They repeat
  better than times and say where to look, but nobody notices them by themselves. They fail beyond a wide **stop**, which
  is absolute, so that many small steps cannot add up to anything.

`UNCLEAR` is too noisy, has too few blocks, or measured nothing that users notice (`--only counts,size`).

- **Before and now** are medians. **Change** and its interval come from pairs, measured one right after the other in
  alternating order, so the machine's drift cancels. All scenarios count alike.
- **Not distinguished** is not "the same". The number beside it is how much worse the candidate could still be.
- **Over budget** means that the whole interval is beyond the allowance.
- **Accepted** is a loss that was worth its price. It is an entry of its own in `budget.toml`, for one number of one
  scenario, with the commit that caused it and the reason. It is forgiven against versions from before that commit and
  shown with its reason; a version that has the commit gets the usual allowance again. So nobody raises an allowance for
  good, and nobody moves the base to make a loss disappear.
- **Luck.** Comparing a version with itself shows some small difference in 1 of 30 summaries and an excess in about 1 of
  3,000 (simulated from runs on GitHub's machines). With ten blocks, a loss of 3% in CPU per PDF or PDFs per second is
  always seen, 2% nine times in ten, 1% one time in three. Memory and start-up need about 5 to 8%. More `--blocks` see more.

## What is measured

A **cell** is a scenario and a pod's CPUs, such as `short@0.5`. The scenarios are `short` (one-page invoice), `images`
(11 images), `scripted` (a chart that signals when it is ready), and `long` (49 pages, 2 GB instead of 1).

- **load**: a new container for each run. Start to ready and to the first PDF, then CPU, latency, and memory with twice
  as many clients as conversions fit. CPU and memory are the whole container's, as Kubernetes counts them.
- **counts**: the server alone under valgrind, with a [stub](../crates/fake-browser) instead of Chrome. They repeat
  within 1%, on any machine of one architecture.
- **size**: the binary and the image, also compressed as a registry stores it.

What it cannot see: many pods on one node, waiting for a node to pull the image, traffic that comes in bursts, memory
growth over hours, how a PDF looks (`conformance/`), and changes of Chrome's work smaller than the noise.

On a Mac, a pod that is mostly idle runs on slow cores, and its CPU per PDF looks up to four times higher. compare.ts
therefore keeps the other cores busy with loops of the lowest priority while it measures, and warns when cores were slow
or something else used the machine. Two comparisons on one machine wait for each other.

## At the end of a round

1. `compare.ts --candidate HEAD --only counts,size --record` adds the counts and sizes to [history.csv](history.csv).
   Times and memory are not kept there, because they depend on the machine.
2. Tag the commit `rust-round-N` and push the tag. It is what the next round is compared with.

## The experiments before

[EXPERIMENT.md](../EXPERIMENT.md) compared the server with .NET, and the pipe with the WebSocket. Repeat them from the tag
`rust-round-3`, which still has their runner and workflow. For new work, `compare.ts --base dotnet` compares with .NET.
