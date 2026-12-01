#!/usr/bin/env bash
set -euo pipefail

if (( $# == 0 )); then
  echo "Usage: $0 OUTPUT_DIRECTORY [headless-shell|chrome|wrapper ...]" >&2
  exit 2
fi
output=$1
shift
if (( $# == 0 )); then set -- headless-shell chrome wrapper; fi

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
mkdir -p "$output"
output=$(cd "$output" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
case "$(docker version --format '{{.Server.Arch}}')" in
  arm64) arch=arm64; runtime=linux-arm64 ;;
  amd64) arch=amd64; runtime=linux-x64 ;;
  *) echo "The observer needs a native AMD64 or ARM64 Docker engine." >&2; exit 2 ;;
esac

cd "$root"
dotnet publish "$here/Host/Host.csproj" -c Release -r "$runtime" --self-contained -o "$work/host"
# A checkout or publish made with umask 077 must still be readable by the release image's app user.
chmod -R a+rX "$work/host"
mkdir "$work/observer"
cp "$here/"*.py "$work/observer/"
chmod -R a+rX "$work/observer"

status=0
for variant in "$@"; do
  case "$variant" in
    headless-shell) target=headless; browser=/opt/chrome-headless-shell/chrome-headless-shell ;;
    chrome) target=full; browser=/opt/full-chrome/chrome ;;
    wrapper) target=full; browser=/opt/harness/chrome-wrapper ;;
    *) echo "Unknown browser variant: $variant" >&2; exit 2 ;;
  esac
  if [[ ! -f "$work/$target.iid" ]]; then
    docker build --platform "linux/$arch" --target "$target" --iidfile "$work/$target.iid" \
      -f "$here/Container.Dockerfile" "$here"
  fi
  echo "Observing $variant in the release sandbox ($arch)" >&2
  # Only the shell writes JSON to stdout. Keep stdout/stderr from the observer in the job log.
  # Export the report while /tmp is still mounted, even if the observer raised an error.
  if ! docker run --rm --platform "linux/$arch" --read-only \
    --cap-drop ALL --security-opt no-new-privileges:true --security-opt "seccomp=$root/deploy/seccomp/chromium.json" \
    --tmpfs /tmp:rw,nosuid,nodev,size=512m,mode=1777 \
    --mount "type=bind,source=$work/host,target=/fixture,readonly" \
    --mount "type=bind,source=$work/observer,target=/observer,readonly" \
    --entrypoint /usr/bin/tini "$(cat "$work/$target.iid")" -- /bin/sh -c '
      rc=0
      /opt/observer-env/bin/python /observer/observer.py --host /fixture/ChromiumCrashHost \
        --browser "$1" --output /tmp/observation.json >&2 || rc=$?
      # This fresh PID namespace contains only tini and this shell after observer cleanup.
      # A detached helper the observer never associated with a host would still appear here.
      for stat_file in /proc/[0-9]*/stat; do
        case "$stat_file" in /proc/1/stat|"/proc/$$/stat") continue ;; esac
        if IFS= read -r stat < "$stat_file"; then
          case "${stat##*) }" in Z" "*|X" "*) continue ;; esac
          echo "Live process after observer cleanup: $stat" >&2
          rc=1
        fi
      done
      cat /tmp/observation.json || exit 1
      exit "$rc"
    ' observe "$browser" > "$output/$variant.json"; then
    status=1
  fi
done
exit "$status"
