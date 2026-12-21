#!/bin/bash
# Publish the benchmark variants of LbEnv into the test repository.
# Run on the test repository's stratum 0 (with lhcb.cern.ch mounted).
#
#   publish-variants.sh base          # A, B, C, F
#   publish-variants.sh traced TRACE  # D, E (TRACE from record-trace.sh on B)
#
#   A  copy as deployed today (stale and checked-hash caches, no specs)
#   B  caches made valid (cvmfs-filebundle-gen compile)
#   C  B + static bundle specs (scan)
#   D  B + one trace spec on bin/activate covering the whole login
#   E  C + the trace spec of D
#   F  B + static specs without plain stdlib-module triggers
#      (scan --stdlib-triggers packages)
set -Eeuo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
source "$here/config.env"
: "${REPO:?}" "${BENCH_DIR:?}" "${SOURCE_ENV:?}" "${TOOL:?}"
BENCH=/cvmfs/$REPO/$BENCH_DIR
SRC=$(readlink -f "$SOURCE_ENV")
LOGS=$here/logs
mkdir -p "$LOGS"

copy() {
  local dst=$BENCH/$1/linux-64
  mkdir -p "$dst"
  # -a keeps mtimes (so variant A keeps today's stale caches) and copies the
  # .cvmfscatalog markers, giving each copy LbEnv's nested-catalog layout.
  rsync -a --delete "$SRC/" "$dst/"
  touch "$BENCH/$1/.cvmfscatalog"
  sed -i "s|^export LBENV_PREFIX=.*|export LBENV_PREFIX=$dst|" "$dst/bin/activate"
  sed -i "s|^setenv LBENV_PREFIX .*|setenv LBENV_PREFIX $dst|" "$dst/bin/activate.csh" 2>/dev/null || true
}

trace_spec() {  # variant trace
  local dst=$BENCH/$1/linux-64
  sed "s|$BENCH/B/|$BENCH/$1/|" "$2" |
    "$TOOL" trace --repo-root "/cvmfs/$REPO" --trigger "$dst/bin/activate" -
}

variant() {
  local v=$1 trace=${2:-}
  local dst=$BENCH/$v/linux-64
  echo "=== variant $v"
  [ -f "$SRC/bin/activate" ] || { echo "$SRC/bin/activate not found" >&2; exit 1; }
  cvmfs_server transaction "$REPO"
  # Abort on failure or interrupt while copying and generating (once: ERR
  # also fires in subshells). A failed publish is left open to inspect;
  # `cvmfs_server abort -f REPO` discards it.
  trap '[ "$BASH_SUBSHELL" -eq 0 ] && cvmfs_server abort -f "$REPO"' ERR
  trap 'cvmfs_server abort -f "$REPO"; exit 130' INT TERM HUP
  copy "$v"
  case $v in
    A) ;;
    B|D) "$TOOL" compile "$dst" 2>&1 | tee "$LOGS/$v-compile.log" ;;
    C|E) "$TOOL" scan --report "$LOGS/$v-report.json" "$dst" 2>&1 | tee "$LOGS/$v-scan.log" ;;
    F) "$TOOL" scan --stdlib-triggers packages --report "$LOGS/$v-report.json" "$dst" 2>&1 |
         tee "$LOGS/$v-scan.log" ;;
  esac
  case $v in
    D|E) trace_spec "$v" "$trace" 2>&1 | tee "$LOGS/$v-trace.log" ;;
  esac
  trap - ERR INT TERM HUP
  cvmfs_server publish -m "lbenv-bench variant $v from $SRC" "$REPO"
}

case ${1:-} in
  base) for v in A B C F; do variant "$v"; done ;;
  traced)
    trace=$(readlink -f "${2:?usage: $0 traced TRACE_FILE}")
    for v in D E; do variant "$v" "$trace"; done ;;
  *) echo "usage: $0 base | traced TRACE_FILE" >&2; exit 2 ;;
esac
