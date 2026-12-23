#!/usr/bin/env bash
# Everything that must pass before a commit and does not need Docker. Prints only what failed. Needs Rust and Bun.
#   ./check.sh [--quick] [cargo package options, for example -p reports-engine]
# --quick leaves out the tests that start a real Chrome, most of the time it takes. Not enough for a commit.
# Set REPORTS_TEST_PIPE=1 to run the engine's Chrome tests over the debugging pipe as well.
set -uo pipefail
cd "$(dirname "$0")" || exit 1
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
tests=()
if [ "${1:-}" = --quick ]; then
  tests=(-- --skip chrome::)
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
    printf 'FAILED  %-12s %4ds\n' "$name" $((SECONDS - started))
    grep -vE '^(test .* ok|     Running|   Compiling|    Checking)' "$logs/$name" | tail -n 80
    failed=1
  fi
}

step format cargo fmt --check
step lint cargo clippy "${scope[@]}" --all-targets --locked -- -D warnings
step test cargo test "${scope[@]}" --locked --no-fail-fast ${tests[@]+"${tests[@]}"}
if [ -n "${REPORTS_TEST_PIPE:-}" ]; then
  step chrome-pipe cargo test -p reports-engine --locked chrome
fi
# The scripts: bench/ and conformance/, whose suite itself needs an image.
step packages bun install --frozen-lockfile
step types bun run tsc --noEmit
step scripts bun test bench conformance
exit $failed
