#!/bin/bash
# Counts what the server does per request, behind the DevTools stub, and prints a JSON object: instructions (in user
# space, from callgrind), and bytes and blocks allocated (from dhat).
#   counts.sh SERVER BODY PDF_BYTES REQUESTS
# FAKE_IMAGES  the lengths of the document's image URLs, which Chrome sends back
# COUNT        instructions, allocations, or both (the default)
# OUT          where valgrind's own files go, for profile.sh
# Nothing here measures time, so several may run side by side and a busy machine does no harm.
set -euo pipefail
server=$1 body=$2 pdf=$3 requests=$4 warmup=20
count=${COUNT:-instructions allocations} out=${OUT:-/tmp}
export ReportsServer__Authentication__Mode=None ASPNETCORE_HTTP_PORTS=8080
export ReportsEngine__Browser__ExecutablePath=/tools/fake-browser ReportsEngine__Browser__MaxConversionsPerProcess=0
export ReportsEngine__Browser__EnvironmentVariables__FAKE_BROWSER_PDF_BYTES=$pdf
export ReportsEngine__Browser__EnvironmentVariables__FAKE_BROWSER_IMAGES=${FAKE_IMAGES:-}
export ReportsEngine__Browser__EnvironmentVariables__FAKE_BROWSER_LOG=/tmp/fake-browser.log
# One worker: otherwise the scheduler decides which thread takes a task, and the count varies by 0.3% instead of 0.1%.
export TOKIO_WORKER_THREADS=1
cd "$(dirname "$server")"

post() {
  curl -sf -o /dev/null -H 'content-type: application/json' --data-binary "@$body" "http://127.0.0.1:8080/convert?[1-$1]"
}
begin() {
  valgrind "$@" "$server" >/tmp/server.log 2>/tmp/valgrind.log &
  pid=$!
  for _ in $(seq 600); do
    if curl -sf -o /dev/null http://127.0.0.1:8080/health/ready; then return; fi
    sleep 0.1
  done
  cat /tmp/server.log /tmp/valgrind.log >&2
  exit 1
}
finish() {
  kill -TERM "$pid"
  wait "$pid" || true
}
# Valgrind can be told to begin and end, but it only listens while the server runs something, and an idle one may not
# for minutes. So everything is counted, and what is not of a request goes out as the difference of two lengths.
instructions() {
  begin --tool=callgrind --callgrind-out-file="$out/callgrind-$2.out"
  post "$1"
  finish
  sed -n 's/^totals: *//p' "$out/callgrind-$2.out" | head -1
}
# Prints bytes and blocks.
allocated() {
  begin --tool=dhat --num-callers=30 --dhat-out-file="$out/dhat-$2.json"
  post "$1"
  finish
  sed -n 's/.*Total: *\([0-9,]*\) bytes in \([0-9,]*\) blocks.*/\1 \2/p' /tmp/valgrind.log | tr -d ,
}

results=()
if [[ $count == *instructions* ]]; then
  few=$(instructions "$warmup" few)
  many=$(instructions $((warmup + requests)) many)
  results+=("\"instructions\": $(((many - few) / requests))")
fi
if [[ $count == *allocations* ]]; then
  read -r few_bytes few_blocks < <(allocated "$warmup" few)
  read -r many_bytes many_blocks < <(allocated $((warmup + requests)) many)
  results+=("\"allocated_bytes\": $(((many_bytes - few_bytes) / requests))")
  results+=("\"allocations\": $(((many_blocks - few_blocks) / requests))")
fi
if [ -s /tmp/fake-browser.log ]; then
  echo "The stub did not understand the server: $(head -n 3 /tmp/fake-browser.log)" >&2
  exit 1
fi
(IFS=,; echo "{${results[*]}}")
