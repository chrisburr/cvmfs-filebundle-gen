#!/bin/bash
# Time `source LbEnv` against each variant (root). Run inside tmux or
# screen: Ctrl-C (or the script failing) turns latency off and removes the
# temporary HOME; teardown.sh undoes the rest of the setup.
#
#   run.sh [-n ITERATIONS] [-l "LATENCIES_MS"] [-v "VARIANTS"] [-s "SCENARIOS"]
#          [-w SETTLE_SECONDS] [-o OUT.csv] [-t STRACE_DIR] [-W WORKLOAD] [-P]
#
# Workloads: login (default), or lb-run: the login, then
# `lb-run --list DaVinci`, which the trace behind D and E never saw.
#
# Scenarios, each starting from a freshly mounted repository:
#   cold     empty cache: catalogs and data are fetched (a new LbEnv release,
#            or a fresh node)
#   warmcat  empty cache, then every directory of the variant listed with
#            find(1): catalogs are loaded (and the kernel's dentry cache is
#            warm), only file contents are fetched
#   warm     the variant's files all cached: a login straight after another
#            one, the usual case. Fetches nothing, so it is measured at
#            the first latency only.
# Latency 0 is the nominal case on this host; others add that many ms to
# every round trip to the proxies/stratum 1 (latency.sh).
#
# Before measuring, each variant is logged in once from a cold cache so the
# proxy holds every variant's objects alike (-P skips this).
#
# -t runs every login under `strace -f -tt -T` and keeps one trace per
# measurement in STRACE_DIR, for opens.py. With CVMFS_DEBUGLOG configured
# (BENCH_DEBUGLOG in config.env, then client-setup.sh) the number of entries
# the client dropped from its full prefetch queue is counted per login.
# Both slow the login: their rows are marked and summarised apart.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=common.sh
source "$here/common.sh"

iterations=10
latencies="0 10 50 100"
variants="A B C D E F G"
scenarios="cold warmcat warm"
settle=15 # at most; ends once downloads stop
out=$here/results-$(hostname -s)-$(date +%Y%m%d-%H%M).csv
strace_dir=""
prime=1
workload=login
while getopts n:l:v:s:w:o:t:W:P opt; do
  case $opt in
    n) iterations=$OPTARG ;;
    l) latencies=$OPTARG ;;
    v) variants=$OPTARG ;;
    s) scenarios=$OPTARG ;;
    w) settle=$OPTARG ;;
    o) out=$OPTARG ;;
    t) strace_dir=$OPTARG; mkdir -p "$strace_dir" ;;
    W) workload=$OPTARG ;;
    P) prime=0 ;;
    *) exit 2 ;;
  esac
done
case $workload in
  login) script="command -v lb-run >/dev/null" ;;
  lb-run) script="lb-run --list DaVinci" ;;
  *) die "unknown workload $workload (login or lb-run)" ;;
esac
user=${BENCH_USER:?set BENCH_USER in config.env}
bench=$MNT/${BENCH_DIR:?}

require_state
cvmfs_config probe "$REPO" >/dev/null
check_instance
debuglog=$(effective CVMFS_DEBUGLOG)

check_trigger() {
  [ "$(getfattr --only-values -n user.bundle_trigger "$1" 2>/dev/null || true)" = 1 ] ||
    die "$1 is not marked as a bundle trigger: was it published with cvmfs-server >= 2.14.2?"
}

present=""
for v in $variants; do
  if [ -f "$bench/$v/linux-64/bin/activate" ]; then present="$present $v"
  else die "variant $v is not under $bench: not published, or not replicated here yet (-v selects variants)"; fi
  # A server that ignores the specs publishes them without marking triggers:
  # C to F would then silently equal B.
  case $v in
    D | E) check_trigger "$bench/$v"/linux-64/bin/activate ;;
  esac
  case $v in
    C | E | F | G) check_trigger "$bench/$v"/linux-64/lib/python3.*/site-packages/LbEnv/__pycache__/__init__.cpython-3??.pyc ;;
  esac
  case $v in
    G) check_trigger "$bench/$v"/linux-64/bin/python3.?? ;;
  esac
done
prefetch=$(effective CVMFS_PREFETCH_FILEBUNDLES)
pool=$(effective CVMFS_BUNDLE_POOL_SIZE)

# A HOME of its own: nothing from the user's dotfiles or AFS token state.
home=$(mktemp -d /tmp/cvmfs-bench-home.XXXXXX)
chown "$user" "$home"
cleanup() {
  trap '' INT TERM HUP # a second Ctrl-C must not leave latency on
  "$here/latency.sh" off >/dev/null || echo "latency.sh off failed: run it by hand" >&2
  rm -rf -- "$home"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

remount() {
  unmount
  # check_instance proved this is the benchmark's own, unshared cache.
  rm -rf -- "${BENCH_CACHE_BASE:?}/${REPO:?}"
  cvmfs_config probe "$REPO" >/dev/null
}

# requests bytes downloads, from the client's own counters
counters() {
  { cvmfs_talk -i "$REPO" internal affairs 2>/dev/null || true; } | awk -F'|' '
    $1 == "download.n_requests" { r = $2 }
    $1 == "download.sz_transferred_bytes" { b = $2 }
    $1 == "fetch.n_downloads" { d = $2 }
    END { print r + 0, b + 0, d + 0 }'
}

# Wait until the background prefetches are done: no download for 3 s, or
# $settle seconds at most.
wait_settled() {
  local last now quiet=0 i
  last=$(counters)
  for ((i = 0; i < settle; i++)); do
    sleep 1
    now=$(counters)
    if [ "$now" = "$last" ]; then quiet=$((quiet + 1)); else quiet=0; fi
    if [ "$quiet" -ge 3 ]; then break; fi
    last=$now
  done
}

lhcb_revision() { cvmfs_talk -i lhcb.cern.ch revision 2>/dev/null || echo NA; }

login() {  # env [strace output]
  local wrap=()
  if [ -n "${2:-}" ]; then wrap=(strace -f -qq -tt -T -e "trace=open,openat,execve" -o "$2"); fi
  "${wrap[@]}" runuser -u "$user" -- env -i HOME="$home" PATH=/usr/bin:/bin \
    OVERRIDE_LBENVROOT="$1" bash --noprofile --norc -c \
    ". /cvmfs/lhcb.cern.ch/lib/LbEnv-stable.sh; $script"
}

measure() {  # latency scenario variant iteration
  local env=$bench/$3/linux-64 before after settled t0 t1 ok=1 trace_file="" rev0 rev1
  local pkts0 pkts1 dropped=NA dropped_triggers=NA
  [ -n "$strace_dir" ] && trace_file=$strace_dir/$1-$2-$3-$4.strace
  [ -n "$debuglog" ] && : > "$debuglog"
  rev0=$(lhcb_revision)
  pkts0=$("$here/latency.sh" packets)
  before=$(counters)
  t0=$(date +%s.%N)
  login "$env" "$trace_file" >/dev/null 2>&1 || ok=0
  t1=$(date +%s.%N)
  after=$(counters)
  if [ "$2" != warm ]; then wait_settled; fi
  settled=$(counters)
  pkts1=$("$here/latency.sh" packets)
  rev1=$(lhcb_revision)
  if [ -n "$debuglog" ]; then
    dropped=$(grep -c 'dependency queue full, dropping' "$debuglog" || true)
    dropped_triggers=$(grep -c 'trigger queue full, dropping' "$debuglog" || true)
  fi
  awk -v host="$(hostname -s)" -v lat="$1" -v sc="$2" -v var="$3" -v it="$4" \
      -v t0="$t0" -v t1="$t1" -v ok="$ok" -v traced="$([ -n "$trace_file" ] && echo 1 || echo 0)" \
      -v debug="$([ -n "$debuglog" ] && echo 1 || echo 0)" -v dropped="$dropped" \
      -v dropped_triggers="$dropped_triggers" -v pkts=$((pkts1 - pkts0)) \
      -v prefetch="$prefetch" -v pool="${pool:-8}" -v workload="$workload" \
      -v revchanged="$([ "$rev0" = "$rev1" ] && echo 0 || echo 1)" \
      -v b="$before" -v a="$after" -v s="$settled" 'BEGIN {
    split(b, B, " "); split(a, A, " "); split(s, S, " ")
    printf "%s,%s,%s,%s,%s,%.3f,%s,%d,%d,%d,%d,%d,%d,%s,%s,%s,%s,%s,%s,%s,%s,%s\n", host, lat, sc,
      var, it, t1 - t0, ok, A[1]-B[1], A[2]-B[2], A[3]-B[3], S[1]-B[1], S[2]-B[2], S[3]-B[3],
      traced, debug, dropped, dropped_triggers, pkts, revchanged, prefetch, pool, workload }' |
    tee -a "$out"
}

echo "host,latency_ms,scenario,variant,iteration,seconds,ok,requests,bytes,downloads,\
requests_settled,bytes_settled,downloads_settled,traced,debuglog,dropped,dropped_triggers,\
delayed_packets,lhcb_revision_changed,prefetch,pool,workload" > "$out"
{
  cvmfs_config showconfig "$REPO"
  echo "# effective"
  cvmfs_talk -i "$REPO" parameters
  echo "# $REPO revision $(cvmfs_talk -i "$REPO" revision)"
} > "${out%.csv}.config"

# Warm lhcb.cern.ch (LbEnv-stable.sh, host_os_conda, siteroot files): it is
# common to every variant and never wiped.
"$here/latency.sh" off >/dev/null
first=$(echo "$present" | awk '{print $1}')
login "$bench/$first/linux-64" || die "login with variant $first fails"
if [ "$prime" = 1 ]; then
  for v in $present; do
    echo "priming the proxy with variant $v" >&2
    remount
    login "$bench/$v/linux-64" >/dev/null 2>&1 || true
    wait_settled # unmounting discards prefetches still queued
  done
fi

first_latency=${latencies%% *}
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
            [ "$lat" = "$first_latency" ] || continue
            # After whichever ran last for this variant; on its own, warm up first.
            login "$bench/$v/linux-64" >/dev/null 2>&1 || true
            measure "$lat" warm "$v" "$i" ;;
        esac
      done
    done
  done
done
echo "results in $out"
