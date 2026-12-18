#!/system/bin/sh
# Called by android.sh after unshare. sysfs must describe the test network namespace.
set -eu
mount -o rprivate none /
mount -t sysfs sysfs /sys
ip link set lo up
ip link add dummy0 type dummy
ip addr add 192.0.2.1/24 dev dummy0
ip link set dummy0 up
ip route add default dev dummy0
ip -6 route add default dev dummy0
cd /data/local/tmp
timeout 30 ./standalone
timeout 60 ./alloc-lib --test-threads=1
timeout 60 ./i686-lib --test-threads=1
timeout 60 ./std-lib --test-threads=1
for suite in native native-std i686-native device tap; do
    timeout 300 "./$suite" --ignored --test-threads=1
done
