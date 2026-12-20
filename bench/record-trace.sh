#!/bin/bash
# Record the files a login opens, in first-open order, using variant B.
# Run on any machine with the test repository mounted (no root needed).
#
#   record-trace.sh > trace-B.txt
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
source "$here/config.env"
env=/cvmfs/$REPO/$BENCH_DIR/${1:-B}/linux-64
out=$(mktemp)
home=$(mktemp -d)
trap 'rm -rf -- "$out" "$home"' EXIT
strace -f -qq -e trace=open,openat,execve -o "$out" \
  env -i HOME="$home" PATH=/usr/bin:/bin OVERRIDE_LBENVROOT="$env" \
  bash --noprofile --norc -c '. /cvmfs/lhcb.cern.ch/lib/LbEnv-stable.sh; command -v lb-run >/dev/null'
grep -vE '= -1 E' "$out" | grep -oE '"/cvmfs/[^"]+"' | tr -d '"' |
  grep "^/cvmfs/$REPO/" | awk '!seen[$0]++'
