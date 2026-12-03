"""Exercise the base -> persistent overlay -> fresh overlay lifecycle inside the guest."""

import os
from pathlib import Path
import subprocess

import remote


PROFILE = 'etc/NetworkManager/system-connections/test.nmconnection'
MARKER = Path('/etc/k1-provisioned')


def prepare(label):
    initializer = Path('/usr/lib/hulks/initializer.payload').read_bytes()
    with remote.physical_boot(write=True) as (root, boot):
        result = remote.prepare_fresh(root, boot, initializer, {PROFILE: (label.encode(), 0o600)})
    return result['selected_layer']


def check_physical_layer(running):
    with remote.physical_boot(write=False) as (root, _):
        assert root != Path('/') and str(root) not in Path('/proc/1/mountinfo').read_text()
        fs, vfs, sb = subprocess.check_output(['findmnt', '-nro', 'FSTYPE,VFS-OPTIONS,FS-OPTIONS', '--mountpoint', root]).split()
        assert fs == b'ext4' and b'ro' in vfs.split(b',') and b'rw' in sb.split(b',')
        layers = root / remote.DATA / 'layers'
        assert {p.name for p in layers.iterdir()} == {running}
        assert not (root / PROFILE).exists() and not (root / MARKER.relative_to('/')).exists()
    assert not list(Path('/run').glob('hulks-boot-*'))


def main():
    args = dict(arg.split('=', 1) for arg in Path('/proc/cmdline').read_text().split() if arg.startswith('k1_smoke.'))
    phase = args['k1_smoke.boot'].removeprefix('backend-')
    status = remote.run({'op': 'status'})
    boot_id = status['boot_id']
    profile = Path('/') / PROFILE
    if phase == 'base':
        assert status['mode'] == 'base' and status['default'] == 'primary'
        selected = prepare('first')
        assert not profile.exists()
    else:
        running = selected = args['k1_smoke.expected']
        assert boot_id != args['k1_smoke.previous'] and status['mode'] == 'overlay' and status['default'] == 'HULKs'
        assert status['running_layer'] == status['selected_layer'] == running
        cleanup = {'op': 'cleanup-inactive', 'expected_boot_id': boot_id, 'expected_running_layer': running}
        if phase in ('first', 'fresh'):
            assert not MARKER.exists() and profile.read_text() == phase and profile.stat().st_mode & 0o777 == 0o600
            MARKER.write_text(running)
            if phase == 'fresh':
                assert remote.run(cleanup)['removed'] == 1
                check_physical_layer(running)
        else:
            assert MARKER.read_text() == running
            if phase == 'persist':
                selected = prepare('fresh')
                assert selected != running and profile.read_text() == 'first'
                try:
                    remote.run(cleanup)
                except remote.Refused:
                    pass
                else:
                    raise AssertionError('cleanup accepted before reboot into the fresh layer')
            else:
                assert phase == 'final'
    print('K1_VM_BACKEND', boot_id, selected, flush=True)


if __name__ == '__main__':
    os.umask(0o022)
    main()
