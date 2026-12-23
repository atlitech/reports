# The server under valgrind, behind the DevTools stub: instructions per PDF, and allocations.
FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends valgrind curl procps strace linux-perf && rm -rf /var/lib/apt/lists/*
COPY --from=rustexp-bench:tools /tools /tools
COPY counts.sh /counts.sh
