#!/bin/bash
# Undo client-setup.sh and latency.sh (root): latency off, the repository
# unmounted, its .local restored, the benchmark cache removed.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=common.sh
source "$here/common.sh"

"$here/latency.sh" off
[ -e "$STATE/marker" ] || die "no $STATE/marker: client-setup.sh never ran with this config.env"
unmount
if [ -e "$STATE/local.orig" ]; then
  cp -p "$STATE/local.orig" "$LOCAL"
elif [ -e "$STATE/local.absent" ] && grep -q '^# cvmfs-bench begin' "$LOCAL" 2>/dev/null; then
  rm -f "$LOCAL"
fi
rm -rf -- "${BENCH_CACHE_BASE:?}"
cvmfs_config probe "$REPO" || echo "note: $REPO did not mount with its original configuration" >&2
echo "restored $LOCAL, removed $BENCH_CACHE_BASE"
