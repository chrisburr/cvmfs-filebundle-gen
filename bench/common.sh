# shellcheck shell=bash
# shellcheck disable=SC2034  # used by the scripts sourcing this
# here: set by the sourcing script
# Shared by the client-side scripts (root): configuration and the checks
# that keep them to the test repository's own cache and mount.
# shellcheck source=/dev/null
source "${here:?}/config.env"
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
: "${REPO:?set REPO in config.env}" "${BENCH_CACHE_BASE:?set BENCH_CACHE_BASE in config.env}"

die() { echo "$*" >&2; exit 1; }

MNT=/cvmfs/$REPO
LOCAL=/etc/cvmfs/config.d/$REPO.local
# Written by client-setup.sh; teardown.sh and run.sh act only if present.
STATE=$BENCH_CACHE_BASE/.bench-state

case $REPO in
  lhcb.cern.ch | lhcb-condb.cern.ch | sft.cern.ch | cvmfs-config.cern.ch | grid.cern.ch)
    die "REPO=$REPO is a production repository: this kit wipes and remounts REPO" ;;
esac
case $BENCH_CACHE_BASE in
  /*/*) ;;
  *) die "BENCH_CACHE_BASE=$BENCH_CACHE_BASE: need an absolute path at least two levels deep" ;;
esac
system_base=$(cvmfs_config showconfig lhcb.cern.ch 2>/dev/null |
  sed -n 's/^CVMFS_CACHE_BASE=\([^ ]*\).*/\1/p')
system_base=${system_base//\'/}
for b in /var/lib/cvmfs /home/cvmfs "$system_base"; do
  if [ -n "$b" ]; then
    case $(realpath -m "$BENCH_CACHE_BASE")/ in
      "$(realpath -m "$b")"/*) die "BENCH_CACHE_BASE=$BENCH_CACHE_BASE is inside a system cache base ($b)" ;;
    esac
  fi
done

BLOCK_BEGIN="# cvmfs-bench begin (teardown.sh removes this block)"
# Whether the repository's .local currently carries the benchmark's settings
has_block() { grep -q '^# cvmfs-bench begin' "$LOCAL" 2>/dev/null; }

# The state belongs to one repository: never apply it to another.
require_state() {
  [ -e "$STATE/marker" ] || die "no $STATE/marker: client-setup.sh has not run with this config.env"
  [ "$(cat "$STATE/marker")" = "$REPO" ] ||
    die "$BENCH_CACHE_BASE was set up for $(cat "$STATE/marker"), not $REPO:" \
      "run teardown.sh with that REPO in config.env first"
}

# Whether REPO is mounted, without triggering autofs.
mounted() { awk -v m="$MNT" '$2 == m && $3 == "fuse" { f = 1 } END { exit !f }' /proc/mounts; }

# The value REPO's running instance uses (not what the files say now).
effective() {
  { cvmfs_talk -i "$REPO" parameters 2>/dev/null || true; } |
    sed -n "s/^$1=\([^ ]*\).*/\1/p" | head -1 | tr -d "'\""
}

# Fail unless the running instance uses the benchmark's own cache, so wiping
# BENCH_CACHE_BASE/REPO never touches another repository's cache.
check_instance() {
  local base shared prefetch
  base=$(effective CVMFS_CACHE_BASE)
  shared=$(effective CVMFS_SHARED_CACHE)
  prefetch=$(effective CVMFS_PREFETCH_FILEBUNDLES)
  [ "$base" = "$BENCH_CACHE_BASE" ] && [ "$shared" = no ] &&
    [ "$prefetch" = "${BENCH_PREFETCH:-on}" ] ||
    die "$REPO runs with CVMFS_CACHE_BASE=$base CVMFS_SHARED_CACHE=$shared" \
      "CVMFS_PREFETCH_FILEBUNDLES=$prefetch; run client-setup.sh (and check nothing holds $MNT open)"
}

# pids of REPO's cvmfs2 processes (the client and its watchdog)
instance_pids() {
  local p
  for p in $(pgrep -x cvmfs2 || true); do
    tr '\0' ' ' < "/proc/$p/cmdline" 2>/dev/null |
      grep -qE " ${MNT//./\\.}( |\$)" && echo "$p"
  done
  return 0
}

# Unmount REPO and wait until its client has exited. Never forces: a busy
# mount stops the script instead.
unmount() {
  local i
  for i in 1 2 3 4 5; do
    mounted || break
    umount "$MNT" 2>/dev/null || sleep 1
  done
  mounted && die "$MNT is busy, not unmounting it by force (fuser -vm $MNT)"
  for _ in $(seq 1 60); do
    [ -z "$(instance_pids)" ] && return 0
    sleep 0.5
  done
  die "the cvmfs2 process of $REPO did not exit after unmounting"
}
