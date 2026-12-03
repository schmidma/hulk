#!/bin/busybox sh
set -eu
[ "$$" = 1 ] || exit 1
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
if ! mountpoint -q /dev; then mount -t devtmpfs devtmpfs /dev; fi
exec </dev/console >/dev/console 2>&1
# Don't let a fixture-setup error look like an overlay-init recovery shell.
trap 'echo K1_VM_ASSERT_FAIL bootstrap; poweroff -f; while :; do sleep 1; done' EXIT
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t tmpfs -o mode=755 tmpfs /run
printf 'original run mount\n' >/run/k1-smoke-probe
if [ -f /overlay.ko ]; then insmod /overlay.ko; fi
cmdline=" $(cat /proc/cmdline) "
case $cmdline in
    *' k1_smoke.boot=backend-'*)
        # No udev in this fixture: provide the normal devnum link to our sole virtio disk.
        /bin/busybox mkdir -p /dev/block
        ln -s /dev/vda "/dev/block/$(cat /sys/class/block/vda/dev)";;
esac
case $cmdline in *' k1_smoke.boot=backend-base '*) exec /sbin/init "$@";; esac
exec /usr/lib/hulks/overlay-init "$@"
