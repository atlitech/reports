#!/usr/bin/env bash
# The engine's tests on Linux, with an image's Chrome in its sandbox. On a Mac, check.sh leaves out those that are for
# Linux only, such as the memory limits. Needs Docker. Takes about a minute.
#   ./check-linux.sh IMAGE [test filter]
set -euo pipefail
cd "$(dirname "$0")"
image=${1:?"Usage: check-linux.sh IMAGE [test filter]"}
shift
rust=$(sed -n 's/^FROM \(rust:[^ ]*\) AS build$/\1/p' Dockerfile)
target=reports-check-linux-target
docker run --rm --volume "$PWD:/src:ro" --volume "$target:/target" \
  --volume reports-check-linux-registry:/usr/local/cargo/registry --workdir /src \
  --env CARGO_TARGET_DIR=/target --env CARGO_PROFILE_DEV_DEBUG=0 "$rust" sh -euc '
    cargo test --package reports-engine --locked --no-run --message-format json > /target/built.json
    built=$(sed -n "s/.*\"executable\":\"\([^\"]*\/reports_engine-[^\"]*\)\".*/\1/p" /target/built.json | tail -n 1)
    cp "$built" /target/engine-tests'
# The engine looks for Chrome under this name.
# shellcheck disable=SC2016 # The container's shell expands it.
docker run --rm --init --memory 8g --shm-size 1g --security-opt "seccomp=../deploy/seccomp/chromium.json" \
  --volume "$target:/target:ro" --volume "$PWD:/src:ro" --workdir /src/crates/reports-engine --user 0 --entrypoint sh \
  "$image" -euc '
    ln -s /opt/chrome-headless-shell/chrome-headless-shell /usr/local/sbin/google-chrome
    exec setpriv --reuid 1654 --regid 1654 --clear-groups \
      env HOME=/tmp CARGO_MANIFEST_DIR="$PWD" REPORTS_TEST_SANDBOX=1 /target/engine-tests "$@"' sh "$@"
