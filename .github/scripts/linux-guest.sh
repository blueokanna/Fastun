#!/usr/bin/env bash
# Run inside a fresh network and mount namespace.
set -euo pipefail

# Show the interfaces in this namespace, including their packet counters.
mount -t sysfs sysfs /sys
sysctl -q -w net.ipv4.ip_forward=1 net.ipv6.conf.all.forwarding=1
ip link set lo up

# Tests that remove routes still need a default route. Nothing leaves the namespace.
ip link add dummy0 type dummy
ip addr add 192.0.2.1/24 dev dummy0
ip link set dummy0 up
ip route add default dev dummy0
ip -6 route add default dev dummy0

exec "$@"
