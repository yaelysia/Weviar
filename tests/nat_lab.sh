#!/bin/bash
# Two members behind separate Linux NATs, built from unprivileged namespaces.
# Usage: nat_lab.sh TEST_BINARY [accept|drop] [a|b]
# "accept" is a router that answers unexpected packets itself, which is what
# makes the port of a later reply change; "drop" ignores them.
# The router of the side named last assigns a port per destination, as many
# mobile carriers do.
set -eo pipefail
binary=$(realpath "$1"); policy=${2:-accept}; carrier=${3:-none}
case "$carrier" in none|a|b) ;; *) echo "Unknown carrier: $carrier" >&2; exit 2 ;; esac
if [ -z "$WEVIAR_LAB_INSIDE" ]; then
  exec env WEVIAR_LAB_INSIDE=1 unshare -Urnm bash "$0" "$binary" "$policy" "$carrier"
fi
listing=$("$binary" --list --ignored)
mapfile -t tests < <(sed -nE 's/^(([^:]+::)*nat_laboratory): test$/\1/p' <<< "$listing")
if [ "${#tests[@]}" -ne 1 ]; then
  echo "Expected one ignored nat_laboratory test, found ${#tests[@]}" >&2
  exit 1
fi
mount -t tmpfs none /run; mkdir -p /run/netns
for n in a na r1 hub r2 nb b; do ip netns add $n; ip -n $n link set dev lo up; done
link() { # NAMESPACE DEVICE ADDRESS NAMESPACE DEVICE ADDRESS
  ip link add left type veth peer name right
  ip link set dev left netns $1 name $2; ip link set dev right netns $4 name $5
  ip -n $1 addr add $3 dev $2; ip -n $4 addr add $6 dev $5
  ip -n $1 link set dev $2 up; ip -n $4 link set dev $5 up
}
link a eth0 10.1.0.2/24 na lan 10.1.0.1/24
link na wan 203.0.113.1/30 r1 a 203.0.113.2/30
link r1 b 192.0.2.1/30 hub a 192.0.2.2/30
link hub b 192.0.2.5/30 r2 a 192.0.2.6/30
link r2 b 198.51.100.2/30 nb wan 198.51.100.1/30
link nb lan 10.2.0.1/24 b eth0 10.2.0.2/24
for n in na r1 hub r2 nb; do ip netns exec $n sysctl -qw net.ipv4.ip_forward=1; done
ip -n a route add default via 10.1.0.1; ip -n b route add default via 10.2.0.1
ip -n na route add default via 203.0.113.2; ip -n nb route add default via 198.51.100.2
ip -n r1 route add default via 192.0.2.2; ip -n r2 route add default via 192.0.2.5
ip -n hub route add 203.0.113.0/30 via 192.0.2.1; ip -n hub route add 198.51.100.0/30 via 192.0.2.6
for n in na nb; do
  ip netns exec $n nft add table ip lab
  ip netns exec $n nft 'add chain ip lab out { type nat hook postrouting priority 100; }'
  ip netns exec $n nft add rule ip lab out oifname wan masquerade $([ $n = n$carrier ] && echo fully-random)
  ip netns exec $n nft 'add chain ip lab in { type filter hook input priority 0; }'
  ip netns exec $n nft add rule ip lab in iifname wan $policy
  ip netns exec $n tc qdisc add dev wan root netem delay 5ms 2>/dev/null || true
done
run() {
  WEVIAR_LAB=$1 WEVIAR_LAB_IP=$2 WEVIAR_LAB_HUB=192.0.2.2 WEVIAR_LAB_CARRIER=$carrier \
    timeout 40 ip netns exec "$1" "$binary" --ignored --exact --nocapture "${tests[0]}" 2>&1 |
    awk -v role="$1" '{ print role ": " $0 } /^test result: ok\. 1 passed;/ { passed++ } END { exit passed != 1 }'
}
run hub & hub=$!
sleep 1
run a 10.1.0.2 & a=$!
sleep .2; run b 10.2.0.2 & b=$!
wait "$a"; wait "$b"; wait "$hub"
