#!/bin/bash
# Counts what the server does per request, behind the DevTools stub, and prints a JSON object: instructions (in user
# space, from callgrind) and bytes allocated (from dhat).
#   counts.sh SERVER BODY PDF_BYTES REQUESTS
# Nothing here measures time, so several may run side by side and a busy machine does no harm.
set -euo pipefail
server=$1 body=$2 pdf=$3 requests=$4 warmup=20
export ReportsServer__Authentication__Mode=None ASPNETCORE_HTTP_PORTS=8080
export ReportsEngine__Browser__ExecutablePath=/tools/fake-browser ReportsEngine__Browser__MaxConversionsPerProcess=0
export ReportsEngine__Browser__EnvironmentVariables__FAKE_BROWSER_PDF_BYTES=$pdf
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
# dhat has no switch, so the start is taken out as the difference of two lengths.
allocated() {
  begin --tool=dhat --dhat-out-file=/tmp/dhat.out
  post "$1"
  finish
  sed -n 's/.*Total: *\([0-9,]*\) bytes.*/\1/p' /tmp/valgrind.log | tr -d ,
}

begin --tool=callgrind --instr-atstart=no --callgrind-out-file=/tmp/callgrind.out
post "$warmup"
callgrind_control -i on "$pid" >/dev/null
post "$requests"
callgrind_control -i off "$pid" >/dev/null
finish
instructions=$(sed -n 's/^totals: *//p' /tmp/callgrind.out | head -1)
few=$(allocated "$warmup")
many=$(allocated $((warmup * 3)))
echo "{\"per_request\": $((instructions / requests)), \"allocated\": $(((many - few) / (warmup * 2)))}"
