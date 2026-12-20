#!/bin/bash
# Add round-trip latency to this host's CVMFS traffic only (root):
# packets to the proxy and stratum 1 ports are delayed, nothing else.
#
#   latency.sh on 50    # +50 ms on every round trip to proxies/stratum 1
#   latency.sh off
#   latency.sh show
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
source "$here/config.env"
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }

config=$(cvmfs_config showconfig "$REPO")
# Ports of every proxy and server URL (default 80).
ports=$(printf '%s\n' "$config" | grep -E '^CVMFS_(HTTP_PROXY|SERVER_URL)=' |
  grep -oE "https?://[^;|/\"' ]+" | sed -E 's|https?://||' |
  awk -F: '{print ($2 == "" ? 80 : $2)}' | sort -u)
first_host=$(printf '%s\n' "$config" | grep -E '^CVMFS_(HTTP_PROXY|SERVER_URL)=' |
  grep -oE "https?://[^;|/:\"' ]+" | head -1 | sed -E 's|https?://||')
dev=$(ip route get "$(getent ahostsv4 "$first_host" | awk '{print $1; exit}')" |
  grep -oE 'dev [^ ]+' | awk '{print $2}')

case ${1:-} in
  on)
    delay=${2:?usage: $0 on DELAY_MS}
    tc qdisc del dev "$dev" root 2>/dev/null || true
    # Band 4 is only reachable through the filters below.
    tc qdisc add dev "$dev" root handle 1: prio bands 4
    tc qdisc add dev "$dev" parent 1:4 handle 40: netem delay "${delay}ms" limit 100000
    for port in $ports; do
      tc filter add dev "$dev" parent 1:0 protocol ip prio 1 u32 \
        match ip dport "$port" 0xffff flowid 1:4
      tc filter add dev "$dev" parent 1:0 protocol ipv6 prio 2 u32 \
        match ip6 dport "$port" 0xffff flowid 1:4
    done
    echo "+${delay} ms on $dev to ports $(printf '%s ' "$ports" | tr '\n' ' ')"
    ;;
  off) tc qdisc del dev "$dev" root 2>/dev/null || true; echo "latency off on $dev" ;;
  show) tc -s qdisc show dev "$dev"; tc filter show dev "$dev" ;;
  *) echo "usage: $0 on DELAY_MS | off | show" >&2; exit 2 ;;
esac
