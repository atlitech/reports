#!/usr/bin/env bash
# Everything that must pass before a commit and does not need Docker. Prints only what failed. Needs Rust and Bun.
#   ./check.sh [--quick] [cargo package options, for example -p reports-engine]
# --quick leaves out the engine's tests that start a real Chrome, most of the time it takes. Not enough for a commit.
# Set REPORTS_TEST_PIPE=1 to run the engine's Chrome tests over the debugging pipe as well.
set -uo pipefail
cd "$(dirname "$0")" || exit 1
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
quick=
if [ "${1:-}" = --quick ]; then
  quick=1
  shift
fi
scope=("$@")
[ ${#scope[@]} -gt 0 ] || scope=(--workspace)
logs=$(mktemp -d)
trap 'rm -r "$logs"' EXIT
failed=0

step() {
  local name=$1 started=$SECONDS
  shift
  if "$@" >"$logs/$name" 2>&1; then
    printf 'ok      %-12s %4ds\n' "$name" $((SECONDS - started))
  else
    printf 'FAILED  %-12s %4ds\n%s\n' "$name" $((SECONDS - started)) \
      "$(grep -vE '^(test .* ok|     Running|   Compiling|    Checking)' "$logs/$name" | tail -n 80)"
    return 1
  fi
}

step format cargo fmt --check || failed=1
step lint cargo clippy "${scope[@]}" --all-targets --locked -- -D warnings || failed=1
# The allocators that the image can be built with, one at a time: with both, only the first is used.
case " ${scope[*]} " in
  *" --workspace "* | *" reports-server "*)
    for allocator in mimalloc jemalloc; do
      step "$allocator" cargo clippy -p reports-server --no-default-features --features "$allocator" --locked -- -D warnings || failed=1
    done ;;
esac
RUSTDOCFLAGS="-D warnings" step docs cargo doc "${scope[@]}" --no-deps --document-private-items --locked || failed=1
step packages bun install --frozen-lockfile || failed=1
# Built first, so that what runs at the same time waits for no compiler.
if ! step build cargo test "${scope[@]}" --locked --no-run; then exit 1; fi

running=()
step test cargo test "${scope[@]}" --locked --no-fail-fast -- --skip chrome:: & running+=($!)
if [ -z "$quick" ]; then
  step chrome cargo test "${scope[@]}" --locked --no-fail-fast chrome:: & running+=($!)
fi
# The scripts: bench/ and conformance/, whose suite itself needs an image.
step types bun run tsc --noEmit & running+=($!)
step scripts bun test bench conformance & running+=($!)
for process in "${running[@]}"; do wait "$process" || failed=1; done
if [ -n "${REPORTS_TEST_PIPE:-}" ]; then
  step chrome-pipe cargo test -p reports-engine --locked chrome:: || failed=1
fi
exit $failed
