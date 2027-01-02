#!/usr/bin/env bash
# Smoke-tests an image of the Rust server (rust/Dockerfile): everything smoke-test-server-image.sh checks,
# and then, in a container with 1 CPU, 1 GB of memory, a small /tmp, and DevTools over a pipe, that
#   - only port 8080 can be reached from outside, and Chrome listens nowhere: no DevTools port;
#   - no process gives the server's environment to the user that Chrome runs as;
#   - names in every supported script print, and not as boxes (smoke-test-fonts.py);
#   - WebGL draws, which is what the image's missing graphics drivers would be for;
#   - a PDF that does not fit in /tmp is an error for its caller alone, and so is a /tmp that is full.
#
#   docker build -f rust/Dockerfile -t reports-server-rust .
#   .github/scripts/smoke-test-rust-image.sh reports-server-rust
#
# Environment: as for smoke-test-server-image.sh.
set -euo pipefail

if [ "$#" -ne 1 ]; then
  echo "usage: $0 <image>" >&2
  exit 2
fi

image="$1"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
seccomp_profile="${SECCOMP_PROFILE:-$repo/deploy/seccomp/chromium.json}"
container="reports-server-rust-smoke-$$-$RANDOM"
work="$(mktemp -d)"

"$repo/.github/scripts/smoke-test-server-image.sh" "$image"

fail() {
  echo "::error::$*" >&2
  exit 1
}

cleanup() {
  local status=$?
  if [ "$status" -ne 0 ]; then
    docker logs "$container" 2>&1 | tail -n 50 || true
  fi
  docker rm --force "$container" >/dev/null 2>&1 || true
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT

docker run --detach --name "$container" --publish 127.0.0.1::8080 \
  --cpus 1 --memory 1g --memory-swap 1g --read-only --tmpfs /tmp:rw,nosuid,nodev,size=32m,mode=1777 \
  --cap-drop ALL --security-opt no-new-privileges:true --security-opt "seccomp=$seccomp_profile" \
  --env ReportsServer__Authentication__Mode=None --env ReportsEngine__Browser__Transport=Pipe \
  --env ATLI_SMOKE_SECRET=must-stay-in-the-server "$image" >/dev/null
base_url="http://$(docker port "$container" 8080/tcp | head -n 1)"

curl --silent --fail --retry 60 --retry-delay 1 --retry-all-errors --max-time 5 --output /dev/null \
  "$base_url/health/ready" || fail "The server with the pipe did not become ready."

# convert <request file>: prints the status; the body is in $work/response.
convert() {
  curl --silent --show-error --max-time 60 --output "$work/response" --write-out '%{http_code}' \
    --header 'Content-Type: application/json' --data-binary @"$1" "$base_url/convert"
}

expect_pdf() {
  local status
  status="$(convert "$1")"
  if [ "$status" != 200 ] || [ "$(head -c 4 "$work/response")" != "%PDF" ]; then
    fail "$2: $status, $(head -c 500 "$work/response")"
  fi
}

echo '{"html":"<p>small"}' > "$work/small.json"
expect_pdf "$work/small.json" "A small document failed"

# "<address>:<port> <inode>" of every listening socket (state 0A), addresses and ports in hexadecimal. On the
# loopback address (0100007F), the server has the proxy that refuses the requests of documents.
docker exec "$container" sh -c 'cat /proc/net/tcp /proc/net/tcp6 2>/dev/null' |
  awk '$4 == "0A" { print $2, $10 }' > "$work/listening"
outside="$(grep -v '^0100007F:' "$work/listening" | sed 's/^[^:]*:\([^ ]*\) .*/\1/' | sort -u | tr '\n' ' ')"
[ "$outside" = "1F90 " ] || fail "Ports (hexadecimal) $outside are open to the outside, not only 8080 (1F90)."
# shellcheck disable=SC2016 # The container's shell expands these.
docker exec "$container" sh -c '
  for task in /proc/[0-9]*; do
    case "$(cat "$task/comm" 2>/dev/null)" in chrome*|headless*) ls -l "$task/fd" 2>/dev/null ;; esac
  done' > "$work/descriptors" || true
grep -q 'socket:' "$work/descriptors" || fail "Chrome's sockets cannot be inspected."
while read -r address inode; do
  if grep -q "socket:\[$inode\]" "$work/descriptors"; then
    fail "Chrome listens on $address (hexadecimal)."
  fi
done < "$work/listening"
echo "Only port 8080 is open to the outside, and Chrome does not listen"

# exec runs as the image's user, which is Chrome's. Prints names of processes, never their environments.
# shellcheck disable=SC2016 # The container's shell expands these.
leaks="$(docker exec "$container" sh -c '
  for task in /proc/[0-9]*; do
    if (tr "\000" "\n" < "$task/environ") 2>/dev/null | grep -q "^ATLI_SMOKE_SECRET="; then
      case "$(cat "$task/comm")" in sh|tr|grep) ;; *) cat "$task/comm" ;; esac
    fi
  done')"
[ -z "$leaks" ] || fail "The server's environment can be read from: $leaks"
# shellcheck disable=SC2016 # The container's shell expands $$.
docker exec "$container" sh -c 'tr "\000" "\n" < /proc/$$/environ | grep -q "^ATLI_SMOKE_SECRET="' ||
  fail "The check for the server's environment does not work."
echo "No process gives away the server's environment"

python3 "$repo/.github/scripts/smoke-test-fonts.py" "$base_url"

# Signals only once a pixel has the color that WebGL cleared to.
cat > "$work/webgl.json" <<'EOF'
{"html":"<canvas id=c></canvas><script>const g=c.getContext('webgl');g.clearColor(0,1,0,1);g.clear(g.COLOR_BUFFER_BIT);const p=new Uint8Array(4);g.readPixels(0,0,1,1,g.RGBA,g.UNSIGNED_BYTE,p);if(p[1]===255)setTimeout(()=>drawn())</script>","options":{"waitForSignal":"drawn","waitTimeoutSeconds":20}}
EOF
expect_pdf "$work/webgl.json" "WebGL did not draw"
echo "WebGL draws"

# Noise does not compress: three images of 12 MB each make a PDF of 36 MB, for a /tmp of 32.
cat > "$work/large.json" <<'EOF'
{"html":"<script>(async()=>{for(let i=0;i<3;i++){const c=document.createElement('canvas');c.width=c.height=2000;const x=c.getContext('2d'),d=x.createImageData(2000,2000),u=new Uint32Array(d.data.buffer);for(let j=0;j<u.length;j++)u[j]=Math.random()*4294967295|0xff000000;x.putImageData(d,0,0);const m=new Image;m.src=URL.createObjectURL(await new Promise(r=>c.toBlob(r)));await m.decode();document.body.append(m)}ready()})()</script><body>","options":{"waitForSignal":"ready","waitTimeoutSeconds":40}}
EOF
status="$(convert "$work/large.json")"
if [[ "$status" != 5?? ]] || ! grep -q '"kind"' "$work/response"; then
  fail "A PDF larger than /tmp returned $status, not an error with its kind: $(head -c 300 "$work/response" | tr -d '\000')"
fi
echo "A PDF larger than /tmp: $status, $(head -c 200 "$work/response")"
expect_pdf "$work/small.json" "After a PDF larger than /tmp, a small document failed"

docker exec "$container" sh -c 'cat /dev/zero > /tmp/filler 2>/dev/null; [ -s /tmp/filler ]' ||
  fail "Could not fill /tmp."
status="$(convert "$work/small.json")"
echo "With a full /tmp: $status"
if [ "$status" != 200 ] && ! grep -q '"kind"' "$work/response"; then
  fail "With a full /tmp, the response has no kind: $(head -c 300 "$work/response")"
fi
docker exec "$container" rm /tmp/filler
expect_pdf "$work/small.json" "With room in /tmp again, a small document failed"
curl --silent --fail --max-time 5 --output /dev/null "$base_url/health/ready" || fail "The server is no longer ready."
echo "The server survives a full /tmp"

docker stop --time 30 "$container" >/dev/null
exit_code="$(docker container inspect --format '{{.State.ExitCode}}' "$container")"
[ "$exit_code" = 0 ] || fail "The container exited with $exit_code after SIGTERM, not 0."

echo "Rust smoke test passed: $image"
