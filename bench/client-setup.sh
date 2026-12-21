#!/bin/bash
# Configure the benchmark client (root): bundle prefetching on and a cache
# of its own for the test repository, so it can be wiped without touching
# any other repository. teardown.sh undoes all of it.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=common.sh
source "$here/common.sh"

version=$(cvmfs2 --version 2>&1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1)
printf 'cvmfs client %s\n' "$version"
if [ "$(printf '%s\n2.14.2\n' "$version" | sort -V | head -1)" != 2.14.2 ]; then
  die "need cvmfs >= 2.14.2 for asynchronous bundle prefetching and suffixed spec names"
fi
for cmd in strace tc python3 runuser pgrep; do
  command -v "$cmd" >/dev/null || die "missing: $cmd"
done
modprobe sch_netem

# teardown.sh removes BENCH_CACHE_BASE whole: never adopt a directory that
# holds something else.
if [ -d "$BENCH_CACHE_BASE" ] && [ ! -e "$STATE/marker" ] &&
  [ -n "$(ls -A "$BENCH_CACHE_BASE")" ]; then
  die "$BENCH_CACHE_BASE exists and is not empty; choose another BENCH_CACHE_BASE"
fi
[ ! -L "$LOCAL" ] || die "$LOCAL is a symlink; not replacing it"
if [ -e "$STATE/marker" ]; then
  require_state
else
  # Only a repository holding the published variants is ever reconfigured,
  # unmounted and wiped.
  [ -d "$MNT/${BENCH_DIR:?}" ] ||
    die "$MNT/$BENCH_DIR does not exist: wrong REPO, or publish the variants first"
  if has_block; then
    die "$LOCAL still has another setup's settings: run teardown.sh with that BENCH_CACHE_BASE first"
  fi
  mkdir -p "$STATE"
  echo "$REPO" > "$STATE/marker"
fi
# Keep whatever the repository's .local already sets (server URLs, keys):
# back it up while it is still the original, and add the settings after it.
if ! has_block; then
  rm -f "$STATE/local.orig" "$STATE/local.absent"
  if [ -e "$LOCAL" ]; then
    cp -p "$LOCAL" "$STATE/local.tmp"
    mv "$STATE/local.tmp" "$STATE/local.orig"
  else
    touch "$STATE/local.absent"
  fi
elif [ ! -e "$STATE/local.orig" ] && [ ! -e "$STATE/local.absent" ]; then
  die "$LOCAL has the benchmark's settings but $STATE has no backup of the original"
fi
{
  if [ -e "$STATE/local.orig" ]; then cat "$STATE/local.orig"; fi
  echo # the original may lack a final newline
  echo "$BLOCK_BEGIN"
  echo "CVMFS_PREFETCH_FILEBUNDLES=on"
  echo "CVMFS_SHARED_CACHE=no"
  echo "CVMFS_CACHE_BASE=$BENCH_CACHE_BASE"
  echo "CVMFS_QUOTA_LIMIT=${BENCH_QUOTA_MB:-10000}"
  [ -n "${BENCH_POOL_SIZE:-}" ] && echo "CVMFS_BUNDLE_POOL_SIZE=$BENCH_POOL_SIZE"
  [ -n "${BENCH_DEBUGLOG:-}" ] && echo "CVMFS_DEBUGLOG=$BENCH_DEBUGLOG"
  echo "# cvmfs-bench end"
} > "$LOCAL.bench-new"
chmod 0644 "$LOCAL.bench-new"
mv "$LOCAL.bench-new" "$LOCAL"

# cvmfs2 runs confined under SELinux: label the cache base like the system's.
if command -v selinuxenabled >/dev/null && selinuxenabled; then
  if [ -n "$system_base" ] && [ -d "$system_base" ]; then
    chcon -R --reference="$system_base" "$BENCH_CACHE_BASE"
  else
    chcon -R -t cvmfs_cache_t "$BENCH_CACHE_BASE"
  fi
  ls -Zd "$BENCH_CACHE_BASE"
fi

# The client writes its debug log as the cvmfs user; created after the
# label above so it inherits it.
if [ -n "${BENCH_DEBUGLOG:-}" ]; then
  touch "$BENCH_DEBUGLOG"
  chown "$(awk -F= '$1 == "CVMFS_USER" {print $2}' /etc/cvmfs/default.local 2>/dev/null |
    tr -d "'\"" | tail -1 | grep . || echo cvmfs)" "$BENCH_DEBUGLOG"
fi

unmount
cvmfs_config probe "$REPO"
check_instance
for p in CVMFS_PREFETCH_FILEBUNDLES CVMFS_SHARED_CACHE CVMFS_CACHE_BASE CVMFS_QUOTA_LIMIT \
  CVMFS_BUNDLE_POOL_SIZE CVMFS_DEBUGLOG CVMFS_HTTP_PROXY CVMFS_SERVER_URL; do
  printf '%s=%s\n' "$p" "$(effective "$p")"
done
