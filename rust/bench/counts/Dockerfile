# The server under valgrind, behind the DevTools stub: instructions and allocations per PDF.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS counts
RUN apt-get update && apt-get install -y --no-install-recommends valgrind curl && rm -rf /var/lib/apt/lists/*
COPY --from=rustexp-compare:tools /tools /tools
COPY counts.sh /counts.sh

# And under perf, for profile.sh. binutils has c++filt, which knows Rust's names where perf does not.
FROM counts AS profile
RUN apt-get update && apt-get install -y --no-install-recommends linux-perf binutils && rm -rf /var/lib/apt/lists/*
