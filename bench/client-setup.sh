#!/bin/bash
# Configure the benchmark client (root): bundle prefetching on and a cache
# of its own for the test repository, so it can be wiped without touching
# lhcb.cern.ch.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
source "$here/config.env"
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }

version=$(cvmfs2 --version 2>&1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1)
printf 'cvmfs client %s\n' "$version"
if [ "$(printf '%s\n2.14.2\n' "$version" | sort -V | head -1)" != 2.14.2 ]; then
  echo "need cvmfs >= 2.14.2 for asynchronous bundle prefetching and suffixed spec names" >&2
  exit 1
fi
for cmd in strace tc python3 runuser; do
  command -v "$cmd" >/dev/null || { echo "missing: $cmd" >&2; exit 1; }
done
modprobe sch_netem

cat > "/etc/cvmfs/config.d/$REPO.local" <<CONF
CVMFS_PREFETCH_FILEBUNDLES=on
CVMFS_SHARED_CACHE=no
CVMFS_CACHE_BASE=$BENCH_CACHE_BASE
CVMFS_QUOTA_LIMIT=20000
CONF
mkdir -p "$BENCH_CACHE_BASE"
umount "/cvmfs/$REPO" 2>/dev/null || true
cvmfs_config probe "$REPO"
cvmfs_config showconfig "$REPO" | grep -E '^CVMFS_(PREFETCH_FILEBUNDLES|SHARED_CACHE|CACHE_BASE|HTTP_PROXY|SERVER_URL|BUNDLE_POOL_SIZE)='
