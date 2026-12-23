#!/usr/bin/env bash
# Where the cost of a PDF comes from. Prints a short table and writes the full output.
#   profile.sh cpu           CPU by process of the pod and by function of the server, with Chrome (perf)
#   profile.sh instructions  the server's instructions per PDF by function, behind the DevTools stub (callgrind)
#   profile.sh allocations   the server's allocations per PDF by the code that asks for them (dhat)
#   profile.sh devtools      time and bytes per DevTools command, with Chrome
# Options: --revision REV (default: the working tree), --document short|images|scripted|long, --seconds N, --out DIR
#
# cpu, instructions, and allocations need the names of functions, so they build the server a second time with its
# symbols. The first time that takes minutes, then as long as compiling the change.
set -euo pipefail
cd "$(dirname "$0")"

usage() {
  sed -n '2,10s/^# \{0,1\}//p' "$0" >&2
  exit 64
}
mode=${1:-}
[[ $mode =~ ^(cpu|instructions|allocations|devtools)$ ]] || usage
shift
revision=worktree document=short seconds=10 out=
while [ $# -gt 0 ]; do
  [ $# -gt 1 ] || usage
  case $1 in
    --revision) revision=$2 ;;
    --document) document=$2 ;;
    --seconds) seconds=$2 ;;
    --out) out=$2 ;;
    *) usage ;;
  esac
  shift 2
done
out=${out:-$PWD/work/profile/$(date +%Y%m%d-%H%M%S)-$mode-$document}
mkdir -p "$out"
out=$(cd "$out" && pwd)
prefix=rustexp-profile-$$

settings=$(python3 profile_tables.py prepare "$revision" "$document" "$([ "$mode" = devtools ] && echo plain || echo symbols)")
# IMAGE, BUILDER, SOURCE (a temporary tree or the checkout), BODY, PDF, REQUESTS, IMAGES, SECCOMP
eval "$settings"

cleanup() {
  docker rm --force --volumes "$prefix-server" "$prefix-load" "$prefix-perf" >/dev/null 2>&1 || true
}
trap cleanup EXIT

symbols() {
  # The build stage of the server's own Dockerfile, so that the compiler, the crates, and the flags are the image's.
  # Frame pointers cost about 1%, and let perf follow calls. Cargo goes by the files' times, which say nothing
  # when one revision is built after another.
  docker run --rm --volume rustexp-profile-target:/symbols --volume "$out:/out" \
    --env CARGO_TARGET_DIR=/symbols --env CARGO_PROFILE_RELEASE_STRIP=none \
    --env CARGO_PROFILE_RELEASE_DEBUG=limited --env RUSTFLAGS="-C force-frame-pointers=yes" \
    "$BUILDER" sh -c 'find crates -name "*.rs" -exec touch {} + && cargo build --quiet --release --locked --offline -p reports-server --no-default-features --features system \
      && cp /symbols/release/reports-server crates/reports-server/appsettings.json /out/'
}

serve() {
  docker run --detach --name "$prefix-server" --security-opt "seccomp=$SECCOMP" --cpus 1 --memory 2g --memory-swap 2g \
    --env ReportsServer__Authentication__Mode=None "$@" "$IMAGE" >/dev/null
}

load() {
  docker run --rm --name "$prefix-load" --network "container:$prefix-server" --volume "$(dirname "$BODY"):/bodies:ro" \
    rustexp-compare:tools run --url http://127.0.0.1:8080/convert --body "/bodies/$(basename "$BODY")" \
    --ready /health/ready --warmup 2 "$@" >"$out/load.json"
}

case $mode in
  cpu)
    symbols
    serve --volume "$out/reports-server:/app/reports-server:ro"
    load --concurrency 2 --duration "$((seconds + 3))" &
    sleep 4
    docker run --rm --name "$prefix-perf" --privileged --pid "container:$prefix-server" --volume "$out:/out" \
      --volume "$PWD/counts/perf.sh:/perf.sh:ro" rustexp-compare:profile bash /perf.sh "$seconds" | tee "$out/cpu.txt"
    wait
    ;;
  instructions)
    symbols
    docker run --rm --network none --volume "$out:/out" --volume "$(dirname "$BODY"):/bodies:ro" \
      --env FAKE_IMAGES="$IMAGES" --env COUNT=instructions --env OUT=/out rustexp-compare:profile \
      bash -c '/counts.sh /out/reports-server "/bodies/$1" "$2" "$3" && for length in few many; do
        callgrind_annotate --threshold=100 "/out/callgrind-$length.out" >"/out/instructions-$length.txt"; done' \
      - "$(basename "$BODY")" "$PDF" "$REQUESTS" >"$out/counts.json"
    python3 profile_tables.py instructions "$out"/instructions-{few,many}.txt "$REQUESTS" | tee "$out/instructions.txt"
    ;;
  allocations)
    symbols
    docker run --rm --network none --volume "$out:/out" --volume "$(dirname "$BODY"):/bodies:ro" \
      --env FAKE_IMAGES="$IMAGES" --env COUNT=allocations --env OUT=/out rustexp-compare:profile \
      /counts.sh /out/reports-server "/bodies/$(basename "$BODY")" "$PDF" "$REQUESTS" >"$out/counts.json"
    python3 profile_tables.py allocations "$out"/dhat-{few,many}.json "$REQUESTS" | tee "$out/allocations.txt"
    ;;
  devtools)
    chmod a+rwx "$out"
    browser=ReportsEngine__Browser__EnvironmentVariables__
    path=$(docker image inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$IMAGE" | sed -n 's/^ReportsEngine__Browser__ExecutablePath=//p')
    # The recorder speaks WebSocket. The commands are the same over a pipe.
    serve --volume "$PWD/work/bin:/bench:ro" --volume "$out:/out" --env ReportsEngine__Browser__Transport=WebSocket \
      --env ReportsEngine__Browser__ExecutablePath=/bench/devtools-recorder \
      --env "${browser}RECORDER_BROWSER=$path" --env "${browser}RECORDER_LOG=/out/devtools.log"
    load --concurrency 1 --duration "$seconds"
    python3 profile_tables.py devtools "$out/devtools.log" | tee "$out/devtools.txt"
    ;;
esac
echo "Full output: $out" >&2
