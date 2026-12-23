#!/bin/bash
# Suite D, inside the build container: times each step of one build and prints a JSON object for each.
# run.py passes the commands. The source is copied first, so the checkout is never built in.
set -euo pipefail

cgroup=/sys/fs/cgroup
cp -a /source /work
cd /work

cpu_microseconds() {
  local key value
  while read -r key value; do
    if [[ $key == usage_usec ]]; then echo "$value"; fi
  done <"$cgroup/cpu.stat"
}

# The highest anonymous memory of the container, ten times a second: what the build itself needs. The
# kernel's own peak (memory.peak) also counts the page cache, which it would give back under pressure.
watch_memory() {
  local peak=0 key value
  trap 'echo "$peak" >/tmp/peak; exit 0' TERM
  while :; do
    while read -r key value; do
      if [[ $key == anon ]]; then
        if ((value > peak)); then peak=$value; fi
        break
      fi
    done <"$cgroup/memory.stat"
    sleep 0.1
  done
}

step() {
  local name=$1 command=$2 watcher cpu started ended
  watch_memory &
  watcher=$!
  cpu=$(cpu_microseconds)
  started=$EPOCHREALTIME
  if ! bash -c "$command" >"/tmp/$name.log" 2>&1; then
    tail -n 60 "/tmp/$name.log" >&2
    exit 1
  fi
  ended=$EPOCHREALTIME
  cpu=$(($(cpu_microseconds) - cpu))
  kill "$watcher"
  wait "$watcher"
  echo "{\"step\":\"$name\",\"wall_us\":$((${ended/./} - ${started/./})),\"cpu_us\":$cpu,\"peak_anon_bytes\":$(cat /tmp/peak)}"
}

step restore "$RESTORE"
if [[ -z ${COMPILE:-} ]]; then
  exit 0
fi
step compile "$COMPILE"
# shellcheck disable=SC2153 # run.py sets it.
artifact=$(eval "$ARTIFACT")
if [[ -n ${OWN:-} ]]; then
  step own "$OWN"
fi

# One line of the engine: a message both implementations have, so both rebuild the same dependents.
file=$(grep -rlF "$EDIT_TEXT" "$EDIT_DIRECTORY" | sort | head -n 1 || true)
if [[ -z $file ]]; then
  echo "No file in $EDIT_DIRECTORY holds the line to edit: $EDIT_TEXT" >&2
  exit 1
fi
sed -i "s/$EDIT_TEXT/$EDIT_TEXT now/" "$file"
step incremental "$INCREMENTAL"
echo "{\"step\":\"size\",\"artifact_bytes\":$artifact,\"tree_bytes\":$(du -sb "$TREE" | cut -f1)}"
