#!/bin/busybox sh
set -eu
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
fail() { printf 'K1_VM_ASSERT_FAIL: %s\n' "$*"; exit 1; }
[ "$(cat /run/k1-smoke-probe)" = 'original run mount' ] || fail 'missing fixture /run'
root_type=$(findmnt -nro FSTYPE --mountpoint /)
park=/run/hulks/overlay/old-root
data=/var/lib/hulks/overlay
not_parked() {
    if findmnt -n --mountpoint "$park"; then fail 'old root is still mounted'; fi
    [ ! -e "$park/etc" ] || fail 'base tree still exposed through old root'
}

# Inspect the interactive recovery shell, not this assertion subprocess.
if [ "${1:-}" = recovery ]; then
    [ "$root_type" = "$3" ] || fail "recovery root is $root_type, expected $3"
    if [ "$root_type" = overlay ]; then not_parked; fi
    case $2 in
        missing-workdir) [ ! -e "$data/layers/layer-k9x1/work" ] || fail 'missing work directory was recreated';;
        malformed-init) [ "$(stat -c %s /sbin/init)" = 4 ] || fail 'malformed init fixture not visible';;
        unsupported-fstab)
            [ "$(cat /etc/fstab)" = "$(printf '/dev/root / ext4 defaults 0 1\n/swapfile none swap sw 0 0\n')" ] || fail 'unsupported fstab was modified or masked';;
    esac
    ppid=$(awk '/^PPid:/ {print $2}' "/proc/$5/status")
    [ "$ppid" = 1 ] || fail 'recovery shell is not a direct child of PID 1'
    cmdline=$(tr '\000' ' ' </proc/1/cmdline)
    case $cmdline in *'/usr/lib/hulks/overlay-init '*) ;; *) fail "unexpected PID 1: $cmdline";; esac
    printf 'K1_VM_RECOVERY_%s pid=%s root=%s ppid=%s\n' "$4" "$5" "$root_type" "$ppid"
    exit 0
fi

case " $(cat /proc/cmdline) " in
    *' k1_smoke.boot=backend-'*)
        [ "$1" = k1-first.target ] || fail 'wrong backend fixture target'
        unshare --mount --propagation private /usr/bin/python3 -BS /usr/lib/hulks/guest-backend-check.py || fail 'boot backend check'
        systemctl --no-block poweroff || fail 'native poweroff request failed'
        exit 0;;
    *' k1_smoke.boot=first '*) boot=first;;
    *' k1_smoke.boot=second '*) boot=second;;
    *' k1_smoke.boot=third '*) boot=third;;
    *' k1_smoke.boot=fresh '*) boot=fresh;;
    *) fail 'missing fixture boot mode';;
esac
[ "$(readlink /proc/1/exe)" = /usr/lib/systemd/systemd ] || fail 'real systemd is not PID 1'
[ "$root_type" = overlay ] || fail 'root is not OverlayFS'
not_parked
[ "$(stat -c %a /)" = 755 ] || fail 'merged root mode is not 0755'
name=layer-k9x1
if [ "$boot" = fresh ]; then name=layer-fresh; fi
options=$(findmnt -nro FS-OPTIONS --mountpoint /)
for option in rw "upperdir=$data/layers/$name/upper" "workdir=$data/layers/$name/work"; do
    case ,$options, in *,"$option",*) ;; *) fail "missing overlay mount option: $option";; esac
done
for pair in dev:devtmpfs proc:proc sys:sysfs run:tmpfs; do
    [ "$(findmnt -nro FSTYPE --mountpoint "/${pair%:*}")" = "${pair#*:}" ] || fail "missing mount: $pair"
done
[ "$(findmnt -nro FSTYPE --mountpoint "$data")" = tmpfs ] || fail 'missing backing tree mask'
case ,$(findmnt -nro VFS-OPTIONS --mountpoint "$data"), in *,ro,*) ;; *) fail 'backing mask is writable';; esac
[ -z "$(find "$data" -mindepth 1 -maxdepth 1 -print -quit)" ] || fail 'raw backing data exposed'

anchor=/run/initramfs/hulks/overlay
[ "$(findmnt -nro FSTYPE,FSROOT --mountpoint "$anchor")" = 'ext4 /var/lib/hulks/overlay/staging' ] || fail 'anchor does not bind empty ext4 staging directory'
[ "$(stat -c %a "$anchor")" = 700 ] && [ -z "$(find "$anchor" -mindepth 1 -maxdepth 1 -print -quit)" ] || fail 'anchor not empty and private'
case ,$(findmnt -nro VFS-OPTIONS --mountpoint "$anchor"), in *,ro,*) ;; *) fail 'anchor VFS mount is writable';; esac
case ,$(findmnt -nro FS-OPTIONS --mountpoint "$anchor"), in *,rw,*) ;; *) fail 'anchor ext4 superblock is read-only during runtime';; esac
[ -f /etc/fstab ] && [ ! -s /etc/fstab ] || fail 'root-only fstab not masked with empty file'
case ,$(findmnt -nro VFS-OPTIONS --mountpoint /etc/fstab), in *,ro,*) ;; *) fail 'fstab mask is not read-only';; esac

link=/etc/systemd/system/default.target
case $boot in
    first|fresh) target=k1-first.target;;
    second) target=k1-second.target;;
    third) target=k1-custom.target;;
esac
[ "${1:-}" = "$target" ] || fail "$boot boot started ${1:-no instance}, expected $target"
[ "$(readlink "$link")" = "/usr/lib/systemd/system/$target" ] || fail "wrong default.target link on $boot boot"
if [ "$boot" = second ] || [ "$boot" = third ]; then
    [ "$(cat /etc/k1-smoke-write)" = 'persisted through native poweroff' ] || fail 'first overlay write did not persist'
fi
case $boot in
    first)
        [ ! -e /etc/k1-smoke-write ] || fail 'unexpected prior overlay write'
        printf 'persisted through native poweroff\n' >/etc/k1-smoke-write;;
    second)
        ln -sfnT /usr/lib/systemd/system/k1-custom.target "$link";;
    fresh)
        [ ! -e /etc/k1-smoke-write ] || fail 'inactive upper write visible in fresh root'
        printf 'fresh write\n' >/etc/k1-smoke-write;;
esac
# No --force: the manager must run shutdown.target and umount.target first.
systemctl --no-block poweroff || fail 'native poweroff request failed'
printf 'K1_VM_POWEROFF %s\n' "$boot"
