#!/bin/bash
# Samples every process of a pod from a container beside it (--pid container:<server>, --privileged).
#   perf.sh SECONDS
set -euo pipefail
server=
for process in /proc/[0-9]*; do
  if [ "$(cat "$process/comm" 2>/dev/null)" = reports-server ]; then server=${process#/proc/}; fi
done
# perf looks for the binary where the process had it.
mkdir -p /app && cp "/proc/$server/exe" /app/reports-server
perf record --quiet --all-cpus --event cpu-clock --freq 999 --call-graph fp --output /out/perf.data -- sleep "$1" 2>/dev/null &
recorder=$!
# Renderers come and go, so what a process is has to be noted while it lives.
declare -A kinds
while kill -0 "$recorder" 2>/dev/null; do
  for process in /proc/[0-9]*; do
    pid=${process#/proc/}
    [ -z "${kinds[$pid]:-}" ] || continue
    line=$( (tr '\0' ' ' <"$process/cmdline") 2>/dev/null) || continue
    case $line in
      *--type=utility*) kinds[$pid]=chrome-$(sed -n 's/.*--utility-sub-type=\([^ ]*\).*/\1/p' <<<"$line" | sed 's/\..*//') ;;
      *--type=*) kinds[$pid]=chrome-$(sed -n 's/.*--type=\([^ ]*\).*/\1/p' <<<"$line") ;;
      *chrome-headless-shell*) kinds[$pid]=chrome-browser ;;
      *reports-server*) kinds[$pid]=server ;;
    esac
  done
  sleep 0.02
done
wait "$recorder" || true
for pid in "${!kinds[@]}"; do echo "$pid ${kinds[$pid]}"; done >/out/processes.txt

# One line per sample: the process, the binary, and the function.
perf script --input /out/perf.data --hide-call-graph --fields pid,ip,sym,dso 2>/dev/null | c++filt >/out/samples.txt
perf script --input /out/perf.data --fields comm,pid,tid,time,ip,sym,dso 2>/dev/null | c++filt >/out/stacks.txt

echo "CPU by process, % of the pod's"
awk 'NR == FNR { kind[$1] = $2; next } $1 in kind { share[kind[$1]]++; total++ }
  END { for (name in share) printf "%6.1f  %s\n", 100 * share[name] / total, name }' /out/processes.txt /out/samples.txt | sort -rn
echo
echo "The server's CPU by function, % of the server's"
awk -v server="$server" '$1 == server { sub(/^ *[0-9]+ +[0-9a-f]+ /, ""); gsub(/\[[0-9a-f]+\]/, ""); count[$0]++; total++ }
  END { for (name in count) printf "%6.1f  %s\n", 100 * count[name] / total, name; print total " samples of the server" >"/dev/stderr" }' \
  /out/samples.txt | sort -rn >/out/server-by-function.txt
head -n 25 /out/server-by-function.txt | cut -c1-150
