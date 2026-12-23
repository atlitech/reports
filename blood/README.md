# The Reports server in Blood

An experiment: the same server as in [`rust/`](../rust), in the language [Blood](https://github.com/anomalyco/blood) 0.0.20, to
see how far it gets and how it compares. It is not for production. Blood is at an early stage, and its cryptography has not been
audited.

It is one thread with one loop. Clients and Chrome are state machines, and nothing in the loop waits for anything else.

## Scoreboard

Both servers run the same tests (`rust/conformance`) and the same race (`rust/bench/compare.ts`), next to the same Chrome.

### Behaviour

The Blood server runs 224 of the shared tests; those for gateway mode, JWT, allow-listed images and tracing are left out, because it
has none of that. The Rust server is the reference.

| Image | Tests passed | What was new |
| ---: | ---: | --- |
| 2 | 88 of 146 | conversions |
| 3 | 132 of 197 | static documents, signals, safety |
| 4 | 142 of 197 | fixes |
| 6 | 161 of 224 | API keys, limits per caller, metrics, memory limits for Chrome |
| 7 | 177 of 224 | keys checked before the body, turns between callers, page ranges |
| 8 | 179 of 224 | documents that break the rules while they are printed |
| 9 | 198 of 224 | deadlines, limits for uploads and bodies, charsets, positions of JSON errors |
| 10 | 199 of 224 | one page at a time |
| 11 | 199 of 224 | a faster check of large bodies |

### Race against the Rust server

Each change is that of the Blood server against the Rust server with Chrome 159, in small containers on an Apple M1 Max that had other
work to do. In brackets is the 99.5% interval. "Same" means that no difference could be shown, not that there is none.

| Image | Container memory, peak | Server memory, peak | Server CPU per PDF | CPU per PDF | PDFs per second |
| ---: | --- | --- | --- | --- | --- |
| 5 | +9.4%, worse | −50% | −27% | same | same |
| 8 | +10.0%, worse (+5.5 to +11.9) | −45% (−51 to −37) | −27% (−39 to −14) | same (−18 to +12) | same (−10 to +22) |
| 10 | +0.9%, same (−0.4 to +2.1) | −43% (−53 to −39) | same (−25 to +1) | same (−14 to +12) | same (−14 to +18) |

Nearly all of the memory and the CPU time is Chrome's, which is why a server that needs half as much changes so little for the pod.

- Up to image 9 the next page was opened while Chrome still closed the last one. Each has a process of its own, and the pod needed the
  memory of both.
- Image 10 took 40% more server CPU than Rust for documents with large images, because it checked JSON byte by byte. Image 11 does not
  any more: against image 8 it is the same (+3.7%, −25 to +37). It has not had a full race against Rust.

The program is 0.9 MB, Rust's 10 MB. It has about 3,000 lines, tests included, and does much less.

## What is missing

- The browser is never replaced after a number of conversions, nor closed when idle, and profiles of a server that was killed stay.
- A conversion that outlasts the time for shutting down is not cut off.
- Errors when Chrome is missing, or exits at once, do not say what to do.
- `/openapi/v1.json`
- Some documents with frames, or with a load event that never comes, are printed at another time than by the Rust server.
- PDFs larger than Chrome's temporary directory get another error.
- JWT, allow-listed images, gateway mode, tracing
- It hangs with desktop Chrome on macOS.

One failure is open: `test_what_comes_after_the_print_is_harmless` failed once in 46 runs, and why is not known.

## Running it

The compiler comes from the installer in Blood's repository. In this directory:

    blood check
    blood test

In the directory above, with Docker:

    docker build -t reports-server-blood --build-arg RUST_IMAGE=<an image of the Rust server> -f blood/Dockerfile .
    bun rust/conformance/run.ts --image reports-server-blood -j 3 -k test_static
    bun rust/bench/compare.ts --base <an image of the Rust server> --candidate reports-server-blood --only load

The image is the Rust server's with the program replaced, so that the comparison is one of servers and not of Chromes.
