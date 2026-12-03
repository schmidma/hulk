"""Offline boot metadata tests. The KVM smoke test covers real mount and reboot behavior."""

import hashlib
import os
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path
from unittest.mock import patch

import remote as boot

PRIMARY = ('LABEL primary\n  MENU LABEL primary kernel\n  LINUX /boot/Image\n'
           '  INITRD /boot/initrd\n  FDT /boot/board.dtb\n  APPEND ${cbootargs} rw\n')
CONFIG = '# vendor header\nDEFAULT primary\nTIMEOUT 30\n' + PRIMARY + 'LABEL rescue\n  LOCALBOOT 0\n'
BASE = boot.Boot('original-boot', '179:2', None, True)
INIT = b'#!/bin/busybox sh\n# fixture only\n'
PROFILE = 'etc/NetworkManager/system-connections/example.nmconnection'


class RunningRoot(unittest.TestCase):
    def test_detects_running_layer_and_not_just_any_overlay(self):
        data = '/' + boot.DATA
        options = f'rw,lowerdir={data}/staging/lower,upperdir={data}/layers/new/upper,workdir={data}/layers/new/work'
        for vfs, fs_options, writable in [('rw', options, True), ('ro', options, False),
                                          ('rw', options.replace('rw,', 'ro,'), False)]:
            with patch.object(boot, 'findmnt', return_value=['overlay', '/', vfs, fs_options]):
                self.assertEqual(boot.running_root(), ('new', writable))
        for invalid in [options.replace('layers/new/', ''), options.replace('new/work', 'old/work')]:
            with patch.object(boot, 'findmnt', return_value=['overlay', '/', 'rw', invalid]), self.assertRaises(boot.Refused):
                boot.running_root()
        with patch.object(boot, 'findmnt', return_value=['ext4', '/', 'rw', 'rw']):
            self.assertEqual(boot.running_root(), (None, True))


class PhysicalBoot(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.conf = self.base / boot.CONF
        self.conf.parent.mkdir(parents=True)
        self.conf.write_text(CONFIG)
        self.conf.chmod(0o640)
        (self.base / 'usr/lib').mkdir(parents=True)
        (self.base / PROFILE).parent.mkdir(parents=True, mode=0o700)
        self.data = self.base / boot.DATA
        self.layers = self.data / 'layers'

    def prepare(self, source=BASE):
        return boot.prepare_fresh(self.base, source, INIT, {PROFILE: (b'secret', 0o600)})['selected_layer']

    def operation(self, op, source=BASE, **fields):
        return boot.physical_operation(self.base, source, {'op': op, **fields})

    def test_publication_preserves_physical_boot_stanzas_and_seeds_only_the_upper(self):
        name = self.prepare()
        config = self.conf.read_text()
        self.assertIn(PRIMARY, config)
        self.assertIn('LABEL rescue\n  LOCALBOOT 0\n', config)
        self.assertIn('DEFAULT HULKs\nTIMEOUT 100\n', config)
        self.assertIn(PRIMARY.replace('LABEL primary\n', 'LABEL HULKs\n').replace('LABEL primary kernel', 'LABEL HULKs')
                      .replace('${cbootargs} rw', '${cbootargs} rw init=/' + boot.INIT), config)
        self.assertEqual(boot.fresh_config(config), config)
        self.assertEqual((self.base / boot.INIT).read_bytes(), INIT)
        self.assertEqual(self.conf.stat().st_mode & 0o777, 0o640)
        self.assertEqual((self.data / 'selected').read_text(), name + '\n')
        self.assertTrue((self.layers / name / 'work').is_dir())
        seed = self.layers / name / 'upper' / PROFILE
        self.assertEqual(seed.read_bytes(), b'secret')
        self.assertEqual(seed.stat().st_mode & 0o777, 0o600)
        self.assertFalse((self.base / PROFILE).exists())
        self.operation('set-default', target='primary')
        self.assertEqual(self.conf.read_text(), config.replace('DEFAULT HULKs', 'DEFAULT primary'))
        self.operation('set-default', target='hulks', initializer_sha256=hashlib.sha256(INIT).hexdigest())
        self.assertEqual(self.conf.read_text(), config)

    def test_invalid_selector_does_not_prevent_primary_recovery(self):
        name = self.prepare()
        (self.data / 'selected').write_text('../outside\n')
        status = self.operation('status')
        self.assertIsNone(status['selected_layer'])
        self.assertIn('selector', status['selection_error'])
        self.assertEqual(self.operation('set-default', target='primary')['default'], 'primary')
        self.assertEqual((self.data / 'selected').read_text(), '../outside\n')
        self.assertTrue((self.layers / name).is_dir())

    def test_only_the_expected_new_boot_can_remove_its_predecessor(self):
        first = self.prepare()
        old = replace(BASE, boot_id='first-overlay', running=first)
        fresh = self.prepare(old)
        new = replace(BASE, boot_id='fresh-overlay', running=fresh)
        with self.assertRaises(boot.Refused):
            self.prepare(old)
        def cleanup(source, expected_id, expected_layer):
            return self.operation('cleanup-inactive', source, expected_boot_id=expected_id,
                                  expected_running_layer=expected_layer)
        for source, expected_id, expected_layer in ((old, old.boot_id, first), (new, old.boot_id, fresh),
                                                    (new, new.boot_id, first), (BASE, BASE.boot_id, fresh)):
            with self.assertRaises(boot.Refused):
                cleanup(source, expected_id, expected_layer)
        self.assertEqual(set(os.listdir(self.layers)), {first, fresh})
        (self.layers / first / 'upper/link').symlink_to(self.conf)
        self.assertEqual(cleanup(new, new.boot_id, fresh)['removed'], 1)
        self.assertEqual(os.listdir(self.layers), [fresh])
        self.assertTrue(self.conf.is_file())

    def test_extlinux_failure_after_selection_reports_partial_publication(self):
        replace_file = os.replace
        def fail_extlinux(source, dest):
            if dest == self.conf:
                raise OSError('fixture write failure')
            replace_file(source, dest)
        with patch.object(os, 'replace', fail_extlinux), self.assertRaisesRegex(boot.Refused, 'new layer selected'):
            self.prepare()
        selected = self.operation('status')['selected_layer']
        self.assertEqual((self.layers / selected / 'upper' / PROFILE).read_bytes(), b'secret')
        self.assertEqual(self.conf.read_text(), CONFIG)

    def test_never_builds_through_a_symlink_in_the_physical_layout(self):
        elsewhere = self.base / 'elsewhere'
        elsewhere.mkdir()
        self.data.parent.mkdir(parents=True)
        self.data.symlink_to(elsewhere)
        with self.assertRaises(boot.Refused):
            self.prepare()
        self.assertFalse(list(elsewhere.iterdir()))
        self.assertEqual(self.conf.read_text(), CONFIG)


if __name__ == '__main__':
    unittest.main()
