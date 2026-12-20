#!/bin/bash
# Time `source LbEnv` against each variant on a cold cache (root).
#
#   run.sh [-n ITERATIONS] [-l "LATENCIES_MS"] [-v "VARIANTS"] [-s "SCENARIOS"]
#          [-w SETTLE_SECONDS] [-o OUT.csv] [-t STRACE_DIR]
#
# -t runs every login under `strace -f -tt -T` and keeps one trace per
# measurement in STRACE_DIR, for opens.py: the time each open() blocks shows
# whether its prefetch landed in time. strace slows the login, so keep
# those runs apart from the timing runs (their rows are marked traced=1).
#
# Scenarios, each starting from a freshly mounted repository:
#   cold     empty cache: catalogs and data are fetched (a new LbEnv release,
#            or a fresh node)
#   warmcat  empty cache, then the variant's catalogs loaded with find(1):
#            only file contents are fetched (the usual case on a busy node)
#   warm     right after the cold run, nothing to fetch (the floor)
# Latency 0 is the nominal case on this host; others add that many ms to
# every round trip to the proxies/stratum 1 (latency.sh).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
source "$here/config.env"
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }

iterations=10
latencies="0 10 50 100"
variants="A B C D E F"
scenarios="cold warmcat warm"
settle=10
out=$here/results-$(hostname -s)-$(date +%Y%m%d-%H%M).csv
strace_dir=""
while getopts n:l:v:s:w:o:t: opt; do
  case $opt in
    n) iterations=$OPTARG ;;
    l) latencies=$OPTARG ;;
    v) variants=$OPTARG ;;
    s) scenarios=$OPTARG ;;
    w) settle=$OPTARG ;;
    o) out=$OPTARG ;;
    t) strace_dir=$OPTARG; mkdir -p "$strace_dir" ;;
    *) exit 2 ;;
  esac
done
user=${BENCH_USER:?set BENCH_USER in config.env}
home=$(getent passwd "$user" | cut -d: -f6)
mnt=/cvmfs/$REPO
bench=$mnt/$BENCH_DIR

present=""
for v in $variants; do
  if [ -f "$bench/$v/linux-64/bin/activate" ]; then present="$present $v"
  else echo "variant $v not published, skipping" >&2; fi
done

remount() {
  umount "$mnt" 2>/dev/null || { sleep 2; umount "$mnt"; }
  rm -rf "${BENCH_CACHE_BASE:?}/${REPO:?}"
  cvmfs_config probe "$REPO" >/dev/null
}

# requests bytes downloads, from the client's own counters
counters() {
  cvmfs_talk -i "$REPO" internal affairs | awk -F'|' '
    $1 == "download.n_requests" { r = $2 }
    $1 == "download.sz_transferred_bytes" { b = $2 }
    $1 == "fetch.n_downloads" { d = $2 }
    END { print r + 0, b + 0, d + 0 }'
}

login() {  # env [strace output]
  local wrap=()
  if [ -n "${2:-}" ]; then wrap=(strace -f -qq -tt -T -e "trace=open,openat,execve" -o "$2"); fi
  "${wrap[@]}" runuser -u "$user" -- env -i HOME="$home" PATH=/usr/bin:/bin \
    OVERRIDE_LBENVROOT="$1" bash --noprofile --norc -c \
    '. /cvmfs/lhcb.cern.ch/lib/LbEnv-stable.sh; command -v lb-run >/dev/null'
}

measure() {  # latency scenario variant iteration
  local env=$bench/$3/linux-64 before after settled t0 t1 ok=1 trace_file=""
  [ -n "$strace_dir" ] && trace_file=$strace_dir/$1-$2-$3-$4.strace
  before=$(counters)
  t0=$(date +%s.%N)
  login "$env" "$trace_file" >/dev/null 2>&1 || ok=0
  t1=$(date +%s.%N)
  after=$(counters)
  if [ "$2" != warm ]; then sleep "$settle"; fi
  settled=$(counters)
  awk -v host="$(hostname -s)" -v lat="$1" -v sc="$2" -v var="$3" -v it="$4" \
      -v t0="$t0" -v t1="$t1" -v ok="$ok" -v traced="$([ -n "$trace_file" ] && echo 1 || echo 0)" \
      -v b="$before" -v a="$after" -v s="$settled" 'BEGIN {
    split(b, B, " "); split(a, A, " "); split(s, S, " ")
    printf "%s,%s,%s,%s,%s,%.3f,%s,%d,%d,%d,%d,%d,%d,%s\n", host, lat, sc, var, it,
      t1 - t0, ok, A[1]-B[1], A[2]-B[2], A[3]-B[3], S[1]-B[1], S[2]-B[2], S[3]-B[3], traced }' |
    tee -a "$out"
}

trap '"$here/latency.sh" off >/dev/null' EXIT
echo "host,latency_ms,scenario,variant,iteration,seconds,ok,requests,bytes,downloads,requests_settled,bytes_settled,downloads_settled,traced" > "$out"
cvmfs_config showconfig "$REPO" > "${out%.csv}.config"

# Warm lhcb.cern.ch (LbEnv-stable.sh, host_os_conda, siteroot files): it is
# common to every variant and never wiped.
first=$(echo "$present" | awk '{print $1}')
login "$bench/$first/linux-64" || { echo "login with variant $first fails" >&2; exit 1; }

for lat in $latencies; do
  if [ "$lat" -gt 0 ]; then "$here/latency.sh" on "$lat"; else "$here/latency.sh" off; fi
  for i in $(seq 1 "$iterations"); do
    # shellcheck disable=SC2086  # one argument per variant
    for v in $(shuf -e $present); do
      for sc in $scenarios; do
        case $sc in
          cold) remount; measure "$lat" cold "$v" "$i" ;;
          warmcat)
            remount
            find "$bench/$v" >/dev/null
            measure "$lat" warmcat "$v" "$i" ;;
          warm)
            # After whichever ran last for this variant; on its own, warm up first.
            login "$bench/$v/linux-64" >/dev/null 2>&1 || true
            measure "$lat" warm "$v" "$i" ;;
        esac
      done
    done
  done
done
echo "results in $out"
