#!/usr/bin/env bash
# Runs the real .NET client library against the Rust server: conversions, every kind of error, and retries.
#   run.sh IMAGE
# The conformance suite pins what the server says; this pins that src/Atli.Reports.Client understands it. It
# needs Docker and the .NET SDK of global.json, and is no part of the .NET solution.
set -euo pipefail
cd "$(dirname "$0")"
image=${1:?"Usage: run.sh IMAGE"}
repository=$(cd ../.. && pwd)
name=rustexp-dotnet-client-$$
trap 'docker rm --force --volumes "$name" "$name-broken" >/dev/null 2>&1 || true' EXIT

settings=(--env ReportsServer__Authentication__Mode=ApiKey)
# The one in Check.cs. A secret has 43 characters.
secret=0123456789abcdefghijklmnopqrstuvwxyzABCDEFG
key() {
  local prefix=ReportsServer__Authentication__ApiKeys__$1 hash
  hash=$(printf %s "$2.$secret" | openssl dgst -sha256 -binary | base64)
  settings+=(--env "${prefix}__Id=$2" --env "${prefix}__CallerId=$2" --env "${prefix}__Hash=$hash" --env "${prefix}__Permissions__0=$3")
}
key 0 app reports.convert
key 1 reader reports.diagnostics
key 2 hasty reports.convert
settings+=(
  --env ReportsServer__Callers__0__CallerId=hasty
  --env ReportsServer__Callers__0__Limits__MaxConcurrentRequestsPerCaller=1
  --env ReportsServer__Callers__0__Limits__RequestTimeout=00:00:01
  --env ReportsEngine__Concurrency__MaxConcurrentConversions=1
  --env ReportsEngine__Concurrency__MaxQueueLength=0
)
start() {
  docker run --detach --name "$1" --security-opt "seccomp=$repository/deploy/seccomp/chromium.json" \
    --memory 2g --publish 127.0.0.1::8080 "${settings[@]}" "${@:2}" "$image" >/dev/null
}
url() {
  echo "http://$(docker port "$1" 8080/tcp | head -n 1)"
}
start "$name"
start "$name-broken" --env ReportsEngine__Browser__ExecutablePath=/missing
dotnet build --nologo --verbosity quiet Check.cs
for server in "$name" "$name-broken"; do
  curl --silent --fail --output /dev/null --retry 60 --retry-delay 1 --retry-all-errors "$(url "$server")/health/live"
done
dotnet run --no-build Check.cs -- "$(url "$name")" "$(url "$name-broken")" "$repository/benchmarks/fixtures" || {
  docker logs --tail 20 "$name" >&2
  exit 1
}
