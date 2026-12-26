"""NetworkManager, iwd and Bluetooth state shared by both settings surfaces."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time

WIFI_TYPES = ("802-11-wireless", "wifi")
NM_LIST = ["nmcli", "-t", "-f", "IN-USE,SSID,SIGNAL,SECURITY,DEVICE",
           "device", "wifi", "list", "--rescan"]


def strip_ansi(text):
    return re.sub(r"\x1b\[[0-9;]*[a-zA-Z]", "", text or "")


def run_cmd(argv, timeout=5):
    try:
        res = subprocess.run(argv, capture_output=True, text=True, errors="replace",
                             env=dict(os.environ, LC_ALL="C.UTF-8", NO_COLOR="1"),
                             stdin=subprocess.DEVNULL, timeout=timeout, check=False)
        return res.returncode, strip_ansi(res.stdout), strip_ansi(res.stderr)
    except subprocess.TimeoutExpired:
        # A TimeoutExpired message would include the passphrase in argv.
        return -1, "", f"{argv[0]} timed out"
    except OSError as err:
        return -1, "", str(err)


def split_nmcli_terse(line):
    """Splits a `nmcli -t` line on unescaped `:`, unescaping `\\:` and `\\\\`."""
    fields, buf, escaped = [], [], False
    for ch in line:
        if escaped:
            buf.append(ch)
            escaped = False
        elif ch == "\\":
            escaped = True
        elif ch == ":":
            fields.append("".join(buf))
            buf.clear()
        else:
            buf.append(ch)
    if escaped:
        buf.append("\\")
    fields.append("".join(buf))
    return fields


def signal_bars(signal):
    try:
        val = max(0, min(100, int(signal)))
    except (TypeError, ValueError):
        return 0
    if val >= 75:
        return 4
    if val >= 50:
        return 3
    if val >= 25:
        return 2
    return 1 if val > 0 else 0


def signal_glyph(bars):
    levels = ("▂   ", "▂▄  ", "▂▄▆ ", "▂▄▆█")
    return levels[max(0, min(4, int(bars))) - 1] if bars > 0 else "·   "


def parse_wifi_radio(text):
    token = (text or "").strip().splitlines()
    if not token:
        return None
    first = strip_ansi(token[0]).split(":")[-1].strip().lower()
    if first == "enabled":
        return True
    if first == "disabled":
        return False
    return None


def parse_wifi_list(text):
    """Parses `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY,DEVICE device wifi list`."""
    by_ssid = {}
    for raw in (text or "").splitlines():
        if not raw.strip():
            continue
        parts = split_nmcli_terse(raw)
        if len(parts) < 4:
            continue
        in_use = parts[0].strip() == "*"
        ssid = parts[1]
        if not ssid:
            continue
        try:
            sig = max(0, min(100, int(parts[2].strip())))
        except ValueError:
            sig = 0
        security = parts[3].strip()
        device = parts[4].strip() if len(parts) > 4 else ""
        secured = bool(security and security != "--")
        entry = {
            "ssid": ssid,
            "signal": sig,
            "bars": signal_bars(sig),
            "security": security if secured else "Open",
            "secured": secured,
            "in_use": in_use,
            "device": device,
        }
        prev = by_ssid.get(ssid)
        if prev is None or (in_use and not prev["in_use"]) or (
                in_use == prev["in_use"] and sig > prev["signal"]):
            by_ssid[ssid] = entry
    return sorted(by_ssid.values(), key=lambda e: (not e["in_use"], -e["signal"], e["ssid"].casefold()))


def parse_active_connections(text, ap_profiles=None):
    """Parses `nmcli -t -f NAME,TYPE,DEVICE connection show --active`."""
    ap_map = dict(ap_profiles or {})
    info = {
        "wifi_ssid": None,
        "wifi_conn": None,
        "wifi_dev": None,
        "ethernet": None,
        "hotspot_active": False,
        "hotspot_conn": None,
        "hotspot_ssid": None,
    }
    for raw in (text or "").splitlines():
        if not raw.strip():
            continue
        parts = split_nmcli_terse(raw)
        if len(parts) < 3:
            continue
        name, ctype, dev = parts[0].strip(), parts[1].strip(), parts[2].strip()
        if ctype == "802-3-ethernet" and not info["ethernet"]:
            info["ethernet"] = name
        elif ctype in WIFI_TYPES:
            is_ap = name in ap_map
            if is_ap:
                info["hotspot_active"] = True
                info["hotspot_conn"] = name
                info["hotspot_ssid"] = ap_map.get(name) or name
            elif not info["wifi_conn"]:
                info["wifi_conn"] = name
                info["wifi_dev"] = dev
    return info


def wifi_connect_argv(ssid, password=None, saved_profile=None, *, iwd_device=None):
    if iwd_device:
        auth = ["--passphrase", password] if password else []
        return ["iwctl", *auth, "station", iwd_device, "connect", ssid]
    if saved_profile and not password:
        return ["nmcli", "connection", "up", "id", saved_profile]
    argv = ["nmcli", "device", "wifi", "connect", ssid]
    if password:
        argv.extend(["password", password])
    return argv


def parse_bt_show(text):
    raw = text or ""
    if not raw.strip() or "No default controller available" in raw:
        return {"available": False, "powered": False, "discovering": False}
    powered = False
    discovering = False
    found_controller = False
    for line in raw.splitlines():
        s = line.strip()
        if s.startswith("Controller "):
            found_controller = True
        elif s.startswith("Powered:"):
            powered = s.split(":", 1)[1].strip().lower() == "yes"
            found_controller = True
        elif s.startswith("Discovering:"):
            discovering = s.split(":", 1)[1].strip().lower() == "yes"
    return {"available": found_controller, "powered": powered, "discovering": discovering}


BT_ADDRESS = re.compile(r"(?:[0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}")


def parse_bt_devices(text):
    devices = []
    seen = set()
    for line in (text or "").splitlines():
        s = line.strip()
        if not s.startswith("Device "):
            continue
        parts = s.split(None, 2)
        if len(parts) < 2:
            continue
        mac = parts[1].strip()
        if not BT_ADDRESS.fullmatch(mac) or mac in seen:
            continue
        seen.add(mac)
        name = parts[2].strip() if len(parts) > 2 and parts[2].strip() else mac
        devices.append((mac, name))
    return devices


def parse_bt_info(text):
    info = {"connected": False, "paired": False, "trusted": False, "name": ""}
    for line in (text or "").splitlines():
        s = line.strip()
        if s.startswith("Connected:"):
            info["connected"] = s.split(":", 1)[1].strip().lower() == "yes"
        elif re.fullmatch(r"Icon: [a-z0-9-]+", s):
            info["icon"] = s.split()[1]
        elif s.startswith("Paired:"):
            info["paired"] = s.split(":", 1)[1].strip().lower() == "yes"
        elif s.startswith("Trusted:"):
            info["trusted"] = s.split(":", 1)[1].strip().lower() == "yes"
        elif s.startswith("Alias:") and s.split(":", 1)[1].strip():
            info["name"] = s.split(":", 1)[1].strip()
        elif s.startswith("Name:") and not info["name"]:
            info["name"] = s.split(":", 1)[1].strip()
    return info


def empty_snapshot():
    return dict(nm_available=False, wifi_backend=None, wifi_enabled=False,
                wifi_dev=None, wifi_connected=False, wifi_ssid=None, wifi_conn=None, saved_wifi=set(),
                wifi_hint="", hotspot_active=False, hotspot_conn=None, hotspot_ssid=None,
                hotspot_psk="", ap_profiles={}, hotspot_hint="Start NetworkManager and install nmcli to share Wi-Fi.",
                bt_available=False, bt_powered=False, bt_connected=[])


def read_sysfs(path):
    try:
        return path.read_text().strip()
    except OSError:
        return ""


def wireless_link(root):
    """Read-only fallback, including renamed interfaces and radio blocks."""
    for dev in (root / "net").glob("*"):
        if dev.name == "ap0":
            continue
        if (dev / "wireless").exists() or (dev / "phy80211").exists() or dev.name.startswith("wl"):
            if read_sysfs(dev / "carrier") == "1" or read_sysfs(dev / "operstate") == "up":
                return dev.name
    return None


def radio_block(root):
    for radio in (root / "rfkill").glob("rfkill*"):
        if read_sysfs(radio / "type") == "wlan":
            if read_sysfs(radio / "hard") == "1":
                return "Enable Wi-Fi with the hardware radio switch."
            if read_sysfs(radio / "soft") == "1":
                return "Wi-Fi is blocked. Turn it on or run rfkill unblock wifi."
    return ""


def parse_iwd_station(text):
    stations = re.findall(r"(?m)^[ \t]*(\S+)[ \t]+(connected|connecting|disconnected|roaming|disconnecting)\b",
                          text)
    return next((row for row in stations if row[1] == "connected"), next(iter(stations), None))


def parse_iwd_networks(text, dev, connected=None):
    networks = []
    for line in strip_ansi(text).splitlines():
        match = re.fullmatch(r"\s*(>?)\s*(.+?)\s+(open|psk|8021x|owe|wep|sae)\s+(-?\d+|\*{1,4})\s*",
                             line, re.I)
        if not match:
            continue
        marker, ssid, security, signal = match.groups()
        if signal.startswith("*"):
            strength = len(signal) * 25
        else:
            # iwd's rssi-dbms column uses hundredths of a dBm.
            dbm = int(signal)
            strength = max(0, min(100, round(2 * (100 + (dbm / 100 if dbm < -150 else dbm)))))
        networks.append(dict(ssid=ssid, signal=strength, bars=signal_bars(strength),
                             security=security, secured=security.lower() not in ("open", "owe"),
                             in_use=bool(marker) or ssid == connected, device=dev))
    return sorted(networks, key=lambda net: (not net["in_use"], -net["signal"]))


def query_iwd(snap, runner):
    code, listing, _ = runner(["iwctl", "station", "list"], timeout=3)
    station = parse_iwd_station(strip_ansi(listing)) if code == 0 else None
    if not station:
        # Powered-off stations disappear from "station list". Keep the device
        # addressable so the same tile can turn it back on.
        rc, devices, _ = runner(["iwctl", "device", "list"], timeout=3)
        off = re.search(r"(?m)^\s*(\S+)\s+[0-9a-fA-F:]{17}\s+off\s+\S+\s+station\b",
                        strip_ansi(devices))
        if rc == 0 and off:
            snap.update(wifi_backend="iwd", wifi_dev=off[1])
        return
    dev, state = station
    snap.update(wifi_backend="iwd", wifi_enabled=True, wifi_dev=dev,
                wifi_connected=state == "connected")


def link_ssid(dev, runner, which):
    for argv, pattern in (
        (["iwctl", "station", dev, "show"], r"^[ \t]*Connected network[ \t]+(.+)$"),
        (["iw", "dev", dev, "link"], r"^[ \t]*SSID:[ \t]+(.+)$"),
    ):
        if which(argv[0]):
            rc, out, _ = runner(argv, timeout=3)
            match = re.search(pattern, strip_ansi(out), re.M)
            if rc == 0 and match and match[1].strip():
                return match[1].strip()
    return None


def wifi_detail(snap):
    return snap["wifi_ssid"] or ("Connected" if snap.get("wifi_connected") else "")


def query_nm(snap, runner, inspect_hotspot):
    code, out, err = runner(["nmcli", "radio", "wifi"], timeout=3)
    radio = parse_wifi_radio(out) if code == 0 else None
    # An unrecognized radio string does not imply a stopped daemon.
    active_rc, active, active_err = runner(
        ["nmcli", "-t", "-f", "NAME,TYPE,DEVICE", "connection", "show", "--active"], timeout=3)
    if (code != 0 and active_rc != 0) or active_rc == 8:
        if "denied" in (err + active_err).lower() or "authorized" in (err + active_err).lower():
            snap["hotspot_hint"] = "Check NetworkManager permissions with nmcli general permissions."
        return
    snap.update(nm_available=True, wifi_backend="nmcli", hotspot_hint="")
    _, devices, _ = runner(["nmcli", "-t", "-f", "DEVICE,TYPE,STATE", "device", "status"], timeout=3)
    adapters = [row for row in map(split_nmcli_terse, devices.splitlines())
                if len(row) >= 3 and row[0] != "ap0" and row[1] == "wifi" and row[2] != "unmanaged"]
    adapter = next((row for row in adapters if row[2].startswith("connected")), next(iter(adapters), None))
    if devices.strip() and not adapter:
        snap["hotspot_hint"] = "Connect a Wi-Fi adapter managed by NetworkManager."
        # A running NM daemon may own Ethernet only. Standalone iwd can
        # still own Wi-Fi when every wireless adapter is unmanaged.
        if not parse_active_connections(active)["wifi_conn"]:
            snap.update(wifi_backend=None, nm_available=False)
            return
    elif adapter:
        _, caps, _ = runner(["nmcli", "-g", "WIFI-PROPERTIES.AP", "device", "show", adapter[0]], timeout=3)
        if caps.strip().lower() == "no":
            snap["hotspot_hint"] = "Use a Wi-Fi adapter and driver with AP mode support."

    _, profiles, _ = runner(["nmcli", "-t", "-f", "NAME,TYPE", "connection", "show"], timeout=3)
    active_names = {row[0] for row in map(split_nmcli_terse, active.splitlines())
                    if len(row) >= 3 and row[1] in WIFI_TYPES}
    names = dict.fromkeys(row[0] for row in map(split_nmcli_terse, profiles.splitlines())
                          if len(row) >= 2 and row[1] in WIFI_TYPES)
    snap["saved_wifi"] = set(names)
    profile_ssids = {}
    # Avoid walking every saved profile during a Wi-Fi scan or Bluetooth poll.
    for name in active_names:
        _, details, _ = runner(["nmcli", "-t", "-f", "802-11-wireless.mode,802-11-wireless.ssid",
                                "connection", "show", name], timeout=2)
        fields = dict(row for row in map(split_nmcli_terse, details.splitlines()) if len(row) == 2)
        if fields.get("802-11-wireless.mode") == "ap":
            snap["ap_profiles"][name] = fields.get("802-11-wireless.ssid") or name
            snap["saved_wifi"].discard(name)
        else:
            profile_ssids[name] = fields.get("802-11-wireless.ssid")
    snap.update(parse_active_connections(active, snap["ap_profiles"]))
    snap["wifi_ssid"] = profile_ssids.get(snap["wifi_conn"])
    snap["wifi_connected"] = not snap["hotspot_active"] and bool(
        snap["wifi_conn"] or (adapter and adapter[2].startswith("connected")))
    if adapter and not snap["wifi_dev"]:
        snap["wifi_dev"] = adapter[0]
    if not snap["hotspot_active"] and (radio is not False or snap["wifi_conn"]):
        _, entries, _ = runner([*NM_LIST, "no"], timeout=3)
        for net in parse_wifi_list(entries):
            if net["in_use"]:
                snap.update(wifi_ssid=net["ssid"], wifi_dev=net["device"] or snap["wifi_dev"])
                break
    snap["wifi_enabled"] = bool(radio or snap["wifi_ssid"] or snap["hotspot_active"]
                                or snap["wifi_connected"])
    target = snap["hotspot_conn"]
    if inspect_hotspot and target:
        rc, password, _ = runner(["nmcli", "-s", "-g", "802-11-wireless-security.psk",
                                  "connection", "show", target], timeout=2)
        if rc == 0:
            snap["hotspot_psk"] = ":".join(split_nmcli_terse(password.rstrip("\n")))
        snap["hotspot_ssid"] = snap["ap_profiles"].get(target, target)


def query_connectivity_snapshot(runner=run_cmd, which=shutil.which, *,
                                sysfs=Path("/sys/class"), inspect_hotspot=False, list_bt_devices=True):
    """Collect state off the UI thread. NM owns the device even when it uses iwd."""
    snap = empty_snapshot()
    if which("nmcli"):
        query_nm(snap, runner, inspect_hotspot)
    if not snap["nm_available"] and which("iwctl"):
        query_iwd(snap, runner)
    if not snap["wifi_ssid"] and not snap["hotspot_active"]:
        link = wireless_link(sysfs)
        if link:
            snap.update(wifi_dev=link, wifi_enabled=True, wifi_connected=True)
        if snap["wifi_dev"] and snap["wifi_enabled"]:
            snap["wifi_ssid"] = link_ssid(snap["wifi_dev"], runner, which)
        if not snap["wifi_ssid"] and which("sooprctl"):
            # Use Waybar's D-Bus reading when nmcli cannot see the active profile.
            code, out, _ = runner(["sooprctl", "network", "--json"], timeout=3)
            try:
                reading = json.loads(out) if code == 0 else {}
            except ValueError:
                reading = {}
            if isinstance(reading, dict) and reading.get("state") == "wifi":
                name = reading.get("name")
                snap.update(wifi_enabled=True, wifi_connected=True)
                # sooprctl can return the interface itself for a carrier-only link.
                if name and name != snap["wifi_dev"] and name != "Connected" and not name.startswith("Connected · "):
                    snap["wifi_ssid"] = name
        if not snap["wifi_connected"] and not snap["wifi_ssid"] and (block := radio_block(sysfs)):
            snap.update(wifi_enabled=False, wifi_hint=block, hotspot_hint=block)
    if snap["wifi_ssid"]:
        snap.update(wifi_enabled=True, wifi_connected=True)
    if not snap["wifi_backend"] and not snap["wifi_hint"]:
        snap["wifi_hint"] = "Start NetworkManager or iwd and check access to the system bus."
    hotspot_status(snap)
    if which("bluetoothctl"):
        cb, bt_out, _ = runner(["bluetoothctl", "show"], timeout=3)
        bt = parse_bt_show(bt_out) if cb == 0 else {"available": False, "powered": False}
        snap["bt_available"] = bt["available"]
        snap["bt_powered"] = bt["powered"]
        if list_bt_devices and bt["available"] and bt["powered"]:
            cc, conn_out, _ = runner(["bluetoothctl", "devices", "Connected"], timeout=3)
            if cc == 0 and "Invalid" not in conn_out:
                snap["bt_connected"] = [name for _, name in parse_bt_devices(conn_out)]
            else:
                cp, p_out, _ = runner(["bluetoothctl", "devices", "Paired"], timeout=3)
                if cp != 0 or "Invalid" in p_out:
                    _, p_out, _ = runner(["bluetoothctl", "paired-devices"], timeout=3)
                connected = []
                for mac, name in parse_bt_devices(p_out):
                    ci, i_out, _ = runner(["bluetoothctl", "info", mac], timeout=2)
                    if ci == 0 and parse_bt_info(i_out)["connected"]:
                        connected.append(name)
                snap["bt_connected"] = connected
    return snap


def scan_networks(state, rescan, runner=run_cmd):
    if state.get("wifi_backend") == "iwd":
        dev = state["wifi_dev"]
        station = ["iwctl", "station", dev]
        if rescan:
            result = runner([*station, "scan"], timeout=5)
            if result[0] and "busy" not in (result[2] + result[1]).lower():
                return [], result[2] or result[1] or "Wi-Fi scan failed."
            for _ in range(15):
                _, status, _ = runner([*station, "show"], timeout=2)
                if not re.search(r"Scanning\s+yes", strip_ansi(status)):
                    break
                time.sleep(.2)
        code, out, err = runner([*station, "get-networks", "rssi-dbms"], timeout=5)
        nets = parse_iwd_networks(out, dev)
    else:
        code, out, err = runner([*NM_LIST, "yes" if rescan else "no"], timeout=10)
        if code and rescan:
            code, out, err = runner([*NM_LIST, "no"], timeout=5)
        nets = parse_wifi_list(out)
    error = (err.strip() or "Wi-Fi scan failed. Check radio permissions.") if code else ""
    if state["wifi_ssid"] and not any(net["in_use"] for net in nets):
        for index, net in enumerate(nets):
            if net["ssid"] == state["wifi_ssid"]:
                net["in_use"] = True
                net["device"] = state.get("wifi_dev") or net["device"]
                nets.insert(0, nets.pop(index))
                break
    return nets, error


def disconnect_argv(state, net):
    dev = net.get("device") or state.get("wifi_dev")
    if state.get("wifi_backend") == "iwd":
        return ["iwctl", "station", dev, "disconnect"]
    if dev:
        return ["nmcli", "device", "disconnect", dev]
    return ["nmcli", "connection", "down", "id", state.get("wifi_conn") or net["ssid"]]


def set_wifi_power(state, enabled, runner=run_cmd):
    target = "on" if enabled else "off"
    if enabled and shutil.which("rfkill"):
        runner(["rfkill", "unblock", "wifi"], timeout=3)
    if state.get("wifi_backend") == "iwd":
        return runner(["iwctl", "device", state["wifi_dev"], "set-property", "Powered", target])
    return runner(["nmcli", "radio", "wifi", target])


def bluetooth_devices(scan=False, runner=run_cmd):
    error = ""
    if scan:
        code, out, err = runner(["bluetoothctl", "--timeout", "6", "scan", "on"], timeout=8)
        if code:
            error = err or out or "Bluetooth scan failed"
    code, paired, _ = runner(["bluetoothctl", "devices", "Paired"], timeout=3)
    if code or "Invalid" in paired:
        _, paired, _ = runner(["bluetoothctl", "paired-devices"], timeout=3)
    known = dict(parse_bt_devices(paired))
    code, devices, err = runner(["bluetoothctl", "devices"], timeout=3)
    if code:
        error = err or devices or "Could not list devices"
    items = []
    for mac, name in (known | dict(parse_bt_devices(devices))).items():
        _, details, _ = runner(["bluetoothctl", "info", mac], timeout=2)
        meta = parse_bt_info(details)
        items.append(dict(mac=mac, name=meta["name"] or name, icon=meta.get("icon", "bluetooth"),
                          connected=meta["connected"], paired=meta["paired"] or mac in known))
    items.sort(key=lambda d: (not d["connected"], not d["paired"], d["name"].casefold()))
    return items, error.strip()


def bluetooth_action(action, mac, runner=run_cmd):
    if action not in ("pair", "connect", "disconnect", "remove") or not BT_ADDRESS.fullmatch(mac):
        return 1, "", "Invalid Bluetooth action"
    if action == "pair":
        result = runner(["bluetoothctl", "--timeout", "15", "pair", mac], timeout=17)
        if result[0]:
            return result
        result = runner(["bluetoothctl", "trust", mac], timeout=4)
        if result[0]:
            return result
        action = "connect"
    return runner(["bluetoothctl", action, mac], timeout=12)


HOTSPOT = Path("/run/soopr-hotspot")
HELPER = "/usr/lib/soopr/soopr-hotspot-helper"
SESSION = Path(os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}") / "soopr-hotspot.json"


def lease_count(text, now):
    return len({row[1] for row in map(str.split, text.splitlines())
                if len(row) >= 3 and row[0].isdigit() and (row[0] == "0" or int(row[0]) > now)})


def hotspot_status(snap):
    try:
        state = json.loads((HOTSPOT / "state").read_text())
    except (OSError, ValueError):
        return
    if not isinstance(state, dict) or not state.get("ssid"):
        return
    if not state.get("ready") or not all(name in state and Path(f"/proc/{state[name][0]}").exists()
                                         for name in ("hostapd", "dnsmasq")):
        detail = "Hotspot interrupted. Stop to clean up."
    else:
        try:
            count = lease_count((HOTSPOT / "leases").read_text(errors="replace"), time.time())
            clients = f"{count} client{'s' if count != 1 else ''}"
        except OSError:
            clients = "Lease count unavailable"
        title = ("Sharing active Wi-Fi (concurrent AP)" if state["upstream"] == state["station"]
                 and snap["wifi_connected"] else "Concurrent AP")
        detail = (f"{title} · {state['ssid']} · {state['band']} ch {state['channel']}"
                  f" · {clients}")
    session = read_session()
    key = session.get("password", "") if session.get("ssid") == state["ssid"] else ""
    snap.update(hotspot_active=True, hotspot_conn=None, hotspot_concurrent=True, hotspot_hint="",
                hotspot_ssid=state["ssid"], hotspot_detail=detail, hotspot_psk=key)


def read_session():
    try:
        data = json.loads(SESSION.read_text())
        return data if isinstance(data, dict) else {}
    except (ValueError, OSError):
        return {}


def save_session(**session):
    # Never expose the key in the helper's command line or public state.
    with tempfile.NamedTemporaryFile(dir=SESSION.parent, mode="w", delete=False) as out:
        json.dump(session, out)
    os.replace(out.name, SESSION)


def toggle_hotspot(state, ssid, password, *, single=False, runner=run_cmd):
    dev = state["wifi_dev"]
    try:
        if state["hotspot_active"] and state["hotspot_conn"]:
            result = runner(["nmcli", "connection", "down", "id", state["hotspot_conn"]], timeout=12)
            if not result[0]:
                session = read_session()
                if session.get("fallback") == state["hotspot_ssid"]:
                    SESSION.unlink(missing_ok=True)
                    if session.get("resume"):
                        return runner(["nmcli", "connection", "up", "id", session["resume"]], timeout=20)
            return result
        stopping = state["hotspot_active"]
        if not stopping:
            if not dev:
                return 1, "", "No Wi-Fi adapter found"
            if not state["wifi_enabled"]:
                result = runner(["nmcli", "radio", "wifi", "on"], timeout=4)
                if result[0]:
                    return 1, result[1], result[2]
            if single:
                # Only offered by the UI after a specific negative capability probe.
                # NM switches profiles itself and generates a fresh key.
                save_session(fallback=ssid, resume=state["wifi_conn"])
                result = runner(["nmcli", "device", "wifi", "hotspot", "ifname", dev,
                                 "band", "bg", "channel", "6", "ssid", ssid], timeout=20)
                if result[0]:
                    SESSION.unlink(missing_ok=True)
                    if state["wifi_conn"]:
                        runner(["nmcli", "connection", "up", "id", state["wifi_conn"]], timeout=20)
                return result
        payload = "" if stopping else json.dumps(dict(dev=dev, ssid=ssid, password=password))
        proc = subprocess.run(["/usr/bin/pkexec", "--disable-internal-agent", HELPER,
                               "stop" if stopping else "start"], input=payload,
                              capture_output=True, text=True, errors="replace", timeout=90)
        if proc.returncode == 0:
            if stopping:
                SESSION.unlink(missing_ok=True)
            else:
                save_session(ssid=ssid, password=password)
        return proc.returncode, proc.stdout, proc.stderr
    except subprocess.TimeoutExpired:
        return 1, "", "Hotspot authorization or startup timed out."
    except OSError as exc:
        return 1, "", str(exc)
