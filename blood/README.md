# The Reports server in Blood

An experiment: the same server as in [`rust/`](../rust), in the language [Blood](https://github.com/anomalyco/blood) 0.0.22, to
see how far it gets and how it compares. It is not for production. Blood is at an early stage, and its cryptography has not been
audited.

It is one thread with one loop. Clients and Chrome are state machines, and nothing in the loop waits for anything else.

## Scoreboard

Both servers run the same tests (`rust/conformance`) and the same race (`rust/bench/compare.ts`), next to the same Chrome.

### Behaviour

The Blood server runs 269 of the shared tests with `blood/test.sh IMAGE`; those for gateway mode and tracing are left out, because it
has neither. The Rust server is the reference.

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
| 12 | 217 of 224 | Chrome is replaced, closed when idle, and explained when it fails; frames, full disks, OpenAPI |
| 13 | 219 of 224 | messages from Chrome that are too long are skipped |
| 14 | 219 of 224 | a Chrome that opens no page is replaced at once |
| 17 | 243 of 250 | access tokens, rules for settings, the drain delay, the age of connections; 26 more tests |
| 18 | 243 of 250 | Blood 0.0.22; all images before had 0.0.20 |
| 19 | 262 of 269 | assets from approved origins; 19 more tests |

### Race against the Rust server

Each change is that of the Blood server against the Rust server with Chrome 159, in small containers on an Apple M1 Max that had other
work to do. In brackets is the 99.5% interval. "Same" means that no difference could be shown, not that there is none.

| Image | Container memory, peak | Server memory, peak | Server CPU per PDF | CPU per PDF | PDFs per second |
| ---: | --- | --- | --- | --- | --- |
| 5 | +9.4%, worse | −50% | −27% | same | same |
| 8 | +10.0%, worse (+5.5 to +11.9) | −45% (−51 to −37) | −27% (−39 to −14) | same (−18 to +12) | same (−10 to +22) |
| 10 | +0.9%, same (−0.4 to +2.1) | −43% (−53 to −39) | same (−25 to +1) | same (−14 to +12) | same (−14 to +18) |
| 14 | +0.3%, same (−0.6 to +2.1) | −49% (−54 to −42) | −14% (−37 to −1) | same (−17 to +21) | same (−21 to +20) |
| 18 | +0.3%, same (−3.1 to +2.7) | −48% (−56 to −44) | −27% (−41 to −14) | same (−21 to +17) | same (−15 to +29) |

Nearly all of the memory and the CPU time is Chrome's, which is why a server that needs half as much changes so little for the pod.

- Up to image 9 the next page was opened while Chrome still closed the last one. Each has a process of its own, and the pod needed the
  memory of both.
- Documents with large images are where this server does worse. Image 10 took 40% more server CPU for them than Rust, because it
  checked JSON byte by byte. Image 14 still took 19% more (+6 to +68), about 1 ms of the 110 ms that such a PDF costs. With image 18
  no difference could be shown (−2%, −32 to +25).
- Image 14 took longer from its start until it was ready in one of three scenarios (+37%, +3 to +123). Over all three no difference
  could be shown (+14%, −2 to +72).

The program is 1.3 MB, Rust's 10 MB. It has about 5,000 lines, tests included, and does less.

The seven that fail:

- Three need gateway mode.
- Two run Chrome over a WebSocket, which this server does not do.
- One expects a port of the server's own proxy. This one points Chrome at a port where nobody listens.
- One breaks Chrome at a moment when this server has a page in reserve, so that the next conversion still succeeds. That it gets unready
  after that, and ready again once Chrome works, was checked by hand.

`blood/check-tokens.ts IMAGE` checks what the shared tests do not: that signing keys are only taken from an identity provider with a
trusted certificate for its own name.

`blood/check-assets.ts IMAGE` does the same for assets, because the shared tests fetch theirs without TLS: certificates, responses that
are cut off, and that no connection, file or process is left behind.

### Building

In seconds, on an Apple M1 Max with every download done before, with Blood 0.0.20.

| | Rust | Blood |
| --- | ---: | ---: |
| Release, from scratch | 100 | 1.8 |
| Release, after a change of one line | 63 to 68 | 0.8 |
| The same with Rust's `quick` profile | 44 and 1.4 | |
| Debug, from scratch, and after a change | 28 and 1.7 | 1.8 and 0.5 |
| Only checked, from scratch, and after a change | 21 and 0.7 | 2.4 and 0.1 |

It is not the same work: Rust compiled 36,000 lines and 313 packages with its most thorough optimization, Blood 3,400 lines.

## What is missing

- Gateway mode, tracing
- Assets are asked for uncompressed, and a compressed one is refused. Each has a connection of its own.
- Access tokens signed with PS256 and its like. Signatures are checked by OpenSSL, and not by Blood's own cryptography.
- Redirects of the identity provider are not followed.
- It hangs with desktop Chrome on macOS.

`test_what_comes_after_the_print_is_harmless` failed once in 56 runs, with an image before 9, and why is not known.

## Running it

The compiler comes from the installer in Blood's repository. In this directory:

    blood check
    blood test
    bun openapi.ts    # after a change to the Rust server's OpenAPI document

In the directory above, with Docker:

    docker build -t reports-server-blood -f blood/Dockerfile .
    blood/test.sh reports-server-blood
    blood/check-tokens.ts reports-server-blood
    blood/check-assets.ts reports-server-blood
    bun rust/bench/compare.ts --base <an image of the Rust server> --candidate reports-server-blood --only load

The image is the Rust server's (by default the published 0.27.0-preview.1) with the program replaced, so that the comparison is one of servers and not of Chromes.
