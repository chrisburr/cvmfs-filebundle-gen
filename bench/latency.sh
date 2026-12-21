#!/bin/bash
# Add round-trip latency to this host's CVMFS traffic (root): packets to the
# addresses and ports of the repository's proxies and stratum 1s are
# delayed, nothing else. Other repositories going through the same proxy
# are slowed too while it is on.
#
#   latency.sh on 50    # +50 ms on every round trip to proxies/stratum 1
#   latency.sh off      # works without DNS or config.env
#   latency.sh show
#   latency.sh packets  # packets delayed so far (0 when off)
#
# `on` arms a systemd timer that turns it off after BENCH_LATENCY_MAX (12h)
# in case nothing else does.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
STATE_FILE=/run/cvmfs-bench-latency
UNIT=cvmfs-bench-latency-off

# The device carrying our qdisc: from the state file, else any device whose
# root is a prio 1: with a netem 40: under it (an earlier run that lost it).
ours() {
  if [ -s "$STATE_FILE" ]; then cat "$STATE_FILE"; return 0; fi
  local d
  for d in /sys/class/net/*; do
    d=${d##*/}
    if tc qdisc show dev "$d" | grep -q '^qdisc netem 40: parent 1:4'; then echo "$d"; fi
  done
}

off() {
  local d
  for d in $(ours); do
    if tc qdisc show dev "$d" root | grep -q '^qdisc prio 1: root'; then
      tc qdisc del dev "$d" root
      echo "latency off on $d"
    fi
  done
  rm -f "$STATE_FILE"
  systemctl stop "$UNIT.timer" 2>/dev/null || true
}

# "address port" for every proxy and server URL of REPO
targets() {
  local config hostports hp host port a
  config=$(cvmfs_config showconfig "$REPO")
  if printf '%s\n' "$config" | grep -qE '^CVMFS_HTTP_PROXY=.*\bauto\b'; then
    echo "CVMFS_HTTP_PROXY uses auto (WPAD): set the proxies explicitly for the benchmark" >&2
    return 1
  fi
  hostports=$(printf '%s\n' "$config" | grep -E '^CVMFS_(HTTP_PROXY|SERVER_URL)=' |
    grep -oE "https?://[^;|/\"' ]+" | sed -E 's|^https?://||' | sort -u)
  for hp in $hostports; do
    host=${hp%%:*}
    port=${hp#"$host"}; port=${port#:}
    getent ahosts "$host" >/dev/null || echo "warning: $host does not resolve, not delayed" >&2
    [ -n "$port" ] || port=80
    for a in $({ getent ahosts "$host" || true; } | awk '{print $1}' | sort -u); do
      echo "$a $port"
    done
  done
}

case ${1:-} in
  on)
    delay=${2:?usage: $0 on DELAY_MS}
    # shellcheck source=/dev/null
    source "$here/config.env"
    : "${REPO:?}"
    off >/dev/null
    list=$(targets)
    [ -n "$list" ] || { echo "no proxy or stratum 1 addresses found" >&2; exit 1; }
    first_v4=$(printf '%s\n' "$list" | awk '$1 !~ /:/ {print $1; exit}')
    dev=$(ip route get "${first_v4:?no IPv4 address}" | grep -oE 'dev [^ ]+' | awk '{print $2}')
    root=$(tc qdisc show dev "$dev" root | awk 'NR == 1 {print $2}')
    case $root in
      mq | fq_codel | fq | pfifo_fast | noqueue) ;;
      *) echo "$dev has a custom root qdisc ($root); not replacing it" >&2; exit 1 ;;
    esac
    # The kernel's own qdiscs have handle 0:. Any other handle was set up by
    # someone, and its settings would be lost.
    if tc qdisc show dev "$dev" | awk '$2 != "ingress" && $2 != "clsact" && $3 != "0:" { f = 1 } END { exit !f }'; then
      echo "$dev has manually configured qdiscs; not replacing them" >&2; exit 1
    fi
    echo "$dev" > "$STATE_FILE"
    trap 'off' ERR
    # Band 4 is only reachable through the filters below.
    tc qdisc add dev "$dev" root handle 1: prio bands 4
    tc qdisc add dev "$dev" parent 1:4 handle 40: netem delay "${delay}ms" limit 100000
    while read -r addr port; do
      if [[ $addr == *:* ]]; then
        tc filter add dev "$dev" parent 1:0 protocol ipv6 prio 2 u32 \
          match ip6 dst "$addr/128" match ip6 dport "$port" 0xffff flowid 1:4
      else
        tc filter add dev "$dev" parent 1:0 protocol ip prio 1 u32 \
          match ip dst "$addr/32" match ip dport "$port" 0xffff flowid 1:4
      fi
    done <<< "$list"
    trap - ERR
    if command -v systemd-run >/dev/null; then
      systemctl reset-failed "$UNIT.timer" "$UNIT.service" 2>/dev/null || true
      # Through bash: SELinux does not let systemd execute a script in a home
      # directory itself.
      systemd-run --quiet --unit="$UNIT" --on-active="${BENCH_LATENCY_MAX:-12h}" \
        /bin/bash "$here/latency.sh" off ||
        echo "warning: no off timer armed; run latency.sh off yourself" >&2
    fi
    echo "+${delay} ms on $dev to $(printf '%s\n' "$list" | wc -l) proxy/stratum 1 address:port pairs"
    ;;
  off) off ;;
  show) for d in $(ours); do tc -s qdisc show dev "$d"; tc filter show dev "$d"; done ;;
  packets)
    n=0
    for d in $(ours); do
      n=$(tc -s qdisc show dev "$d" | awk '/^qdisc netem 40:/ {f = 1} f && /Sent/ {print $4; exit}')
    done
    echo "${n:-0}"
    ;;
  *) echo "usage: $0 on DELAY_MS | off | show | packets" >&2; exit 2 ;;
esac
