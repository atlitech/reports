#!/bin/sh
# Runs the shared tests against an image of this server, in three parts at once: blood/test.sh IMAGE [LOGS]
# Without those of gateway mode, allow-listed images and tracing, which it does not have.
set -u
image="$1"; logs="${2:-$(dirname "$0")/.blood/logs/$(echo "$image" | tr -c 'a-zA-Z0-9\n' -)}"
cd "$(dirname "$0")/.." || exit 1
mkdir -p "$logs"
part() { name="$1"; shift; bun rust/conformance/run.ts --image "$image" -j 2 "$@" > "$logs/$name.log" 2>&1; }
part requests -k test_options -k test_signal -k test_validation -k test_routes -k test_static -k test_security \
  -k test_admission -k test_startup.ServerSettingsTests -k test_openapi &
part conversions -k test_convert -k test_moving -k test_network.DisabledTests -k test_health &
part neighbours -k test_neighbours -k test_rollout &
wait
for name in requests conversions neighbours; do
  echo "$name: $(tail -1 "$logs/$name.log")"
  grep "^FAIL" "$logs/$name.log" | cut -c1-150
done
