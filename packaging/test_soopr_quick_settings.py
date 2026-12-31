"""Quick Settings and signal-driven Waybar integrations, on a GTK 4 display."""
import json
from pathlib import Path
import runpy
import shlex
import subprocess
import tempfile
import tomllib
import unittest
from unittest.mock import patch

import soopr_network as network
import soopr_ui as ui
from soopr_ui import Gtk, Gdk, GLib

HERE = Path(__file__).resolve().parent
DEFAULTS = HERE.parent / "defaults"

quick = runpy.run_path(str(HERE / "soopr-quick-settings"))
QuickSettings = quick["QuickSettings"]


class BatteryTest(unittest.TestCase):
    def test_formatting(self):
        details = quick["battery_details"]
        data = dict(status="Charging", percent=63.75, seconds=3900, watts=13.777,
                    health=91.26, cycles=240)
        self.assertEqual(details(data), ("63.75%", "Charging", {
            "Time to full": "1 h 05 min", "Power": "13.78 W",
        }))
        data.update(status="Discharging", seconds=14, percent=42)
        level, status, rows = details(data)
        self.assertEqual((level, status, rows["Time remaining"]), ("42%", "Discharging", "1 min"))
        data.update(status="Plugged in", watts=0, cycles=0)
        self.assertEqual(details(data)[2], {
            "Power": "0.00 W"})

    def test_optional_rows_and_desktop(self):
        details = quick["battery_details"]
        self.assertEqual(details({"status": "No battery"}), ("", "No battery", {}))
        self.assertEqual(details({}), ("", "Battery unavailable", {}))
        self.assertEqual(details(dict(status="Discharging", watts=None, cycles=-1,
                                      health=float("nan"), seconds=0)), ("—", "Discharging", {}))

    def test_cli_failure_and_bad_json(self):
        with patch.object(subprocess, "run") as run:
            run.return_value.stdout = "[]"
            self.assertEqual(quick["ctl"]("battery"), {})
            run.return_value.stdout = "invalid"
            self.assertEqual(quick["ctl"]("battery"), {})
            run.side_effect = OSError
            self.assertEqual(quick["ctl"]("battery"), {})

    def test_boost_readout_and_sound_actions(self):
        for level in (100, 105, 125, 200):
            self.assertEqual(quick["volume_text"](f"Volume: {level / 100:.2f}"), f"{level}%")
        self.assertEqual(quick["volume_text"]("Volume: 1.25 [MUTED]"), "Muted · 125%")
        self.assertEqual(quick["parse_cli_args"](["quick", "--mode", "sound"]).mode, "sound")
        config = (DEFAULTS / "waybar/config.jsonc").read_text()
        self.assertIn('"wireplumber": {', config)
        self.assertIn('"only-physical": false', config)
        self.assertIn('"max-volume": 200', config)
        self.assertIn('"on-scroll-up": "sooprctl volume up"', config)
        self.assertIn('"on-click": "soopr-quick-settings --mode sound"', config)

    def test_waybar_and_popup_defaults(self):
        source = (DEFAULTS / "waybar/config.jsonc").read_text()
        bar = json.loads("\n".join(s for s in source.splitlines() if not s.lstrip().startswith("//")))
        self.assertEqual(bar["modules-right"][-3:],
                         ["custom/network", "custom/battery", "custom/power"])
        net, battery = bar["custom/network"], bar["custom/battery"]
        self.assertIn("sooprctl network --waybar", net["exec"])
        self.assertEqual(net["on-click"], "soopr-quick-settings --mode connectivity --expand wifi")
        self.assertNotIn("nmtui", source)
        self.assertNotIn("interval", battery)
        self.assertIn("sooprctl battery --waybar", battery["exec"])
        self.assertEqual(battery["on-click"], "soopr-quick-settings --mode battery")
        self.assertNotIn("caffeine", source)
        self.assertNotIn("caffeine", (DEFAULTS / "waybar/style.css").read_text())
        cfg = tomllib.loads((DEFAULTS / "soopr.toml").read_text())
        rules = {r.get("match_app_id"): r for r in cfg["window_rule"]}
        rule = rules["^soopr-quick-settings$"]
        self.assertEqual((rule["anchor"], rule["rounding"], rule["blur"]), ("top-right", 0, "live"))
        self.assertTrue(rules["^soopr-settings$"]["center"])


class ConnectivityParserTest(unittest.TestCase):
    def test_nmcli_terse_and_wifi_list_parsing(self):
        split = network.split_nmcli_terse
        self.assertEqual(split(r"*:Cafe\:5G\\Guest:82:WPA2 WPA3:wlan0"),
                         ["*", r"Cafe:5G\Guest", "82", "WPA2 WPA3", "wlan0"])

        sample = "\n".join([
            " :Home-2G:45:WPA2:wlan0",
            r"*:Example Lab\:5G:64:WPA2:wlan0",
            " :Home-2G:78:WPA2:wlan0",
            " :Airport Free:31:--:wlan0",
            " ::90:WPA2:wlan0",
        ])
        nets = network.parse_wifi_list(sample)
        self.assertEqual([n["ssid"] for n in nets], ["Example Lab:5G", "Home-2G", "Airport Free"])
        self.assertTrue(nets[0]["in_use"])
        self.assertEqual(nets[1]["signal"], 78)
        self.assertEqual(nets[1]["bars"], 4)
        self.assertFalse(nets[2]["secured"])
        self.assertEqual(nets[2]["security"], "Open")

    def test_radio_active_connections_and_shell_free_argv(self):
        self.assertIs(network.parse_wifi_radio("enabled\n"), True)
        self.assertIs(network.parse_wifi_radio("disabled\n"), False)
        self.assertIsNone(network.parse_wifi_radio(""))

        active_raw = "MyHotspot:802-11-wireless:wlan0\nWired:802-3-ethernet:enp2s0\n"
        act = network.parse_active_connections(active_raw, {"MyHotspot": "soopr-arch"})
        self.assertTrue(act["hotspot_active"])
        self.assertEqual(act["hotspot_ssid"], "soopr-arch")
        self.assertEqual(act["ethernet"], "Wired")

        self.assertEqual(
            network.wifi_connect_argv("My Wi-Fi", password="s3cr3t; rm -rf /"),
            ["nmcli", "device", "wifi", "connect", "My Wi-Fi", "password", "s3cr3t; rm -rf /"])
        self.assertEqual(
            network.wifi_connect_argv("SavedNet", saved_profile="SavedNet"),
            ["nmcli", "connection", "up", "id", "SavedNet"])
        self.assertEqual(quick["parse_cli_args"](["soopr-quick-settings", "--expand", "wifi"]).expand, "wifi")
        self.assertEqual(quick["parse_cli_args"](["soopr-quick-settings", "--expand=hotspot"]).expand, "hotspot")
        with self.assertRaises(SystemExit), patch("sys.stderr"):
            quick["parse_cli_args"](["soopr-quick-settings", "--expand", "unknown"])

    def test_bluetooth_and_snapshot_mock_fallbacks(self):
        self.assertFalse(network.parse_bt_show("No default controller available\n")["available"])
        bt = network.parse_bt_show("Controller 02:00:00:00:00:01\n\tPowered: yes\n\tDiscovering: no\n")
        self.assertEqual((bt["available"], bt["powered"]), (True, True))
        devs = network.parse_bt_devices(
            "AdvertisementMonitor path\nDevice AA:BB:CC:DD:EE:FF Sony WH-1000XM5\n"
            "Device AA:BB:CC:DD:EE:FF Duplicate\n")
        self.assertEqual(devs, [("AA:BB:CC:DD:EE:FF", "Sony WH-1000XM5")])
        info = network.parse_bt_info("\tName: WH-1000XM5\n\tAlias: My Headphones\n\tPaired: yes\n\tConnected: yes\n")
        self.assertEqual((info["connected"], info["paired"], info["name"]), (True, True, "My Headphones"))

        # Graceful fallback when both nmcli and bluetoothctl are absent.
        empty = network.query_connectivity_snapshot(
            runner=lambda *_, **__: (-1, "", ""), which=lambda _: None)
        self.assertFalse(empty["nm_available"])
        self.assertFalse(empty["bt_available"])

        # Mocked connected Wi-Fi + Bluetooth controller snapshot.
        responses = {
            ("nmcli", "radio", "wifi"): (0, "enabled\n", ""),
            ("nmcli", "-t", "-f", "NAME,TYPE", "connection", "show"): (
                0, "Office:802-11-wireless\n", ""),
            ("nmcli", "-t", "-f", "802-11-wireless.mode,802-11-wireless.ssid",
             "connection", "show", "Office"): (
                0, "802-11-wireless.mode:infrastructure\n802-11-wireless.ssid:Office\n", ""),
            ("nmcli", "-t", "-f", "NAME,TYPE,DEVICE", "connection", "show", "--active"): (
                0, "Office:802-11-wireless:wlan0\n", ""),
            ("nmcli", "-t", "-f", "IN-USE,SSID,SIGNAL,SECURITY,DEVICE",
             "device", "wifi", "list", "--rescan", "no"): (
                0, "*:Office 5G:88:WPA2:wlan0\n", ""),
            ("bluetoothctl", "show"): (0, "Controller 11:22:33:44:55:66\n\tPowered: yes\n", ""),
            ("bluetoothctl", "devices", "Connected"): (
                0, "Device AA:BB:CC:DD:EE:01 Keychron K2\n", ""),
        }
        snap = network.query_connectivity_snapshot(
            runner=lambda argv, timeout=3: responses.get(tuple(argv), (0, "", "")),
            which=lambda name: f"/usr/bin/{name}")
        self.assertEqual((snap["wifi_enabled"], snap["wifi_ssid"]), (True, "Office 5G"))
        self.assertEqual(snap["bt_connected"], ["Keychron K2"])


    def test_nm_radio_parse_failure_still_uses_active_device(self):
        responses = {
            ("nmcli", "radio", "wifi"): (0, "unknown locale", ""),
            ("nmcli", "-t", "-f", "DEVICE,TYPE,STATE", "device", "status"):
                (0, "wlp1s0:wifi:connected\n", ""),
            ("nmcli", "-g", "WIFI-PROPERTIES.AP", "device", "show", "wlp1s0"):
                (0, "no\n", ""),
            (*network.NM_LIST, "no"): (0, r"*:Lab\:West:80:WPA2:wlp1s0", ""),
        }
        def runner(argv, timeout):
            self.assertNotIn("iwctl", argv)
            return responses.get(tuple(argv), (0, "", ""))

        snap = network.query_connectivity_snapshot(runner, lambda name: name != "bluetoothctl")
        self.assertEqual((snap["wifi_backend"], snap["wifi_ssid"]), ("nmcli", "Lab:West"))
        self.assertTrue(snap["wifi_enabled"])
        self.assertIn("AP mode", snap["hotspot_hint"])
        self.assertTrue(network.parse_wifi_radio("\x1b[32mWIFI:enabled\x1b[0m"))

    def test_iwd_station_scan_and_commands(self):
        station = ("iwctl", "station", "wlan0")
        responses = {
            ("iwctl", "station", "list"): "wlan1 disconnected no\n  wlan0 connected no",
            (*station, "show"): " Scanning  no\n Connected network    Coffee House  \n",
            (*station, "scan"): "",
            (*station, "get-networks", "rssi-dbms"): (
                "Network name    Security   Signal\n"
                "\x1b[1;90m> \x1b[0m Coffee House    psk   -5700\n  Park  open  -82\n"),
        }
        def runner(argv, timeout):
            if argv[0] == "nmcli":
                return 8, "", "NetworkManager is not running"
            return 0, responses[tuple(argv)], ""

        for tools in ({"nmcli", "iwctl"}, {"iwctl"}):
            state = network.query_connectivity_snapshot(runner, tools.__contains__)
            self.assertEqual((state["wifi_backend"], state["wifi_ssid"]), ("iwd", "Coffee House"))
            self.assertIn("NetworkManager", state["hotspot_hint"])
            nets, error = network.scan_networks(state, True, runner)
            self.assertFalse(error)
            self.assertTrue(nets[0]["in_use"])
            self.assertEqual(nets[0]["bars"], 4)
            self.assertFalse(nets[1]["secured"])
            self.assertEqual(network.disconnect_argv(state, nets[0]), [*station, "disconnect"])
            self.assertEqual(network.wifi_connect_argv("A B", "a; b", iwd_device="wlan0"),
                             ["iwctl", "--passphrase", "a; b", *station[1:], "connect", "A B"])

    def test_active_hotspot_and_saved_secret(self):
        responses = {
            ("nmcli", "radio", "wifi"): "enabled",
            ("nmcli", "-t", "-f", "NAME,TYPE,DEVICE", "connection", "show", "--active"):
                "Sharing:802-11-wireless:wlan0",
            ("nmcli", "-t", "-f", "NAME,TYPE", "connection", "show"):
                "Sharing:802-11-wireless",
            ("nmcli", "-t", "-f", "802-11-wireless.mode,802-11-wireless.ssid",
             "connection", "show", "Sharing"):
                "802-11-wireless.mode:ap\n802-11-wireless.ssid:Lab\\:Guest",
            ("nmcli", "-s", "-g", "802-11-wireless-security.psk", "connection", "show",
             "Sharing"): "foo\\:bar123\n",
        }
        snap = network.query_connectivity_snapshot(
            lambda argv, timeout: (0, responses.get(tuple(argv), ""), ""),
            lambda cmd: cmd == "nmcli", inspect_hotspot=True)
        self.assertTrue(snap["hotspot_active"])
        self.assertEqual(snap["hotspot_ssid"], "Lab:Guest")
        self.assertEqual(snap["hotspot_psk"], "foo:bar123")
        self.assertFalse(snap["wifi_ssid"])

    def test_powered_off_iwd_and_waybar_read_only_fallback(self):
        def runner(argv, timeout):
            if argv == ["iwctl", "device", "list"]:
                return 0, "wlan2  AA:BB:CC:11:22:33   off  phy1  station", ""
            if argv == ["sooprctl", "network", "--json"]:
                return 0, '{"state":"wifi","name":"Office"}', ""
            return 0, "", ""

        with tempfile.TemporaryDirectory() as directory:
            query = network.query_connectivity_snapshot
            off = query(runner, lambda cmd: cmd == "iwctl", sysfs=Path(directory))
            self.assertFalse(off["wifi_enabled"])
            self.assertEqual((off["wifi_dev"], off["wifi_backend"]), ("wlan2", "iwd"))
            link = query(runner, lambda cmd: cmd == "sooprctl", sysfs=Path(directory))
            self.assertTrue(link["wifi_enabled"])
            self.assertEqual(link["wifi_ssid"], "Office")
            self.assertIn("NetworkManager", link["hotspot_hint"])

    def test_sysfs_read_only_link_and_rfkill(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            dev = root / "net/wlp2s0"
            dev.mkdir(parents=True)
            (dev / "carrier").write_text("1")
            query = network.query_connectivity_snapshot
            snap = query(which=lambda _: None, sysfs=root)
            self.assertTrue(snap["wifi_enabled"])
            self.assertIsNone(snap["wifi_ssid"])
            self.assertEqual(network.wifi_detail(snap), "Connected")
            (dev / "carrier").write_text("0")
            radio = root / "rfkill/rfkill2"
            radio.mkdir(parents=True)
            (radio / "type").write_text("wlan")
            (radio / "hard").write_text("1")
            self.assertIn("hardware", query(which=lambda _: None, sysfs=root)["wifi_hint"])

    def test_control_grid_keeps_navigation_separate_from_toggles(self):
        config = json.loads((DEFAULTS / "swaync/config.json").read_text())
        actions = config["widget-config"]["buttons-grid"]["actions"]
        toggles = {a["label"] for a in actions if a["type"] == "toggle"}
        self.assertEqual(toggles, {"Caffeine", "Night Light", "DND"})
        for action in actions:
            self.assertEqual("update-command" in action, action["label"] in toggles)
        once = {a["label"]: a["command"] for a in actions if a["type"] == "normal"}
        self.assertEqual(set(once), {"Connectivity", "Settings", "Wallpaper", "Reload", "Lock"})
        self.assertIn("--mode connectivity", once["Connectivity"])
        self.assertEqual(once["Reload"], "sooprctl reload")
        self.assertIn("soopr-lock", once["Lock"])
        self.assertEqual(config["widgets"][:4], ["buttons-grid", "backlight", "volume", "mpris"])
        self.assertEqual(next(a for a in actions if a["label"] == "DND")["update-command"],
                         "swaync-client -D -sw")
        css = (DEFAULTS / "swaync/style.css").read_text()
        self.assertIn("radial-gradient(circle", css)
        self.assertIn("20px 20px, 48px 48px", css)

    def test_swaync_commands_and_toggle_state(self):
        cfg = json.loads((DEFAULTS / "swaync/config.json").read_text())
        self.assertEqual(cfg["control-center-margin-top"], 0)
        grid = cfg["widget-config"]["buttons-grid"]
        self.assertEqual(len(grid["actions"]) % grid["buttons-per-row"], 0)
        self.assertEqual(grid["buttons-per-row"], 4)
        buttons = {item["label"]: item for item in grid["actions"]}
        self.assertEqual(len(grid["actions"]), 8)
        self.assertEqual(list(buttons), ["Connectivity", "Caffeine", "Night Light", "DND",
                                         "Wallpaper", "Settings", "Reload", "Lock"])
        self.assertIn("swaync-client -cp -sw; exec soopr-quick-settings --mode connectivity --expand wifi",
                      buttons["Connectivity"]["command"])
        self.assertEqual(buttons["Caffeine"]["command"], "sooprctl caffeine toggle")
        night = buttons["Night Light"]
        self.assertIn("sooprctl night-light set toggle --persist", night["command"])
        self.assertIn("soopr-quick-settings --mode nightlight", night["command"])
        with tempfile.TemporaryDirectory() as directory:
            ctl = Path(directory) / "sooprctl"
            ctl.write_text('#!/bin/sh\n[ "$*" = "$QUERY" ] && echo "$STATUS"\n')
            ctl.chmod(0o755)
            for name, cmd in (("Night Light", "night-light"), ("Caffeine", "caffeine")):
                toggle = buttons[name]
                self.assertEqual(toggle["type"], "toggle")
                for enabled in ("true", "false"):
                    status = '{"enabled": ' + enabled + '}'
                    actual = subprocess.check_output(
                        shlex.split(toggle["update-command"]), text=True,
                        env={"PATH": directory + ":/usr/bin", "STATUS": status, "QUERY": cmd + " status --json"})
                    self.assertEqual(actual.strip(), enabled)
                    # SwayNC 0.12 removes a level of quoting before sh -c.
                    args = shlex.split(toggle["update-command"].replace(chr(92), "").replace('"', ""))
                    self.assertEqual(subprocess.check_output(args, text=True, env={
                        "PATH": directory + ":/usr/bin", "STATUS": status,
                        "QUERY": cmd + " status --json"}).strip(), enabled)


class PopupTest(unittest.TestCase):
    def setUp(self):
        self.w = Gtk.Window(css_classes=["shell"])
        self.addCleanup(self.w.destroy)
        self.writes = []
        self.success = True

        def ctl(*args):
            if args == ("perf", "status"):
                return dict(profile="auto", effective_profile="balanced", detected_tier="ultra")
            if args == ("night-light", "status"):
                return dict(enabled=False, temperature_k=4100)
            if args == ("battery",):
                return dict(status="No battery")
            self.writes.append(args)
            return {"ok": self.success}

        mock = patch.dict(QuickSettings.__init__.__globals__, ctl=ctl)
        mock.start()
        self.addCleanup(mock.stop)
        self.view = QuickSettings(self.w)
        self.addCleanup(self.view.closed)

    def test_focused_modes_only_create_their_own_cards_and_timers(self):
        parse = quick["parse_cli_args"]
        self.assertIsNone(parse(["quick"]).mode)
        for mode, cards, timers in [
                ("battery", ("battery", "buttons"), [8]),
                ("connectivity", ("tiles",), [5]),
                ("nightlight", ("slider",), [])]:
            args = parse(["quick", "--mode", mode] + (
                ["--expand", "wifi"] if mode == "connectivity" else []))
            window = Gtk.Window(css_classes=["shell"])
            self.addCleanup(window.destroy)
            view = QuickSettings(window, mode=args.mode, initial_expand=args.expand)
            self.assertEqual(tuple(k for k in ("battery", "buttons", "tiles", "slider")
                                   if hasattr(view, k)), cards)
            with patch.object(GLib, "timeout_add_seconds", return_value=0) as timer, \
                    patch.object(view, "poll_connectivity") as poll, \
                    patch.object(quick["Gio"], "bus_get_sync") as bus:
                view.mapped()
                self.assertEqual([call.args[0] for call in timer.call_args_list], timers)
                self.assertEqual(poll.called, mode == "connectivity")
                self.assertEqual(bus.called, mode == "battery")
                view.closed()
            self.assertFalse(view.alive)
            if mode == "nightlight":
                adj = view.slider.get_adjustment()
                self.assertEqual((adj.get_lower(), adj.get_upper()), (2500, 6500))

    def test_glass_geometry_and_profiles(self):
        errors = []
        provider = Gtk.CssProvider()
        provider.connect("parsing-error", lambda _, section, err: errors.append(str(err)))
        provider.load_from_string(ui.FALLBACK + ui.BASE + quick["CSS"])
        self.assertFalse(errors)
        self.assertFalse(self.w.get_resizable())
        self.assertFalse(self.w.is_fullscreen())
        self.assertLessEqual(self.w.get_child().measure(Gtk.Orientation.HORIZONTAL, -1).minimum,
                             quick["WIDTH"])
        self.assertIn("Ultra", self.view.tier.get_text())
        self.assertTrue(self.view.buttons["balanced"].has_css_class("selected"))
        self.assertEqual(len(self.view.buttons), 4)
        self.view.buttons["power_saver"].emit("clicked")
        self.assertTrue(self.view.buttons["power_saver"].has_css_class("selected"))
        self.assertFalse(self.view.buttons["balanced"].has_css_class("selected"))
        self.assertEqual(self.writes, [("perf", "set", "power_saver", "--persist")])

    def test_sections_keep_preset_foreground(self):
        for color, light_ink in [("#eff1f5", True), ("#4c4f69", False)]:
            window = Gtk.Window(css_classes=["shell"])
            self.addCleanup(window.destroy)
            with patch.object(ui, "THEME") as theme:
                theme.read_text.return_value = f"@define-color window_fg_color {color};"
                view = QuickSettings(window)
            for widget in (view.tier, view.kelvin, view.buttons["balanced"],
                           view.battery.get_first_child().get_first_child()):
                self.assertEqual(widget.get_color().red > .5, light_ink, widget)

    def test_debounce_toggle_and_final_flush(self):
        view = self.view
        self.assertEqual(view.slider.get_value(), 4100)
        self.assertFalse(view.switch.get_active())
        view.slider.set_value(2500)
        first = view.pending
        view.slider.set_value(3400)
        self.assertIsNone(GLib.MainContext.default().find_source_by_id(first))
        self.assertFalse(self.writes)
        view.switch.set_active(True)
        self.assertEqual(self.writes, [("night-light", "set", "on", "--temp", "3400", "--persist")])
        view.slider.set_value(6500)
        view.closed()
        self.assertEqual(self.writes[-1], ("night-light", "set", "on", "--temp", "6500", "--persist"))
        self.assertEqual((len(self.writes), view.pending, view.refresh), (2, 0, 0))

    def test_failed_saves_restore_controls(self):
        self.success = False
        self.view.buttons["ultra"].emit("clicked")
        self.assertTrue(self.view.buttons["balanced"].has_css_class("selected"))
        self.view.switch.set_active(True)
        self.assertFalse(self.view.switch.get_active())
        self.assertTrue(self.view.error.get_visible())

    def test_escape_and_focus_loss(self):
        with patch.object(self.w, "close") as close:
            self.assertTrue(self.view.keypress(None, Gdk.KEY_Escape))
            close.assert_called_once()
            with patch.object(self.w, "get_mapped", return_value=True), \
                    patch.object(self.w, "is_active", return_value=False), \
                    patch.object(GLib, "timeout_add", return_value=0) as timer:
                self.w.notify("is-active")
                timer.call_args.args[1]()
                self.assertEqual(close.call_count, 2)

    def test_split_pill_subpanels_and_inline_password_prompt(self):
        view = self.view
        view.apply_connectivity_snapshot({
            "nm_available": True,
            "wifi_enabled": True,
            "wifi_ssid": "Example Lab - 5G",
            "wifi_conn": "Example Lab - 5G",
            "wifi_dev": "wlan0",
            "saved_wifi": set(),
            "hotspot_active": False,
            "hotspot_conn": None,
            "hotspot_ssid": "soopr-arch",
            "hotspot_psk": " mock-hotspot-key ",
            "ap_profiles": {},
            "bt_available": True,
            "bt_powered": True,
            "bt_connected": ["AirPods"],
        })
        self.assertEqual(view.tiles["wifi"].subtitle.get_text(), "Example Lab - 5G")
        self.assertTrue(view.tiles["wifi"].box.has_css_class("active"))
        self.assertEqual(view.tiles["bluetooth"].subtitle.get_text(), "AirPods")

        # Expand Wi-Fi sub-panel synchronously without spawning real nmcli scans.
        view.wifi_networks = [{
            "ssid": "LockedLab",
            "signal": 72,
            "bars": 3,
            "security": "WPA2",
            "secured": True,
            "in_use": False,
            "device": "wlan0",
        }]
        with patch.object(view, "scan_wifi"):
            view.tiles["wifi"].chevron.emit("clicked")
        self.assertEqual(view.expanded_pane, "wifi")
        self.assertTrue(view.subpanel_revealer.get_visible())

        # Clicking an unsaved secured network opens the inline password prompt instead of a TUI;
        # Escape dismisses the entire transient panel, including the prompt.
        view.on_wifi_row_clicked(None, view.wifi_networks[0])
        self.assertEqual(view.password_ssid, "LockedLab")
        with patch.object(self.w, "close") as close:
            self.assertTrue(view.keypress(None, Gdk.KEY_Escape))
            close.assert_called_once()

        # Switching chevron to Hotspot swaps the single inline sub-panel cleanly.
        with patch.object(view, "poll_connectivity"):
            view.tiles["hotspot"].chevron.emit("clicked")
        self.assertEqual(view.expanded_pane, "hotspot")
        self.assertLessEqual(self.w.get_child().measure(Gtk.Orientation.HORIZONTAL, -1).minimum,
                             quick["WIDTH"])


if __name__ == "__main__":
    unittest.main()
