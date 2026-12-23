# Measuring the Rust server

| Question | Command |
| --- | --- |
| Did my change make it better or worse than the last round? | `python3 rust/bench/compare.py` (15 minutes) |
| Quickly, while others use the machine? | `compare.py --only counts,size` (1 to 3 minutes; needs no quiet) |
| For one kind of document, or one pod size? | `compare.py --only load --cells images@1` (4 minutes a cell) |
| Everything? | `compare.py --set full`, or start the workflow [Rust performance](../../.github/workflows/rust-performance.yml) |
| Between two versions? | `compare.py --base REV --candidate REV`; names of images work as well |
| Against .NET? | `compare.py --base dotnet` |
| What cost the CPU, the instructions, the memory? | `profile.sh cpu`, `instructions`, or `allocations` |
| Which DevTools command does a PDF wait for? | `profile.sh devtools --document images` |
| Can I trust the tool? | `selftest.py` (7 minutes): a handicap must be found, the same image must not differ |
| Does the stub still do what Chrome does? | `run.py trace --variants rust`, after `run.py images --variants rust` |

It needs Docker and Python 3.11, and builds the rest. Raw results and summaries are in `work/`, which Git ignores.

## Reading the summary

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

On a Mac, a pod that is mostly idle runs on slow cores, and its CPU per PDF looks up to four times higher. compare.py
therefore keeps the other cores busy with loops of the lowest priority while it measures, and warns when cores were slow
or something else used the machine. Two comparisons on one machine wait for each other.

## At the end of a round

1. `compare.py --candidate HEAD --only counts,size --record` adds the counts and sizes to [history.csv](history.csv).
   Times and memory are not kept there, because they depend on the machine.
2. Tag the commit `rust-round-N` and push the tag. It is what the next round is compared with.

## The experiments before

`run.py` has the suites of [EXPERIMENT.md](../EXPERIMENT.md), which compared the server with .NET and the pipe with the
WebSocket. Use it to reproduce [their results](../../benchmarks/results/2026-12-22-rust-vs-dotnet.md), not for new work.
