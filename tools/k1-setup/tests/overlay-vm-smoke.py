#!/usr/bin/env python3
"""Opt-in K1 overlay smoke test for maintainers, without a robot.

Run unprivileged on x86-64 Linux with /dev/kvm, QEMU, e2fsprogs, readelf,
ldd and (for .ko.zst) zstd. Provide a direct-boot kernel with built-in
virtio PCI/block and ext4 and its matching OverlayFS module, or omit
--overlay-module if OverlayFS is built in. Supply a static BusyBox with
mount, pivot_root, chroot and the usual shell/file/console applets.

The guest uses the host's Arch-style systemd, util-linux and Python. The
backend image requires pacman's python file list, GNU tar and mke2fs with
archive support. No host configuration or site packages are included.
QEMU direct-boots the supplied kernel without networking: extlinux files
are really edited on ext4, but firmware, the vendor initramfs, SSH, robot
networking and provisioning are not exercised.
"""

import argparse
import os
from pathlib import Path
import re
import selectors
import shutil
import signal
import subprocess
import tempfile
import time

TESTS = Path(__file__).resolve().parent
INIT = "/usr/lib/hulks/overlay-init"
DATA = "/var/lib/hulks/overlay"
LAYER = DATA + "/layers/layer-k9x1"
UPPER = LAYER + "/upper"
FRESH = DATA + "/layers/layer-fresh"
DEFAULT = "/etc/systemd/system/default.target"
FIRST = "/usr/lib/systemd/system/k1-first.target"
SECOND = "/usr/lib/systemd/system/k1-second.target"
CUSTOM = "/usr/lib/systemd/system/k1-custom.target"
NATIVE_BOOTS = ("first", "second", "third", "fresh")
FSTAB = b"/dev/root / ext4 defaults 0 1\n"
UPPER_FSTAB = b"# explicit upper configuration\n" + FSTAB
MARKER = b"persisted through native poweroff\n"
SENTINEL = UPPER + "/k1-smoke-sentinel"


def tool(*args):
    return subprocess.check_output(args, timeout=30)


def install_backend_fixture(put, copy, source):
    copy("/usr/bin/unshare")
    copy("/usr/bin/python3")
    stdlib = Path(os.fsdecode(tool("/usr/bin/python3", "-IS", "-c",
                                   "import sysconfig; print(sysconfig.get_path('stdlib'))")).strip())
    # Use the package manifest, not an unrestricted copy of an installed Python tree.
    for path in map(Path, os.fsdecode(tool("pacman", "-Qlq", "python")).splitlines()):
        if not path.is_relative_to(stdlib) or {"site-packages", "dist-packages", "test", "tests"}.intersection(path.parts):
            continue
        if path.suffix == ".py" and path.stem not in ("sitecustomize", "usercustomize"):
            put(str(path), path.read_bytes())
        elif path.suffix == ".so" and path.parent == stdlib / "lib-dynload":
            copy(str(path))
    put("/usr/lib/hulks/guest-backend-check.py", (TESTS / "guest-backend-check.py").read_bytes())
    put("/usr/lib/hulks/remote.py", (TESTS.parents[1] / "pepsi/src/boot/remote.py").read_bytes())
    put("/usr/lib/hulks/initializer.payload", source)
    put("/boot/Image", b"fixture kernel\n")
    put("/boot/initrd", b"fixture initrd\n")
    put("/boot/extlinux/extlinux.conf", b"DEFAULT primary\nLABEL primary\n  LINUX /boot/Image\n"
                                       b"  INITRD /boot/initrd\n  APPEND ${cbootargs} rw\n")


def make_root(root, source, busybox, module, *, backend=False):
    def put(path, data, mode=0o644):
        dest = root / path.lstrip("/")
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(data)
        dest.chmod(mode)

    def copy(path):
        put(path, Path(path).read_bytes(), 0o755)
        for lib in re.findall(rb"^\s*(?:\S+ => )?(/\S+) \(", tool("ldd", path), re.M):
            library = os.fsdecode(lib)
            put(library, Path(library).read_bytes(), 0o755)

    for directory in ("bin", "dev", "proc", "sys", "run", "var/lib"):
        (root / directory).mkdir(parents=True)
    put("/bin/busybox", busybox.read_bytes(), 0o755)
    for app in "sh mount mountpoint insmod poweroff sleep sync cat awk find ln readlink tr".split():
        (root / "bin" / app).symlink_to("busybox")
    for exe in (
        "/usr/bin/findmnt", "/usr/bin/stat", "/usr/bin/mount", "/usr/bin/umount",
        "/usr/bin/systemctl", "/usr/lib/systemd/systemd", "/usr/lib/systemd/systemd-executor",
        "/usr/lib/systemd/systemd-shutdown",
        "/usr/lib/systemd/system-generators/systemd-fstab-generator",
    ):
        copy(exe)
    (root / "lib").symlink_to("usr/lib")
    (root / "lib64").symlink_to("usr/lib64")
    require((root / "lib64/ld-linux-x86-64.so.2").is_file(), "missing guest ELF loader")
    if module:
        data = tool("zstd", "-dc", module) if module.name.endswith(".zst") else module.read_bytes()
        put("/overlay.ko", data)
    if backend:
        install_backend_fixture(put, copy, source)
    else:
        put(INIT, source, 0o755)
    put("/sbin/k1-smoke-bootstrap", (TESTS / "guest-bootstrap.sh").read_bytes(), 0o755)
    put("/usr/lib/hulks/guest-check", (TESTS / "guest-check.sh").read_bytes(), 0o755)
    (root / "sbin/init").symlink_to("/usr/lib/systemd/systemd")
    put("/etc/fstab", FSTAB)
    put("/etc/machine-id", os.urandom(16).hex().encode() + b"\n")
    put("/etc/os-release", b'ID=k1-smoke\nNAME="K1 Smoke Test"\n')
    put("/etc/passwd", b"root:x:0:0:root:/:/bin/sh\n")
    put("/etc/group", b"root:x:0:\n")
    (root / "etc/mtab").symlink_to("/proc/self/mounts")
    for unit in (
        "poweroff.target systemd-poweroff.service shutdown.target umount.target final.target "
        "basic.target sysinit.target sockets.target timers.target paths.target slices.target "
        "local-fs.target local-fs-pre.target swap.target"
    ).split():
        path = "/usr/lib/systemd/system/" + unit
        put(path, Path(path).read_bytes())
    for path in (FIRST, SECOND, CUSTOM):
        check = f"k1-smoke@{Path(path).name}.service"
        put(path, f"[Unit]\nDefaultDependencies=no\nWants={check}\nAfter={check}\n".encode())
    put("/etc/systemd/system/k1-smoke@.service", b"""[Unit]
DefaultDependencies=no
IgnoreOnIsolate=yes
Before=shutdown.target
[Service]
Type=oneshot
# Avoid an implicit per-template slice that can stop the check during poweroff.
Slice=system.slice
StandardOutput=tty
StandardError=tty
TTYPath=/dev/console
ExecStart=/usr/lib/hulks/guest-check %i
""")
    (root / DEFAULT.lstrip("/")).symlink_to(FIRST)
    for path in (root, *root.rglob("*")):
        if not path.is_symlink() and path.is_dir():
            path.chmod(0o755)

    if backend:  # Start from virgin ext4; prepare-fresh must install the initializer and backing layout.
        return
    data = root / DATA.lstrip("/")
    data.mkdir(mode=0o700, parents=True)
    (data / "layers").mkdir(mode=0o700)
    for layer in (LAYER, FRESH):
        pair = root / layer.lstrip("/")
        pair.mkdir(mode=0o700)
        (pair / "upper").mkdir(mode=0o755)  # Supplies the mode of the merged root.
        (pair / "upper").chmod(0o755)
        (pair / "work").mkdir(mode=0o700)
    (data / "selected").write_text(Path(LAYER).name + "\n")


def require(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def debug(image, command, *, change=False, missing=False):
    result = subprocess.run(
        ["debugfs", *(["-w"] if change else []), "-R", command, image],
        capture_output=True, check=True, timeout=30,
    )
    errors = result.stderr.splitlines()[1:]  # debugfs always prints its version.
    if missing:
        ok = bool(errors) and all(b"File not found" in line for line in errors)
    else:
        ok = not errors
    require(ok, f"debugfs {command}: {result.stderr.decode(errors='replace').strip()}")
    return result.stdout


def seed_recovery_fault(image, mode):
    if mode == "bad-selector":
        debug(image, f"rm {DATA}/selected", change=True)
        write_file(image, DATA + "/selected", (Path(LAYER).name + "\nextra\n").encode())
        return
    if mode == "missing-workdir":
        debug(image, f"rmdir {LAYER}/work", change=True)
        return
    if mode == "bad-workdir":
        # EPERM creating the internal work directory can cause a successful RO mount.
        debug(image, f"set_inode_field {LAYER}/work flags 0x80010", change=True)
        write_file(image, SENTINEL, MARKER)
        return
    parent, name, data = ("sbin", "init", b"\x7fELF") if mode == "malformed-init" else (
        "etc", "fstab", FSTAB + b"/swapfile none swap sw 0 0\n",
    )
    debug(image, f"mkdir {UPPER}/{parent}", change=True)
    write_file(image, f"{UPPER}/{parent}/{name}", data, "0755" if name == "init" else "0644")


def write_file(image, path, data, perms="0644"):
    payload = image.parent / "payload"
    payload.write_bytes(data)
    debug(image, f"write {payload} {path}", change=True)
    debug(image, f"set_inode_field {path} mode 010{perms}", change=True)
    require(debug(image, "cat " + path) == data, f"could not seed {path}")


class Serial:
    def __init__(self, proc, selector):
        self.proc = proc
        self.selector = selector
        self.deadline = time.monotonic() + 60
        self.log = bytearray()
        self.position = 0

    def expect(self, pattern):
        while True:
            require(not re.search(rb"(?:Kernel panic|K1_VM_ASSERT_FAIL)[^\r\n]*\n", self.log), "guest failed")
            match = re.compile(pattern + rb"[^\S\n]*\n", re.M).search(self.log, self.position)
            if match:
                self.position = match.end()
                return match.groups()
            remaining = self.deadline - time.monotonic()
            require(remaining > 0 and self.selector.select(remaining), f"guest timed out waiting for {pattern!r}")
            chunk = os.read(self.proc.stdout.fileno(), 65536)
            require(bool(chunk), f"QEMU exited waiting for {pattern!r}")
            self.log.extend(chunk)
            require(len(self.log) <= 2 * 1024**2, "guest serial log exceeded 2 MiB")

    def send(self, command):
        self.proc.stdin.write(command.encode() + b"\n")
        self.proc.stdin.flush()


def boot(image, kernel, case, append=""):
    print(f"Booting {case}", flush=True)
    args = [
        "qemu-system-x86_64", "-enable-kvm", "-m", "512M", "-smp", "1", "-nic", "none",
        "-monitor", "none", "-serial", "stdio", "-display", "none", "-no-reboot", "-kernel", kernel,
        "-append", f"root=/dev/vda rw console=ttyS0 init=/sbin/k1-smoke-bootstrap loglevel=5 "
        f"k1_smoke.boot={case} systemd.log_target=console systemd.log_color=0 {append}",
        "-drive", f"file={image},format=raw,if=virtio",
    ]
    serial = None
    with subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as proc:
        try:
            with selectors.DefaultSelector() as sel:
                sel.register(proc.stdout, selectors.EVENT_READ)
                serial = Serial(proc, sel)
                result = None
                if case.startswith("backend-"):
                    result = serial.expect(rb"^K1_VM_BACKEND ([0-9a-f-]{36}) ([a-zA-Z0-9_-]{1,64})")
                elif case in NATIVE_BOOTS:
                    serial.expect(rb"^K1_VM_POWEROFF " + case.encode())
                else:
                    check_recovery(serial, case)
                serial.expect(rb"[^\r\n]*reboot: Power down")
                require(proc.wait(timeout=5) == 0, "QEMU poweroff failed")
                return result
        except Exception:
            if serial is not None:
                print(serial.log.decode(errors="replace")[-8000:])
            raise
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


def check_recovery(serial, case):
    serial.expect(rb"^[^\r\n]*staying in recovery[^\r\n]*")
    root = "overlay" if case in ("malformed-init", "unsupported-fstab") else "ext4"
    command = f'/usr/lib/hulks/guest-check recovery {case} {root} {{}} "$$"'
    marker = rb" pid=(\d+) root=" + root.encode() + rb" ppid=1"
    serial.send(command.format("A"))
    (first,) = serial.expect(rb"^K1_VM_RECOVERY_A" + marker)
    serial.send("exit\n" + command.format("B"))
    (second,) = serial.expect(rb"^K1_VM_RECOVERY_B" + marker)
    require(first != second, "recovery did not start a new shell after exit")
    serial.send("sync; poweroff -f")


def check_clean_ext4(image):
    # Do NOT remount, run fsck, or replay the journal before taking this measurement.
    stats = tool("dumpe2fs", "-h", image)
    features = re.search(rb"^Filesystem features:\s*([^\n]*)", stats, re.M)
    require(features, "missing ext4 feature flags")
    pending = {b"needs_recovery", b"orphan_present"}.intersection(features[1].split())
    require(not pending, f"ext4 needs cleanup after native poweroff: {sorted(pending)}")
    require(re.search(rb"^Filesystem state:\s+clean$", stats, re.M), "ext4 is not clean after native poweroff")


def run(work, kernel, busybox, module):
    root = work / "root"
    source = (TESTS.parent / "overlay-init").read_bytes()
    make_root(root, source, busybox, module)
    base, image = work / "base.raw", work / "vm.raw"
    with base.open("wb") as disk:
        disk.truncate(256 * 1024**2)
    tool("mke2fs", "-q", "-t", "ext4", "-d", root, base)
    require(debug(base, "cat " + INIT) == source, "guest initializer differs from source snapshot")

    shutil.copyfile(base, image)
    boot(image, kernel, "first")
    check_clean_ext4(image)
    require(debug(image, "cat /etc/fstab") == FSTAB, "base fstab changed")
    debug(image, "stat " + UPPER + "/etc/fstab", missing=True)
    debug(image, "stat " + UPPER + DEFAULT, missing=True)
    write_file(image, UPPER + "/etc/fstab", UPPER_FSTAB)
    # Change the base default before each boot. Second inherits; third starts
    # with the upper override already present and must retain it.
    for case, base_default in (("second", SECOND), ("third", FIRST)):
        debug(image, "rm " + DEFAULT, change=True)
        debug(image, f"symlink {DEFAULT} {base_default}", change=True)
        boot(image, kernel, case)
        check_clean_ext4(image)
        require(debug(image, "cat /etc/fstab") == FSTAB, "base fstab changed")
        require(debug(image, "cat " + UPPER + "/etc/fstab") == UPPER_FSTAB, "upper fstab changed")
        require(debug(image, "cat " + UPPER + "/etc/k1-smoke-write") == MARKER, "wrong persistent overlay write")
        require(base_default.encode() in debug(image, "stat " + DEFAULT), f"base default changed during {case} boot")
        require(CUSTOM.encode() in debug(image, "stat " + UPPER + DEFAULT), "upper default override did not persist")

    debug(image, f"rm {DATA}/selected", change=True)
    write_file(image, DATA + "/selected", (Path(FRESH).name + "\n").encode())
    boot(image, kernel, "fresh")
    check_clean_ext4(image)
    require(debug(image, "cat " + FRESH + "/upper/etc/k1-smoke-write") == b"fresh write\n", "wrong fresh upper write")
    require(debug(image, "cat " + UPPER + "/etc/k1-smoke-write") == MARKER, "inactive upper changed")
    require(CUSTOM.encode() in debug(image, "stat " + UPPER + DEFAULT), "inactive upper default changed")

    for case in ("malformed-init", "bad-workdir", "unsupported-fstab", "bad-selector", "missing-workdir"):
        shutil.copyfile(base, image)
        seed_recovery_fault(image, case)
        boot(image, kernel, case)
        if case == "bad-workdir":
            # Forced recovery poweroff may leave metadata in the journal.
            tool("e2fsck", "-p", "-E", "journal_only", image)
            require(debug(image, "cat " + SENTINEL) == MARKER, "upper sentinel changed during recovery")
    backend_root = work / "backend-root"
    make_root(backend_root, source, busybox, module, backend=True)
    # Normalize ownership offline. Never mount or chown a guest filesystem on the host.
    archive = work / "backend.tar"
    tool("tar", "--owner=0", "--group=0", "-cf", archive, "-C", backend_root, ".")
    with image.open("wb") as disk:
        disk.truncate(512 * 1024**2)
    tool("mke2fs", "-q", "-t", "ext4", "-d", archive, image)
    append = ""
    for phase in ("base", "first", "persist", "fresh", "final"):
        boot_id, selected = boot(image, kernel, "backend-" + phase, append)
        check_clean_ext4(image)
        require(debug(image, "cat " + DATA + "/selected") == selected + b"\n", "wrong physical selection")
        append = f"k1_smoke.previous={boot_id.decode()} k1_smoke.expected={selected.decode()}"
    print("K1 overlay and boot backend VM smoke tests passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--kernel", type=Path, required=True, help="x86-64 bootable kernel image")
    parser.add_argument("--busybox", type=Path, required=True, help="static x86-64 BusyBox with mount and pivot_root")
    parser.add_argument("--overlay-module", type=Path, help="matching OverlayFS .ko or .ko.zst (omit for built-in)")
    args = parser.parse_args()
    require(os.uname().sysname == "Linux" and os.uname().machine == "x86_64", "requires x86-64 Linux")
    require(os.geteuid() != 0 and os.access("/dev/kvm", os.R_OK | os.W_OK), "run unprivileged with access to /dev/kvm")
    require(not re.search(rb"^\s*INTERP\s", tool("readelf", "-lW", args.busybox), re.M), "BusyBox must be static")
    os.environ["LC_ALL"] = "C"
    # SIGTERM (like Ctrl-C) must unwind QEMU and the private scratch directory.
    def interrupted(_signum, _frame):
        raise KeyboardInterrupt
    signal.signal(signal.SIGTERM, interrupted)
    with tempfile.TemporaryDirectory(prefix="k1-overlay-vm-", dir="/var/tmp") as tmp:
        run(Path(tmp), args.kernel, args.busybox, args.overlay_module)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        raise SystemExit(str(error)) from error
    except KeyboardInterrupt:
        raise SystemExit(130) from None
