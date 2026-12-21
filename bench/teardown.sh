#!/bin/bash
# Undo client-setup.sh and latency.sh (root): latency off, the repository's
# .local restored, the repository unmounted, the benchmark cache removed.
# Safe to run again if it stops halfway (a busy mount, Ctrl-C).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=common.sh
source "$here/common.sh"

"$here/latency.sh" off
require_state
# Before unmounting: autofs may remount at any time, and should then use the
# original configuration.
if has_block; then
  if [ -e "$STATE/local.orig" ]; then
    cp -p "$STATE/local.orig" "$LOCAL"
  elif [ -e "$STATE/local.absent" ]; then
    rm -f "$LOCAL"
  else
    die "no backup of $LOCAL in $STATE: remove its cvmfs-bench block by hand"
  fi
  echo "restored $LOCAL"
fi
unmount
# The state goes last, so an interrupted removal can be repeated.
find "${BENCH_CACHE_BASE:?}" -mindepth 1 -maxdepth 1 ! -name .bench-state -exec rm -rf -- {} +
rm -rf -- "${BENCH_CACHE_BASE:?}"
echo "removed $BENCH_CACHE_BASE"
cvmfs_config probe "$REPO" || echo "note: $REPO did not mount with its original configuration" >&2
