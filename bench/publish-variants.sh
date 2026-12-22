#!/bin/bash
# Publish the benchmark variants of LbEnv into the test repository.
# Run on the test repository's stratum 0 (with lhcb.cern.ch mounted).
#
#   publish-variants.sh base [VARIANT...]          # default A B C F G
#   publish-variants.sh traced TRACE [VARIANT...]  # default D E
#                                       (TRACE from record-trace.sh on B)
#   publish-variants.sh clean                      # remove BENCH_DIR again
#
#   A  copy as deployed today (stale and checked-hash caches, no specs)
#   B  caches made valid (cvmfs-filebundle-gen compile)
#   C  B + static bundle specs (scan)
#   D  B + one trace spec on bin/activate covering the whole login
#   E  C + the trace spec of D
#   F  B + static specs without plain stdlib-module triggers
#      (scan --stdlib-triggers packages)
#   G  F + a spec on the interpreter for what every startup reads, and split
#      catalogs: everything the tool does without a trace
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
    C|E) "$TOOL" scan --no-startup-bundle --report "$LOGS/$v-report.json" "$dst" 2>&1 | tee "$LOGS/$v-scan.log" ;;
    F) "$TOOL" scan --stdlib-triggers packages --no-startup-bundle \
         --report "$LOGS/$v-report.json" "$dst" 2>&1 | tee "$LOGS/$v-scan.log" ;;
    G) "$TOOL" scan --stdlib-triggers packages --report "$LOGS/$v-report.json" "$dst" 2>&1 |
         tee "$LOGS/$v-scan.log"
       "$TOOL" catalogs "$dst" 2>&1 | tee "$LOGS/$v-catalogs.log" ;;
  esac
  case $v in
    D|E) trace_spec "$v" "$trace" 2>&1 | tee "$LOGS/$v-trace.log" ;;
  esac
  trap - ERR INT TERM HUP
  cvmfs_server publish -m "lbenv-bench variant $v from $SRC" "$REPO"
}

# Everything that can be checked before the first 3 GB copy.
preflight() {
  local version
  [ -x "$TOOL" ] || { echo "TOOL=$TOOL is not an executable" >&2; exit 1; }
  "$TOOL" --version
  # The version number alone does not tell a build from before G.
  "$TOOL" catalogs --help >/dev/null 2>&1 ||
    { echo "$TOOL is out of date: rebuild it" >&2; exit 1; }
  command -v rsync >/dev/null || { echo "missing: rsync" >&2; exit 1; }
  [ -f "$SRC/bin/activate" ] || { echo "$SRC/bin/activate not found" >&2; exit 1; }
  # An older server publishes specs as plain files that trigger nothing.
  version=$({ cvmfs_swissknife --version 2>/dev/null || true; cvmfs_server help 2>&1 || true; } |
    grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1 || true)
  echo "cvmfs server ${version:-unknown}"
  if [ "$(printf '%s\n2.14.2\n' "${version:-0}" | sort -V | head -1)" != 2.14.2 ]; then
    echo "need cvmfs-server >= 2.14.2 for suffixed spec names" >&2
    exit 1
  fi
}

usage() {
  echo "usage: $0 base [VARIANT...] | traced TRACE_FILE [VARIANT...] | clean" >&2
  exit 2
}

cmd=${1:-}
[ $# -gt 0 ] && shift
case $cmd in
  base)
    [ $# -gt 0 ] || set -- A B C F G
    for v in "$@"; do case $v in A | B | C | F | G) ;; *) usage ;; esac; done
    preflight
    for v in "$@"; do variant "$v"; done ;;
  traced)
    [ $# -gt 0 ] || usage
    trace=$(readlink -f "$1")
    shift
    [ -s "$trace" ] || { echo "trace $trace is missing or empty" >&2; exit 1; }
    [ $# -gt 0 ] || set -- D E
    for v in "$@"; do case $v in D | E) ;; *) usage ;; esac; done
    preflight
    for v in "$@"; do variant "$v" "$trace"; done ;;
  clean)
    [ -d "$BENCH" ] || { echo "$BENCH does not exist"; exit 0; }
    cvmfs_server transaction "$REPO"
    trap '[ "$BASH_SUBSHELL" -eq 0 ] && cvmfs_server abort -f "$REPO"' ERR
    trap 'cvmfs_server abort -f "$REPO"; exit 130' INT TERM HUP
    rm -rf -- "/cvmfs/${REPO:?}/${BENCH_DIR:?}"
    trap - ERR INT TERM HUP
    cvmfs_server publish -m "remove lbenv-bench" "$REPO"
    echo "removed $BENCH. Its objects stay in storage until the snapshots holding it are"
    echo "gone: see 'cvmfs_server tag -l $REPO', then 'cvmfs_server gc $REPO' if enabled." ;;
  *) usage ;;
esac
