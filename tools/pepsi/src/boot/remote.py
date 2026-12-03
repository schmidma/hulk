"""K1 physical boot metadata. Rust invokes the root helper in an rprivate mount namespace."""

import fcntl
import hashlib
import json
import os
import re
import secrets
import shutil
import stat
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

DATA = 'var/lib/hulks/overlay'
ANCHOR = '/run/initramfs/hulks/overlay'
INIT = 'usr/lib/hulks/overlay-init'
CONF = 'boot/extlinux/extlinux.conf'
NAME = r'[A-Za-z0-9][A-Za-z0-9_-]{0,63}'
DEFAULT = re.compile(r'^DEFAULT[ \t]+(\S+)[ \t]*$', re.M)


class Refused(Exception):
    """Public diagnostic; never include private file contents or request data."""


def require(condition, message):
    if not condition:
        raise Refused(message)


def findmnt(path, columns):
    return subprocess.check_output(['findmnt', '-nro', columns, '--mountpoint', path], text=True).split()


def running_root():
    """Identify the running layer from the kernel, not from the next-boot selector."""
    fs, fsroot, vfs, options = findmnt('/', 'FSTYPE,FSROOT,VFS-OPTIONS,FS-OPTIONS')
    writable = 'rw' in vfs.split(',') and 'rw' in options.split(',')
    require(fsroot == '/', 'not a filesystem root')
    if fs == 'ext4':
        return None, writable
    options = options.split(',')
    upper = next((s for s in options if s.startswith('upperdir=')), '')
    layer = re.fullmatch(rf'upperdir=/{DATA}/layers/({NAME})/upper', upper)
    require(fs == 'overlay' and layer and f'lowerdir=/{DATA}/staging/lower' in options and
            f'workdir=/{DATA}/layers/{layer[1]}/work' in options, 'unrecognized overlay root')
    return layer[1], writable


@dataclass(frozen=True)
class Boot:
    boot_id: str
    device: str
    running: str | None
    writable: bool

    def state(self, default):
        return dict(mode='overlay' if self.running else 'base', boot_id=self.boot_id,
                    backing_device=self.device, running_layer=self.running, root_writable=self.writable,
                    default=default)


@contextmanager
def physical_boot(write):
    # The lock lives on the common /run, not inside our namespace's private alias.
    with open('/run/hulks-boot.lock', 'a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise Refused('another boot metadata operation is in progress') from None
        running, writable = running_root()
        require(not write or writable, 'running root not writable')
        fs, fsroot, device = findmnt(ANCHOR if running else '/', 'FSTYPE,FSROOT,MAJ:MIN')
        require(fs == 'ext4' and fsroot == (f'/{DATA}/staging' if running else '/'),
                'physical ext4 backing device not found')
        boot = Boot(Path('/proc/sys/kernel/random/boot_id').read_text().strip(), device, running, writable)
        # Neither mount carries nested live mounts (in particular, a mounted /boot).
        base = Path(tempfile.mkdtemp(prefix='hulks-boot-', dir='/run'))
        try:
            if running:
                subprocess.run(['mount', '-i', '-n', '-t', 'ext4', '/dev/block/' + device, base], check=True)
            else:
                subprocess.run(['mount', '-i', '-n', '--bind', '/', base], check=True)
            try:
                if not write:
                    subprocess.run(['mount', '-i', '-n', '-o', 'remount,bind,ro', base, base], check=True)
                yield base, boot
            finally:
                # Preserve the original publication diagnostic if teardown also fails.
                if subprocess.run(['umount', '-i', '-n', base]).returncode and not sys.exc_info()[0]:
                    raise Refused('boot operation completed; private mount teardown failed')
        finally:
            if not os.path.ismount(base):
                base.rmdir()


def physical_path(root, relative):
    relative = Path(relative)
    require(not relative.is_absolute() and '..' not in relative.parts, 'path escapes physical root')
    path = root
    for part in relative.parts:
        path /= part
        require(not path.is_symlink(), 'indirect physical path')
    return path


def set_default(config, target):
    require(re.search(rf'^LABEL {target}[ \t]*$', config, re.M), 'missing requested boot entry')
    updated, count = DEFAULT.subn('DEFAULT ' + target, config)
    require(count == 1, 'expected one extlinux DEFAULT line')
    return updated


def fresh_config(config):
    # Copy the physical primary stanza verbatim, including its kernel, initrd and board arguments.
    header, *entries = re.split(r'(?m)(?=^LABEL )', config)
    primary = [e for e in entries if e.splitlines()[0].strip() == 'LABEL primary']
    require(len(primary) == 1, 'expected one primary boot entry')
    clone = primary[0].replace('LABEL primary', 'LABEL HULKs', 1)
    clone = re.sub(r'(?m)^([ \t]+MENU LABEL) .*$', r'\1 HULKs', clone)
    require(re.search(r'(?m)^\s*(LINUX|KERNEL)[ \t]+\S+', clone) and
            re.search(r'(?m)^\s*INITRD[ \t]+\S+', clone), 'missing physical kernel or initrd directive')
    clone, count = re.subn(r'(?m)^([ \t]+APPEND[ \t]+.+)$', rf'\1 init=/{INIT}', clone)
    require(count == 1, 'expected one primary kernel command line')
    header, count = re.subn(r'(?m)^TIMEOUT[ \t]+\d+[ \t]*$', 'TIMEOUT 100', header)
    if not count:
        header = 'TIMEOUT 100\n' + header
    kept = ''.join(e for e in entries if e.splitlines()[0].strip() != 'LABEL HULKs')
    return set_default((header + kept).rstrip('\n') + '\n' + clone.rstrip('\n') + '\n', 'HULKs')


def publish(path, content, mode):
    fd, tmp = tempfile.mkstemp(prefix='.' + path.name + '-', dir=path.parent)
    try:
        with os.fdopen(fd, 'wb') as f:
            f.write(content)
            f.flush()
            os.fchmod(fd, mode)
            os.fsync(fd)
        os.replace(tmp, path)
        try:
            directory = os.open(path.parent, os.O_DIRECTORY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
        except OSError as exc:
            raise Refused(f'{path.name} replaced; directory sync failed') from exc
    finally:
        Path(tmp).unlink(missing_ok=True)


def selected_layer(base, boot):
    data = physical_path(base, DATA)
    require(not any(os.path.lexists(data / p) for p in ('upper', 'work')), 'old flat overlay layout')
    path = physical_path(data, 'selected')
    if not path.exists():
        require(not boot.running, 'running overlay has no physical selection')
        return None
    require(path.is_file() and path.stat().st_size <= 65, 'invalid layer selector')
    selected = re.fullmatch(NAME.encode() + b'\n', path.read_bytes())
    require(selected, 'invalid layer selector')
    name = selected[0][:-1].decode('ascii')
    for child in ('upper', 'work'):
        require(physical_path(data, f'layers/{name}/{child}').is_dir(), 'incomplete selected layer')
    return name


def build_layer(base, files):
    data = physical_path(base, DATA)
    data.mkdir(mode=0o700, parents=True, exist_ok=True)
    layers = physical_path(data, 'layers')
    layers.mkdir(mode=0o700, exist_ok=True)
    layer = layers / ('layer-' + secrets.token_hex(8))
    layer.mkdir(mode=0o700)
    upper = layer / 'upper'
    upper.mkdir(mode=0o755)
    (layer / 'work').mkdir(mode=0o700)
    # Only new upper files are seeded. Parent modes supply the modes seen through the overlay.
    for name, (payload, mode) in files.items():
        dest = physical_path(upper, name)
        for parent in reversed(Path(name).parents):
            target = upper / parent
            if not target.exists():
                lower = physical_path(base, parent)
                permissions = stat.S_IMODE(lower.stat().st_mode) if lower.is_dir() else 0o700
                target.mkdir(mode=permissions)
                target.chmod(permissions)
        with dest.open('xb') as f:
            os.fchmod(f.fileno(), mode)
            f.write(payload)
    # syncfs covers the new layout, seeded files and all directory entries before selecting it.
    subprocess.run(['sync', '-f', layer], check=True)
    return layer.name


def prepare_fresh(base, boot, initializer, files):
    selected = selected_layer(base, boot)
    require(not boot.running or boot.running == selected, 'running overlay is not the selected layer')
    conf = physical_path(base, CONF)
    updated = fresh_config(conf.read_text())
    init = physical_path(base, INIT)
    init.parent.mkdir(exist_ok=True)
    name = build_layer(base, files)
    publish(init, initializer, 0o755)
    publish(base / DATA / 'selected', (name + '\n').encode(), 0o600)
    try:
        publish(conf, updated.encode(), stat.S_IMODE(conf.stat().st_mode))
    except (OSError, Refused) as exc:
        raise Refused('new layer selected; extlinux update incomplete; inspect boot status') from exc
    return dict(boot.state('HULKs'), selected_layer=name)


def cleanup(base, boot, request):
    # Read the physical selector and compare both expected identities here, under the boot lock.
    selected = selected_layer(base, boot)
    require(boot.boot_id == request['expected_boot_id'] and boot.running and
            boot.running == selected == request['expected_running_layer'], 'cleanup boot or selection mismatch')
    layers = physical_path(base, DATA + '/layers')
    removed = 0
    for path in layers.iterdir():
        if path.name != selected:
            require(re.fullmatch(NAME, path.name) and not path.is_symlink() and path.is_dir(),
                    'unexpected entry in layers directory')
            shutil.rmtree(path)
            removed += 1
    return dict(selected_layer=selected, removed=removed)


def physical_operation(base, boot, request):
    op = request['op']
    conf = physical_path(base, CONF)
    config = conf.read_text()
    default = DEFAULT.search(config)
    require(default, 'missing extlinux DEFAULT')
    result = boot.state(default[1])
    if op == 'status':
        try:
            result['selected_layer'] = selected_layer(base, boot)
        except (OSError, Refused) as exc:
            result.update(selected_layer=None, selection_error=str(exc) if isinstance(exc, Refused)
                          else 'cannot read physical layer metadata')
    elif op == 'set-default':
        target = request['target']
        require(target in ('primary', 'hulks'), 'invalid boot target')
        if target == 'hulks':
            target = 'HULKs'
            result['selected_layer'] = selected_layer(base, boot)
            init = physical_path(base, INIT)
            require(result['selected_layer'] and os.access(init, os.X_OK) and
                    hashlib.sha256(init.read_bytes()).hexdigest() == request['initializer_sha256'],
                    'canonical HULKs initializer or selected layer not ready')
        # Returning to primary never requires a working HULKs initializer or selector.
        publish(conf, set_default(config, target).encode(), stat.S_IMODE(conf.stat().st_mode))
        result['default'] = target
    elif op == 'cleanup-inactive':
        result.update(cleanup(base, boot, request))
    else:
        raise Refused('unknown boot operation')
    return result


def run(request):
    with physical_boot(write=request['op'] != 'status') as (base, boot):
        return physical_operation(base, boot, request)


def main():
    os.umask(0o022)
    try:
        result = run(json.load(sys.stdin))
    except Refused as exc:
        result = {'error': str(exc)}
    except OSError as exc:
        result = {'error': 'boot filesystem operation failed', 'errno': exc.errno}
    except Exception:
        result = {'error': 'invalid request or failed boot helper operation'}
    print(json.dumps(result))
    return int('error' in result)


if __name__ == '__main__':
    sys.exit(main())
