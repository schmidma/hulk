"""Synthetic management configuration tests; no daemon, devices or mounts."""

import importlib.util
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
import uuid

HERE = Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


boot = load('pepsi_boot', HERE.parent / 'boot' / 'remote.py')
b = load('bootstrap', HERE / 'bootstrap.py')


def profile(name, kind, settings, binding='', autoconnect=True):
    rel = b.PROFILES + '/' + name + '.nmconnection'
    raw = (f'[connection]\nid={name}\nuuid={uuid.uuid4()}\ntype={kind}\n'
           f'autoconnect={str(autoconnect).lower()}\n' + (f'interface-name={binding}\n' if binding else '') + settings)
    return b.Profile.parse(rel, raw.encode())


def catalog(profiles):
    return {p.uuid: p for p in profiles}


def put(root, path, raw):
    p = root / path
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_bytes(raw)


class ManagementNetwork(unittest.TestCase):
    def setUp(self):
        b.load_nm()
        self.wired = profile('factory wired', 'ethernet', '\n[ethernet]\nmtu=1400\n[ipv4]\n'
                             'method=manual\naddress=172.16.0.11/25\nnever-default=true\n', b.WIRED)
        self.oem = profile('vendor settings', 'wifi', '''
[802-11-wireless]
ssid=86;59;255;
mode=infrastructure
cloned-mac-address=permanent
[wifi-security]
key-mgmt=wpa-psk
psk=fictional-secret
[ipv4]
method=auto
dhcp-client-id=mac
''')
        self.devices = {iface: SimpleNamespace(connection_valid=lambda c: True,
                                               get_permanent_hw_address=lambda: '00:11:22:33:44:55')
                        for iface in (b.WIFI, b.WIRED)}
        self.devices[b.WIFI].get_dhcp4_config = lambda: SimpleNamespace(get_options=lambda: {'ip_address': '172.16.0.80'})

    def plan(self, lower, current, active, server=None):
        iface = b.WIFI if active.ssid is not None else b.WIRED
        server = server or ('172.16.0.80' if iface == b.WIFI else '192.168.10.102')
        req = dict(ssh_server_ip=server, team_number=24, robot_number=42,
                   team_ssids=['Team_A', 'Team_B'], team_psk='team-secret')
        return b.plan_profiles(catalog(lower), catalog(current), self.devices, iface, active, req)

    def test_wired_seeds_management_not_motor_and_keeps_offline_team_selection(self):
        offline = profile('not the SSID or filename', 'wifi', '[wifi]\nssid=Team_B\nhidden=true\n')
        motor = profile('motor', 'ethernet', '[ethernet]\n', 'enP8p1s0')
        all_profiles = [self.wired, offline, motor, self.oem]
        seeds, address, wifi = self.plan(all_profiles, all_profiles, self.wired)
        self.assertEqual((address, wifi), ('192.168.10.102', True))
        self.assertEqual(set(seeds), {self.wired.path, offline.path, b.PROFILES + '/Team_A.nmconnection'})

        generated = {p: b.Profile.parse(p, raw) for p, (raw, _) in seeds.items()}
        team = generated[offline.path]
        self.assertEqual(team.uuid, offline.uuid)
        self.assertTrue(team.enabled)
        self.assertTrue(team.connection.get_setting_wireless().get_hidden())
        self.assertGreater(team.priority, self.oem.priority)
        self.assertFalse(generated[b.PROFILES + '/Team_A.nmconnection'].enabled)
        ip4 = team.connection.get_setting_ip4_config()
        self.assertEqual((ip4.get_address(0).get_address(), ip4.get_address(0).get_prefix(), ip4.get_gateway()),
                         ('10.0.24.42', 16, None))

        wired = generated[self.wired.path].connection
        ips = wired.get_setting_ip4_config()
        self.assertEqual([(ips.get_address(i).get_address(), ips.get_address(i).get_prefix()) for i in range(ips.get_num_addresses())],
                         [('10.1.24.42', 24), ('192.168.10.102', 24)])
        self.assertEqual((wired.get_uuid(), wired.get_interface_name(), ips.get_gateway()),
                         (self.wired.uuid, b.WIRED, '10.1.24.1'))
        self.assertEqual(wired.get_setting_wired().get_cloned_mac_address(), 'E6:4A:A0:37:19:42')
        self.assertEqual(wired.get_setting_wired().get_mtu(), 1400)

    def test_team_wifi_ingress_uses_explicit_ethernet_binding_and_canonical_address(self):
        team = profile('team', 'wifi', '[wifi]\nssid=Team_A\n[wifi-security]\nkey-mgmt=wpa-psk\npsk=team-secret\n')
        wired = profile('bound by MAC', 'ethernet', '[ethernet]\nmac-address=00:11:22:33:44:55\n')
        motor = profile('motor', 'ethernet', '[ethernet]\nmac-address=11:22:33:44:55:66\n')
        profiles = [wired, motor, team]
        seeds, address, wifi = self.plan(profiles, profiles, team)
        self.assertEqual((address, wifi), ('10.0.24.42', True))
        self.assertIn(wired.path, seeds)
        self.assertNotIn(motor.path, seeds)
        unbound = profile('unbound', 'ethernet', '[ethernet]\n')
        with self.assertRaisesRegex(boot.Refused, 'unique saved management Ethernet binding'):
            self.plan([unbound, motor, team], [unbound, motor, team], team)

    def test_oem_wifi_pins_implicit_dhcp_hostname_and_seeds_only_ingress(self):
        extra = profile('unused OEM', 'wifi', '[wifi]\nssid=unused\n', autoconnect=False)
        lower = [self.wired, self.oem]
        with tempfile.TemporaryDirectory() as tmp:
            base, live = Path(tmp) / 'base', Path(tmp) / 'live'
            put(base, 'etc/hostname', b'FactoryBox.example\n')
            put(live, 'etc/hostname', b'FactoryBox.example\n')
            device = self.devices[b.WIFI]
            pinned = b.prepare_oem(base, live, self.oem, device, '172.16.0.80')
            seeds, address, wifi = self.plan(lower, [*lower, extra], pinned)
            self.assertEqual((address, wifi), ('172.16.0.80', True))
            self.assertEqual(seeds[self.oem.path], (pinned.raw, 0o600))
            self.assertNotIn(extra.path, seeds)
            self.assertFalse(any('lease' in path for path in seeds))
            ip4 = pinned.connection.get_setting_ip4_config()
            self.assertEqual((ip4.get_method(), ip4.get_dhcp_client_id(), ip4.get_dhcp_hostname()),
                             ('auto', 'mac', 'FactoryBox'))
            self.assertEqual((pinned.uuid, pinned.ssid), (self.oem.uuid, b'V;\xff'))

            put(live, 'etc/hostname', b'TeamRobot\n')
            again = b.prepare_oem(base, live, pinned, device, '172.16.0.80')
            self.assertEqual(again.raw, pinned.raw)
            files, _, _ = self.plan([self.wired, pinned], [self.wired, pinned], again)
            self.assertNotIn(pinned.path, files)

    def test_oem_wifi_cannot_use_an_agent_owned_secret(self):
        agent = b.Profile.parse(self.oem.path, self.oem.raw.replace(b'psk=fictional-secret', b'psk-flags=1'))
        with self.assertRaisesRegex(boot.Refused, 'self-contained system WPA-PSK'):
            b.prepare_oem(None, None, agent, self.devices[b.WIFI], '172.16.0.80')

    def test_generated_team_filename_cannot_replace_an_unrelated_profile(self):
        unrelated = profile('Team_A', 'wifi', '[wifi]\nssid=OEM\n', autoconnect=False)
        profiles = [self.wired, unrelated]
        with self.assertRaisesRegex(boot.Refused, 'filename collision'):
            self.plan(profiles, profiles, self.wired)

    def test_cold_radio_corrects_only_applicable_base_state(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            target = 'var/lib/systemd/rfkill/pci-example:wlan'
            put(base, b.NM_STATE, b'[main]\nWirelessEnabled=false\nWWANEnabled=false\n')
            put(base, target, b'1\n')
            (base / target).chmod(0o600)
            put(base, 'var/lib/systemd/rfkill/other:wlan', b'1\n')
            self.assertEqual(b.radio_overrides(base, False, None), {})
            files = b.radio_overrides(base, True, 'pci-example:wlan')
            self.assertEqual(set(files), {b.NM_STATE, target})
            self.assertEqual(files[target], (b'0\n', 0o600))
            self.assertIn(b'WirelessEnabled=true', files[b.NM_STATE][0])
            self.assertIn(b'WWANEnabled=false', files[b.NM_STATE][0])
            self.assertEqual((base / target).read_bytes(), b'1\n')


if __name__ == '__main__':
    unittest.main()
