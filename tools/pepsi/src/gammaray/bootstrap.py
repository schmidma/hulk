"""Seed management configuration into a fresh K1 upper; never activate it live.

The operator needs a supported stock base, usable primary/base credentials,
unchanged stock SSH and stable reachability at the expected reconnect address.
Nothing here proves access after selection or copies authentication files.
"""

from dataclasses import dataclass
import ipaddress
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import uuid

import pepsi_boot as boot
from pepsi_boot import Refused, require

WIRED = 'enP9p1s0'
WIFI = 'wlP1p1s0'
PROFILES = 'etc/NetworkManager/system-connections'
NM_STATE = 'var/lib/NetworkManager/NetworkManager.state'
SUDOERS = 'etc/sudoers.d/hulks-booster'


def load_nm():
    # Use Jammy's libnm keyfile semantics, including non-text SSIDs.
    global GLib, NM
    try:
        import gi
        gi.require_version('NM', '1.0')
        from gi.repository import GLib, NM
    except (ImportError, ValueError):
        raise Refused('bootstrap requires Ubuntu packages python3-gi and gir1.2-nm-1.0') from None
    require(NM.utils_version() >= (1 << 16 | 36 << 8), 'bootstrap requires libnm 1.36 or newer')


def keyfile(raw):
    key = GLib.KeyFile.new()
    key.load_from_bytes(GLib.Bytes.new(raw), GLib.KeyFileFlags.KEEP_COMMENTS)
    return key


@dataclass(repr=False)
class Profile:
    path: str
    raw: bytes
    connection: object

    @classmethod
    def parse(cls, path, raw):
        key = keyfile(raw)
        require(key.has_group('connection') and 'uuid' in key.get_keys('connection')[0] and
                key.get_string('connection', 'uuid'), 'profile requires explicit UUID')
        c = NM.keyfile_read(key, '/' + PROFILES, 0, None, None)
        if not c.get_id():  # Mirror the NM keyfile plugin's filename fallback.
            c.get_setting_connection().props.id = Path(path).name.removesuffix('.nmconnection')
        require(c.normalize()[0] and c.verify(), 'invalid saved profile')
        return cls(path, raw, c)

    @property
    def uuid(self):
        return self.connection.get_uuid()

    @property
    def ssid(self):
        wifi = self.connection.get_setting_wireless()
        return wifi.get_ssid().get_data() if wifi else None

    @property
    def enabled(self):
        return self.connection.get_setting_connection().get_autoconnect()

    @property
    def priority(self):
        return self.connection.get_setting_connection().get_autoconnect_priority()

    def matches(self, iface, device):
        connection = self.connection
        kind = '802-3-ethernet' if iface == WIRED else '802-11-wireless'
        if (not device or connection.get_connection_type() != kind or
                connection.get_interface_name() not in (None, iface)):
            return False
        setting = connection.get_setting_wired() if iface == WIRED else connection.get_setting_wireless()
        if not setting:
            return False
        bound = setting.get_mac_address()
        if bound:
            permanent = device.get_permanent_hw_address()
            require(permanent, 'cannot check permanent management NIC MAC binding')
            if permanent.lower() != bound.lower():
                return False
        return device.connection_valid(connection)


def catalog(root):
    directory = boot.physical_path(root, PROFILES)
    profiles = {}
    if directory.exists():
        for entry in directory.iterdir():
            if entry.name.startswith('.') or entry.name.endswith('~'):
                continue
            path = f'{PROFILES}/{entry.name}'
            source = boot.physical_path(root, path)
            st = source.stat()
            require(stat.S_ISREG(st.st_mode) and st.st_uid == os.geteuid() and stat.S_IMODE(st.st_mode) == 0o600,
                    'expected root-owned mode-0600 NetworkManager keyfile')
            p = Profile.parse(path, source.read_bytes())
            require(p.uuid not in profiles, 'duplicate saved connection UUID')
            profiles[p.uuid] = p
    return profiles


def command(*args):
    proc = subprocess.run(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, timeout=10, check=False,
                          env={'PATH': '/usr/sbin:/usr/bin:/sbin:/bin', 'LC_ALL': 'C'})
    require(proc.returncode == 0, 'cannot inspect management device')
    return proc.stdout


def ingress(server_ip):
    addresses = json.loads(command('ip', '-j', '-4', 'address'))
    interfaces = [d['ifname'] for d in addresses if any(a.get('local') == server_ip for a in d['addr_info'])]
    require(len(interfaces) == 1 and interfaces[0] in (WIRED, WIFI), 'SSH endpoint is not unique on a management NIC')
    return interfaces[0]


def active_profile(device, iface, current, server_ip):
    require(device and device.get_state() == NM.DeviceState.ACTIVATED, 'management device is not active')
    active = device.get_active_connection()
    saved = active.get_connection() if active else None
    profile = current.get(saved.get_uuid()) if saved else None
    require(profile and saved.get_filename() == '/' + profile.path and profile.matches(iface, device),
            'active management profile is not a matching persistent keyfile')
    ips = device.get_ip4_config()
    require(ips and any(a.get_address() == server_ip for a in ips.get_addresses()), 'SSH address not managed by NM')
    if iface == WIFI:
        ap = device.get_active_access_point()
        require(ap and ap.get_ssid() and ap.get_ssid().get_data() == profile.ssid, 'active Wi-Fi SSID differs from saved profile')
    return profile


def wired_bytes(profile, team, robot):
    key = keyfile(profile.raw)
    eth = '802-3-ethernet' if key.has_group('802-3-ethernet') else 'ethernet'
    key.set_string('connection', 'interface-name', WIRED)
    key.set_boolean('connection', 'autoconnect', True)
    key.set_string(eth, 'cloned-mac-address', f'E6:4A:A0:37:19:{robot:02d}')
    if key.has_group('ipv4'):
        for name in key.get_keys('ipv4')[0]:
            if re.fullmatch(r'address(?:es)?[0-9]*(?:_options)?', name):
                key.remove_key('ipv4', name)
    key.set_string('ipv4', 'method', 'manual')
    key.set_string('ipv4', 'address1', f'10.1.{team}.{robot}/24')
    key.set_string('ipv4', 'address2', '192.168.10.102/24')
    key.set_boolean('ipv4', 'never-default', False)
    key.set_string('ipv4', 'gateway', f'10.1.{team}.1')
    return key.to_data()[0].encode()


def team_bytes(ssid, identity, team, robot, enabled, priority, psk, hidden):
    return (f'[connection]\nid={ssid}\nuuid={identity}\ntype=wifi\ninterface-name={WIFI}\n'
            f'autoconnect={str(enabled).lower()}\nautoconnect-priority={priority}\n\n[wifi]\nmode=infrastructure\npowersave=2\nssid={ssid}\nhidden={str(hidden).lower()}\n'
            f'\n[wifi-security]\nauth-alg=open\nkey-mgmt=wpa-psk\npsk={psk}\n\n[ipv4]\n'
            f'method=manual\naddress1=10.0.{team}.{robot}/16\n\n[ipv6]\nmethod=disabled\n').encode()


def saved_psk(profile):
    security = profile.connection.get_setting_wireless_security()
    require(security and security.get_key_mgmt() == 'wpa-psk' and security.get_psk() and
            not security.get_psk_flags() and profile.connection.verify_secrets(),
            'Wi-Fi requires a self-contained system WPA-PSK profile')
    return security.get_psk()


def plan_profiles(base, current, devices, iface, active, req):
    server, teams = req['ssh_server_ip'], req['team_ssids']
    t, r = req['team_number'], req['robot_number']
    files = {}
    future = {p.path: p for p in base.values()}
    assigned = set()

    def seed(profile, device):
        old = future.get(profile.path)
        require(profile.path not in assigned and (not old or old.uuid == profile.uuid and
                old.ssid == profile.ssid and old.matches(device, devices[device])), 'profile filename collision in fresh layer')
        assigned.add(profile.path)
        future[profile.path] = profile
        if not old or profile.raw != old.raw:
            files[profile.path] = (profile.raw, 0o600)

    if iface == WIRED:
        wired = active
    else:
        candidates = [p for p in current.values() if p.matches(WIRED, devices[WIRED]) and
                      (p.connection.get_interface_name() == WIRED or p.connection.get_setting_wired().get_mac_address())]
        require(len(candidates) == 1, 'cannot identify unique saved management Ethernet binding')
        wired = candidates[0]
    wired = Profile.parse(wired.path, wired_bytes(wired, t, r))
    ips = wired.connection.get_setting_ip4_config()
    require([(ips.get_address(i).get_address(), ips.get_address(i).get_prefix()) for i in range(ips.get_num_addresses())]
            == [(f'10.1.{t}.{r}', 24), ('192.168.10.102', 24)] and ips.get_gateway() == f'10.1.{t}.1',
            'could not set management Ethernet addresses and gateway')
    seed(wired, WIRED)

    # Classify by SSID bytes, never by display name or filename. For wired ingress,
    # keep the team's saved selection even when its AP isn't in range.
    known = {name.encode() for name in teams}
    wifi = devices[WIFI]
    if iface == WIFI:
        enabled = {active.ssid} & known
        if enabled:
            require(saved_psk(active) == req['team_psk'], 'active team Wi-Fi does not use the team WPA-PSK')
    else:
        enabled = {p.ssid for p in current.values() if p.ssid in known and p.enabled and p.matches(WIFI, wifi)}
        require(len(enabled) <= 1, 'multiple enabled team Wi-Fi profiles')
    oem_wifi = iface == WIFI and not enabled
    # Keep factory Wi-Fi eligible, but prefer the selected team profile without a last-used tie-break.
    competitors = [p.priority for p in base.values() if p.ssid not in known and p.enabled and p.matches(WIFI, wifi)]
    priority = max(0, max(competitors, default=-1) + 1) if enabled else 0
    require(priority <= NM.SettingConnection.find_property('autoconnect-priority').maximum,
            'cannot prefer selected team Wi-Fi over inherited maximum autoconnect priority')
    for name in teams:
        ssid = name.encode()
        existing = {(p.path, p.uuid): p for source in (base, current) for p in source.values()
                    if p.ssid == ssid and p.matches(WIFI, wifi)}
        require(len(existing) <= 1, 'ambiguous saved team SSID')
        if existing:
            (path, identity), previous = next(iter(existing.items()))
            hidden = previous.connection.get_setting_wireless().get_hidden()
        else:
            path, identity, hidden = f'{PROFILES}/{name}.nmconnection', str(uuid.uuid4()), False
        selected = ssid in enabled
        raw = team_bytes(name, identity, t, r, selected, priority if selected else 0, req['team_psk'], hidden)
        seed(Profile.parse(path, raw), WIFI)
    if oem_wifi:
        seed(active, WIFI)

    require(len({p.uuid for p in future.values()}) == len(future), 'duplicate UUID in fresh layer')
    for p in future.values():
        require(p.uuid == wired.uuid or not p.enabled or not p.matches(WIRED, devices[WIRED]),
                'competing inherited management Ethernet profile')
        if oem_wifi and p.uuid != active.uuid and p.matches(WIFI, wifi):
            require(p.ssid != active.ssid, 'ambiguous inherited OEM SSID')
            require(not p.enabled or p.priority < active.priority, 'competing inherited OEM Wi-Fi profile')
        require(p.connection.get_id() not in teams or p.path in assigned and p.ssid == p.connection.get_id().encode(),
                'team display ID collision')

    if iface == WIRED:
        reconnect = server if server == '192.168.10.102' else f'10.1.{t}.{r}'
    else:
        reconnect = server if oem_wifi else f'10.0.{t}.{r}'
    return files, reconnect, bool(oem_wifi or enabled)


def implicit_dhcp_hostname(ip4, live):
    if (ip4.get_method() != 'auto' or not ip4.get_dhcp_send_hostname() or
            ip4.get_dhcp_hostname() or ip4.get_dhcp_fqdn()):
        return None
    # Jammy's internal DHCPv4 client uses the first label of the static hostname
    # for option 12. Keep that identity when runtime provisioning renames the upper.
    hostname = boot.physical_path(live, 'etc/hostname')
    require(hostname.is_file(), 'OEM Wi-Fi needs a persistent hostname or an explicit DHCP hostname')
    name = hostname.read_text(encoding='ascii').removesuffix('\n')
    label = r'[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?'
    require(len(name) <= 64 and re.fullmatch(rf'{label}(?:\.{label})*', name) and
            name.split('.')[0].lower() not in {'localhost', 'localhost4', 'localhost6'},
            'OEM Wi-Fi needs a persistent hostname or an explicit DHCP hostname')
    return name.split('.')[0]


def prepare_oem(base, live, profile, device, server):
    saved_psk(profile)
    key = keyfile(profile.raw)
    groups = set(key.get_groups()[0])
    c = profile.connection.get_setting_connection()
    wifi = profile.connection.get_setting_wireless()
    require(wifi.get_mode() in (None, 'infrastructure') and not c.get_num_permissions() and
            not c.get_master() and not c.get_num_secondaries() and not c.get_stable_id() and
            groups <= {'connection', 'ipv4', 'ipv6', 'proxy', 'wifi', '802-11-wireless',
                       'wifi-security', '802-11-wireless-security'}, 'dependent OEM Wi-Fi profile')
    ip4 = profile.connection.get_setting_ip4_config()
    mac = wifi.get_cloned_mac_address()
    require(mac != 'random' and wifi.get_mac_address_randomization() != NM.SettingMacRandomization.ALWAYS and
            not wifi.get_generate_mac_address_mask(), 'unsupported dynamic WLAN MAC identity')
    if mac in (None, 'preserve'):
        require(device.get_hw_address() == device.get_permanent_hw_address() and device.get_permanent_hw_address(),
                'preserved WLAN MAC differs from permanent identity')
    client_id = ip4.get_dhcp_client_id() if ip4.get_method() == 'auto' else None
    if mac == 'stable' or client_id in ('stable', 'duid'):
        # These identities depend on base-owned data; do not copy it into the upper.
        for name in ('etc/machine-id', 'var/lib/NetworkManager/secret_key'):
            lower = boot.physical_path(base, name)
            current = boot.physical_path(live, name)
            require(lower.is_file() and current.is_file() and lower.read_bytes() == current.read_bytes(),
                    'OEM Wi-Fi requires inherited machine identity')
    hostname = None
    if ip4.get_method() == 'auto':
        require(client_id != 'ipv6-duid', 'unsupported DHCPv6-dependent IPv4 client identity')
        lease = device.get_dhcp4_config()
        require(lease and lease.get_options().get('ip_address') == server, 'OEM SSH address is not the active DHCP lease')
        hostname = implicit_dhcp_hostname(ip4, live)
    else:
        require(ip4.get_method() == 'manual' and any(ip4.get_address(i).get_address() == server
                for i in range(ip4.get_num_addresses())), 'OEM SSH address is not in the saved static settings')
    if profile.enabled and hostname is None:
        return profile
    key.set_boolean('connection', 'autoconnect', True)
    if hostname is not None:
        key.set_string('ipv4', 'dhcp-hostname', hostname)
    return Profile.parse(profile.path, key.to_data()[0].encode())


def radio_overrides(base, wifi_needed, rfkill_name):
    files = {}
    state = boot.physical_path(base, NM_STATE)
    if state.exists():
        require(state.is_file(), 'invalid NetworkManager state file')
        k = keyfile(state.read_bytes())
        keys = k.get_keys('main')[0] if k.has_group('main') else []
        fields = ['NetworkingEnabled'] + (['WirelessEnabled'] if wifi_needed else [])
        disabled = [field for field in fields if field in keys and not k.get_boolean('main', field)]
        if disabled:
            for field in disabled:
                k.set_boolean('main', field, True)
            files[NM_STATE] = (k.to_data()[0].encode(), stat.S_IMODE(state.stat().st_mode))
    if wifi_needed and rfkill_name is not None:
        path = 'var/lib/systemd/rfkill/' + rfkill_name
        saved = boot.physical_path(base, path)
        # systemd-rfkill saves (rather than clears) an unknown initial block.
        if not saved.exists():
            files[path] = (b'0\n', 0o600)
        else:
            require(saved.is_file(), 'invalid WLAN rfkill state file')
            value = saved.read_bytes().strip()
            require(value in (b'0', b'1'), 'invalid WLAN rfkill state')
            if value == b'1':
                files[path] = (b'0\n', stat.S_IMODE(saved.stat().st_mode))
    return files


def wlan_switch(nm):
    require(nm.wireless_hardware_get_enabled() and nm.get_device_by_iface(WIFI), 'WLAN unavailable or hard-blocked')
    wlan = [p for p in Path('/sys/class/rfkill').glob('rfkill*') if (p / 'type').read_bytes().strip() == b'wlan']
    require(len(wlan) <= 1, 'ambiguous WLAN rfkill devices')
    if not wlan:
        return None
    require((wlan[0] / 'hard').read_bytes().strip() == b'0', 'WLAN is hard-blocked')
    props = command('udevadm', 'info', '--wait-for-initialization=5', '--query=property', '--path', str(wlan[0])).splitlines()
    ids = [line.partition(b'=')[2] for line in props if line.startswith(b'ID_PATH=')]
    require(len(ids) <= 1 and (not ids or re.fullmatch(rb'[A-Za-z0-9_.:+-]+', ids[0])), 'unsupported WLAN rfkill path')
    return ids[0].decode() + ':wlan' if ids else 'wlan'


def network_plan(base, live, req):
    nm = NM.Client.new(None)
    require(nm.get_nm_running(), 'NetworkManager is not running')
    devices = {iface: nm.get_device_by_iface(iface) for iface in (WIRED, WIFI)}
    server = req['ssh_server_ip']
    iface = ingress(server)
    current = catalog(live)
    active = active_profile(devices[iface], iface, current, server)
    if iface == WIFI and active.ssid not in {s.encode() for s in req['team_ssids']}:
        active = prepare_oem(base, live, active, devices[WIFI], server)
    files, reconnect, wifi_needed = plan_profiles(catalog(base), current, devices, iface, active, req)
    files.update(radio_overrides(base, wifi_needed, wlan_switch(nm) if wifi_needed else None))
    return files, reconnect


def validate(req):
    fields = {'expected_boot_id', 'initializer', 'expected_serial', 'ssh_server_ip', 'team_number', 'robot_number',
              'team_ssids', 'team_psk'}
    require(type(req) is dict and req.keys() == fields, 'invalid bootstrap request fields')
    require(type(req['expected_boot_id']) is str and str(uuid.UUID(req['expected_boot_id'])) == req['expected_boot_id'],
            'invalid expected boot ID')
    init = req['initializer']
    require(type(init) is str and init.startswith('#!/bin/busybox sh\n') and init.endswith('\n') and
            '\0' not in init and len(init.encode()) <= 64 * 1024, 'invalid initializer payload')
    server = req['ssh_server_ip']
    require(type(server) is str and str(ipaddress.IPv4Address(server)) == server, 'expected SSH IPv4')
    require(type(req['expected_serial']) is str and re.fullmatch(r'[0-9]{1,32}', req['expected_serial']) and
            type(req['team_number']) is int and 0 <= req['team_number'] <= 255 and
            type(req['robot_number']) is int and 1 < req['robot_number'] <= 99, 'invalid robot identity')
    ssids = req['team_ssids']
    require(type(ssids) is list and 0 < len(ssids) <= 32 and all(type(s) is str and re.fullmatch(r'[A-Za-z0-9_-]{1,32}', s)
            for s in ssids) and len(ssids) == len(set(ssids)), 'invalid team SSIDs')
    require(type(req['team_psk']) is str and re.fullmatch(r'[!-~]{8,63}', req['team_psk']) and
            '\\' not in req['team_psk'], 'unsupported team PSK encoding')


def run(req):
    validate(req)
    load_nm()
    with boot.physical_boot(write=True) as (base, source):
        require(source.boot_id == req['expected_boot_id'], 'unexpected running boot identity')
        serial = Path('/sys/firmware/devicetree/base/serial-number').read_bytes().rstrip(b'\x00\n')
        require(serial == req['expected_serial'].encode(), 'robot serial mismatch')
        release = boot.physical_path(base, 'etc/nv_tegra_release')
        require(release.is_file() and re.match(rb'# R36 [^\n]*REVISION: 4\.3,', release.read_bytes()),
                'physical base requires L4T 36.4.3')
        require(not boot.physical_path(base, 'home/booster/hulk/bin/hulk_ros_z').exists(),
                'HULK application present in physical base')
        seeds, reconnect = network_plan(base, Path('/'), req)
        seeds[SUDOERS] = (b'booster ALL=(ALL) NOPASSWD: ALL\n', 0o440)
        result = boot.prepare_fresh(base, source, req['initializer'].encode(), seeds)
        return dict(result, reconnect_ipv4=reconnect)


def main():
    os.umask(0o022)
    # Native parsers can log private input. Only public JSON leaves this helper.
    with open(os.devnull, 'wb') as sink:
        os.dup2(sink.fileno(), 2)
    try:
        result = run(json.load(sys.stdin.buffer))
    except Refused as exc:
        result = {'error': str(exc)}
    except Exception:
        result = {'error': 'unreadable or unsupported K1 bootstrap configuration'}
    print(json.dumps(result, separators=(',', ':')))
    return int('error' in result)


if __name__ == '__main__':
    sys.exit(main())
