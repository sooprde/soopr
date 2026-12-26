"""Patch 3.4B. No real privilege, radio, firewall or desktop preference changes."""
import gc
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import time
import unittest
from unittest.mock import Mock, patch
import xml.etree.ElementTree as ET

import soopr_network as net
import soopr_ui as ui
from soopr_ui import Gtk
import soopr_wifi as wifi

HERE = Path(__file__).resolve().parent
settings = runpy.run_path(str(HERE / "soopr-settings"), run_name="settings34")
monitor = runpy.run_path(str(HERE / "soopr-sysmon"), run_name="sysmon34")
helper = runpy.run_path(str(HERE / "soopr-hotspot-helper"))
CAPS = """Wiphy phy0
    * 5180.0 MHz [36] (22.0 dBm)
    valid interface combinations:
      * #{ managed, P2P-client } <= 2, #{ P2P-GO } <= 1,
        total <= 3, #channels <= 2
      * #{ managed, P2P-client } <= 2, #{ AP } <= 1, #{ P2P-device } <= 1,
        total <= 3, #channels <= 1
"""
INFO = """Interface wlan0
    addr 02:11:22:33:44:55
    type managed
    wiphy 0
    channel 36 (5180 MHz), width: 80 MHz
"""
LINK = "Connected to 00:11:22:33:44:55\n  freq: 5180"


def children(widget):
    for child in widget:
        yield child
        yield from children(child)


class Desktop(unittest.TestCase):
    def test_default_apps(self):
        with patch.dict(settings["Settings"].read_config.__globals__, CONFIG=HERE.parent / "defaults/soopr.toml"):
            window = settings["Settings"](None)
        self.addCleanup(window.shutdown)
        run = Mock(return_value="soopr-files.desktop")
        with patch.dict(window.change.__globals__, run=run), patch("shutil.which", return_value="/bin/app"), \
                patch.object(window, "submit", lambda task, done, **kw: done(task())):
            window.show_page(0)
            selectors = [w for w in children(window.page) if isinstance(w, Gtk.DropDown)]
            for selector in selectors:
                selector.set_selected(1)
        run.assert_any_call("xdg-mime", "default", "org.kde.dolphin.desktop", "inode/directory")
        for key, value in (("file_manager", "dolphin"), ("file_picker", "gtk")):
            run.assert_any_call("sooprctl", "set-config", "default_apps." + key, json.dumps(value),
                                "--persist", timeout=4)

    def test_native_picker_and_modal_return(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(ui.Gio.Subprocess, "new") as spawn:
            parent = Gtk.Window()
            done = Mock()
            ui.pick_path(parent, "image", "Choose Wallpaper", done, Path(tmp) / "missing", tmp)
            self.assertEqual(spawn.call_args.args[0],
                             ["soopr-files", "--pick-image", "--title", "Choose Wallpaper", "--start-dir", tmp])
            self.assertFalse(parent.get_sensitive())
            proc = spawn.return_value
            proc.communicate_utf8_finish.return_value = True, "/a b.png\n", None
            proc.communicate_utf8_async.call_args.args[-1](proc, None)
            done.assert_called_once_with(Path("/a b.png"), None)
            self.assertTrue(parent.get_sensitive())
            parent.destroy()

    def test_bt_scan_actions_and_inline_list(self):
        mac = "AA:BB:CC:DD:EE:FF"
        records = {"devices Paired": f"Device {mac} Keyboard",
                   "devices": f"Device {mac} Keyboard\nDevice 00:11:22:33:44:55 Phone",
                   "info " + mac: "Alias: Keys\nIcon: input-keyboard\nConnected: yes"}
        runner = Mock(side_effect=lambda argv, timeout: (0, records.get(" ".join(argv[1:]), ""), ""))
        devices, error = net.bluetooth_devices(True, runner)
        self.assertFalse(error)
        self.assertEqual(devices[0]["icon"], "input-keyboard")
        self.assertTrue(devices[0]["paired"])
        runner.assert_any_call(["bluetoothctl", "--timeout", "6", "scan", "on"], timeout=8)
        for action in ("pair", "remove", "disconnect"):
            net.bluetooth_action(action, mac, runner)
        self.assertEqual([call.args[0][-2] for call in runner.call_args_list[-5:]],
                         ["pair", "trust", "connect", "remove", "disconnect"])
        window = settings["Settings"](None)
        self.addCleanup(window.shutdown)
        state = dict(net.empty_snapshot(), bt_powered=True, bt_available=True)
        with patch.object(window, "submit", lambda work, done, **kw: done(work())), \
                patch.object(net, "query_connectivity_snapshot", return_value=state), \
                patch.object(net, "bluetooth_devices", return_value=(devices, "")):
            window.show_page(4)
            names = [c.get_text() for c in children(window.page) if isinstance(c, Gtk.Label)]
            self.assertLess(names.index("Wi-Fi Networks"), names.index("Bluetooth Devices"))
            for name in ("Scan", "Keys", "Connected", "Disconnect", "Remove", "Phone", "Pair"):
                self.assertIn(name, names)

    def test_switch_and_steppers(self):
        for css in (ui.BASE, (HERE.parent / "assets/templates/gtk4.css.j2").read_text()):
            reset = css.split("switch, switch:checked, switch > slider, switch:checked > slider {")[1].split("}")[0]
            for prop in ("border", "outline", "box-shadow"):
                self.assertIn(prop + ": none", reset)
            self.assertIn("switch:checked > slider { background: white", css)
        window = settings["Settings"](None, "swap")
        self.addCleanup(window.shutdown)
        buttons = [b for spin in children(window.page) if isinstance(spin, Gtk.SpinButton)
                   for b in spin if isinstance(b, Gtk.Button)]
        self.assertEqual(len(buttons), 6)
        for child in buttons:
            self.assertEqual((child.get_valign(), child.get_halign()), (Gtk.Align.CENTER, Gtk.Align.CENTER))
            self.assertFalse(child.get_hexpand() or child.get_vexpand())
        self.assertIn("min-width: 28px; min-height: 28px; padding: 0; border-radius: 9999px", ui.BASE)

    def test_monitor_focus_loss_releases_popup(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(ui, "bar_position", return_value="left"):
            window = monitor["Monitor"](None, theme=Path(tmp), polling=False)
            try:
                self.assertTrue(window.has_css_class("panel-left"))
                with patch.object(window, "get_mapped", return_value=True), \
                        patch.object(window, "is_active", return_value=False), \
                        patch.object(window, "close", side_effect=window.shutdown) as close, \
                        patch.object(ui.GLib, "timeout_add", return_value=0) as timer:
                    window.notify("is-active")
                    timer.call_args.args[1]()
                    close.assert_called_once()
                    self.assertTrue(window.closed)
                    self.assertTrue(window.watch.is_cancelled())
            finally:
                window.shutdown()
                window.destroy()

    def test_monitor_graph_refresh_keeps_native_scroll_position(self):
        performance = monitor["Performance"]()
        sample = monitor["Sampler"]().sample("Performance")
        scroller = performance.widget
        adj = scroller.get_vadjustment()
        performance.update(sample)
        scroller.allocate(690, 320, -1, None)
        adj.set_value(74)
        for usage in (0, 100, 2):
            performance.update(dict(sample, cpu={"cpu": usage}))
            scroller.allocate(690, 320, -1, None)
            self.assertEqual(adj.get_value(), 74)
        for control in scroller.observe_controllers():
            if isinstance(control, Gtk.EventControllerScroll):
                self.assertFalse(control.get_flags() & Gtk.EventControllerScrollFlags.KINETIC)

    def test_five_minute_charts_and_live_append(self):
        now = int(time.time() * 1000)
        samples = [dict(timestamp_ms=now - i * 1000, cpu_percent=i % 80, ram_used_bytes=3,
                        ram_cached_bytes=2, ram_free_bytes=5, gpu_busy_percent=51,
                        cpu_temp_c=56.75, gpu_temp_c=46.25,
                        disk_read_bytes_per_sec=i, disk_write_bytes_per_sec=21,
                        net_rx_bytes_per_sec=23, net_tx_bytes_per_sec=99) for i in reversed(range(310))]
        with patch("time.time", return_value=now / 1000), \
                patch("subprocess.check_output", return_value=json.dumps(samples)) as command:
            history = monitor["sysmon_history"]()
        self.assertEqual(command.call_args.args[0], ["sooprctl", "sysmon", "history", "--json"])
        perf = monitor["Performance"]()
        sampler = monitor["Sampler"]()
        perf.update(dict(sampler.sample("Performance"), history=history))
        for key, point in dict(cpu=(0,), memory=(30,), disk=(0, 21), network=(23, 99), gpu=(51,),
                               temperature=(56.75, 46.25)).items():
            self.assertEqual(len(perf.charts[key].data), 300)
            self.assertEqual(perf.charts[key].data[-1], point)
        perf.update(dict(sampler.sample("Performance"), gpu_busy=63, cpu_temp_c=62.4, gpu_temp_c=None))
        self.assertEqual(perf.charts["temperature"].data[-1], (62.4, None))
        self.assertIn("62 °C", perf.stats["cpu_temp"].get_text())
        self.assertIn("—", perf.stats["gpu_temp"].get_text())
        self.assertEqual(len(perf.charts["temperature"].data), 300)
        chart = perf.charts["temperature"]
        import cairo
        surface = cairo.ImageSurface(cairo.FORMAT_ARGB32, 320, 76)
        chart.paint(chart, cairo.Context(surface), 320, 76)
        self.assertTrue(any(surface.get_data()))
        self.assertEqual(perf.charts["gpu"].data[-1], (63,))
        self.assertEqual(len(perf.charts["disk"].data), 300)
        with patch("subprocess.check_output", side_effect=FileNotFoundError):
            self.assertEqual(monitor["sysmon_history"](), [])


class Hotspot(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.ap = self.root / "ap0"
        self.forward = self.root / "forward"
        self.forward.write_text("0")
        self.calls = []

        def run(*args, **kwargs):
            self.calls.append(args)
            if "interface" in args:
                self.ap.mkdir()
                (self.ap / "ifindex").write_text("72")
            return {"info": INFO, "link": LINK, "list": CAPS, "default": "default via x dev wlan0",
                    "tables": "table inet soopr_hotspot"}.get(args[-1], "")

        self.launch = Mock(side_effect=lambda state, argv: state.update({argv[0]: [os.getpid(), "123"]}))
        self.kill = Mock()
        self.enterContext(patch.dict(helper["start"].__globals__, ROOT=self.root, AP=self.ap,
                                     FORWARD=self.forward, terminate=self.kill, run=run, launch=self.launch))
        self.enterContext(patch.object(net, "HOTSPOT", self.root))
        self.enterContext(patch.object(net, "SESSION", self.root / "session"))

    def test_channel_selection(self):
        plan = helper["radio_plan"]
        self.assertEqual(plan(CAPS, INFO, LINK), ("a", 36))
        self.assertEqual(plan(CAPS, INFO, "Not connected."), ("g", 6))
        self.assertEqual(plan(CAPS.replace("#channels <= 1", "#channels <= 2"), INFO, LINK), ("g", 6))
        for flags in ("no IR", "DFS", "radar detection"):
            with self.assertRaisesRegex(RuntimeError, "2.4 GHz"):
                plan(CAPS.replace("22.0 dBm", flags), INFO, LINK)
        with self.assertRaises(helper["SingleInterface"]):
            plan(CAPS.replace("#{ AP }", "#{ monitor }"), INFO, LINK)
        with self.assertRaisesRegex(RuntimeError, "Cannot determine"):
            plan("", INFO, LINK)
        shared = "valid interface combinations:\n * #{ managed, AP } <= 1, total <= 2, #channels <= 1"
        with self.assertRaises(helper["SingleInterface"]):
            helper["channel_limit"](shared)

    def test_validation_and_local_mac(self):
        for address in ("00:11:22:33:44:55", "02:11:22:33:44:55"):
            derived = helper["derive_mac"](address)
            self.assertNotEqual(derived, address)
            self.assertEqual(int(derived[:2], 16) & 3, 2)
        validate = helper["validate"]
        validate("wlan0", "x" * 32, "y" * 63)
        for dev, ssid, psk in (("w;ls", "A", "p"*8), ("ap0", "A", "p"*8), ("w", "", "p"*8),
                               ("w", "x"*33, "p"*8), ("w", "A", "p"*7), ("w", "A", "p"*64),
                               ("w", "A", "pass\nword"), ("w", "A\nB", "password")):
            with self.assertRaises(ValueError):
                validate(dev, ssid, psk)
        with self.assertRaises(ValueError):
            helper["nft_rules"]('wlan0" drop')

    def test_isolated_start_status_stop(self):
        helper["start"]("wlan0", "Study", "password")
        conf = (self.root / "hostapd.conf").read_text()
        for line in ("interface=ap0", "wpa=2", "rsn_pairwise=CCMP", "hw_mode=a", "channel=36"):
            self.assertIn(line, conf)
        self.assertEqual(self.launch.call_args_list[0].args[1], ["hostapd", str(self.root / "hostapd.conf")])
        dns = self.launch.call_args_list[1].args[1]
        for arg in ("--interface=ap0", "--bind-interfaces", "--dhcp-range=10.42.0.10,10.42.0.200,12h"):
            self.assertIn(arg, dns)
        self.assertIn(("nmcli", "device", "set", "ap0", "managed", "no"), self.calls)
        self.assertIn(("ip", "address", "add", "10.42.0.1/24", "dev", "ap0"), self.calls)
        self.assertIn(("nft", "-f", "-"), self.calls)
        self.assertIn('oifname "wlan0" ip saddr 10.42.0.0/24 masquerade', helper["nft_rules"]("wlan0"))
        self.assertEqual(self.forward.read_text().strip(), "1")
        self.assertNotIn("password", (self.root / "state").read_text())
        snap = dict(net.empty_snapshot(), wifi_connected=True, wifi_ssid="Lab")
        (self.root / "leases").write_text("0 a b\n0 c d\n1 expired device\n")
        net.hotspot_status(snap)
        self.assertEqual(snap["wifi_ssid"], "Lab")
        self.assertIn("Sharing active Wi-Fi (concurrent AP) · Study · 5 GHz ch 36 · 2 clients",
                      snap["hotspot_detail"])
        helper["stop"](json.loads((self.root / "state").read_text()))
        self.assertEqual(self.kill.call_count, 2)
        self.assertIn(("nft", "delete", "table", "inet", "soopr_hotspot"), self.calls)
        self.assertIn(("iw", "dev", "ap0", "del"), self.calls)
        self.assertEqual(self.forward.read_text().strip(), "0")
        self.assertFalse((self.root / "hostapd.conf").exists())

    def test_failed_start_rolls_back_only_own_resources(self):
        self.launch.side_effect = RuntimeError("radio busy")
        with self.assertRaisesRegex(RuntimeError, "radio busy"):
            helper["start"]("wlan0", "A", "password")
        self.assertIn(("iw", "dev", "ap0", "del"), self.calls)
        self.assertNotIn(("nft", "delete", "table", "inet", "soopr_hotspot"), self.calls)
        self.assertFalse((self.root / "state").exists())

    def test_interrupted_creation_and_stale_table_recovery(self):
        self.ap.mkdir()
        (self.ap / "ifindex").write_text("72")
        (self.ap / "address").write_text("02:11:22:33:44:55")
        helper["cleanup"]()
        self.assertIn(("nft", "delete", "table", "inet", "soopr_hotspot"), self.calls)
        self.assertNotIn(("iw", "dev", "ap0", "del"), self.calls)
        helper["save"]({"ap_mac": "02:11:22:33:44:55", "forward": True})
        helper["cleanup"]()
        self.assertIn(("iw", "dev", "ap0", "del"), self.calls)
        self.assertFalse((self.root / "state").exists())
        self.calls.clear()
        (self.ap / "ifalias").write_text("soopr-hotspot")
        helper["cleanup"]()
        self.assertIn(("iw", "dev", "ap0", "del"), self.calls)
        unit = (HERE / "soopr-hotspot.service").read_text()
        for stage in ("ExecStartPre", "ExecStopPost"):
            self.assertIn(f"{stage}={net.HELPER} cleanup", unit)
        self.assertNotIn("flush ruleset", helper["nft_rules"]("wlan0"))

    def test_service_reports_daemon_failure_and_releases_watchers(self):
        payload = dict(dev="wlan0", ssid="Lab", password="password", uid="")
        (self.root / "request").write_text(json.dumps(payload))
        process = Mock(wraps=os, environ={"NOTIFY_SOCKET": "/run/systemd/notify"})
        process.pidfd_open.side_effect = [51, 52]
        process.close = Mock()
        with patch("socket.socket") as sock, patch("select.select", return_value=([52], [], [])), \
                patch.dict(helper["serve"].__globals__, os=process, birth=lambda _: "123"):
            with self.assertRaisesRegex(RuntimeError, "daemon exited"):
                helper["serve"]()
            sock.return_value.__enter__.return_value.sendall.assert_called_once_with(b"READY=1")
            self.assertEqual([call.args[0] for call in process.close.call_args_list], [51, 52])
        self.assertFalse((self.root / "request").exists())
        helper["cleanup"]()
        self.assertEqual(self.kill.call_count, 2)
        self.assertEqual(self.forward.read_text().strip(), "0")

    def test_reused_pid_and_interface_are_untouched(self):
        with patch("os.pidfd_open", return_value=1234), patch("os.close"), \
                patch("signal.pidfd_send_signal") as send:
            helper["terminate"](os.getpid(), "different-start-time")
            send.assert_not_called()
        self.ap.mkdir()
        (self.ap / "ifindex").write_text("88")
        helper["stop"]({"ap": "72"})
        self.assertNotIn(("iw", "dev", "ap0", "del"), self.calls)

    def test_disabled_forwarding_is_restored_only_if_changed(self):
        self.forward.write_text("1")
        helper["start"]("wlan0", "A", "password")
        helper["stop"](json.loads((self.root / "state").read_text()))
        self.assertEqual(self.forward.read_text(), "1")

    def test_error_and_explicit_fallback(self):
        state = dict(net.empty_snapshot(), nm_available=True, wifi_enabled=True, wifi_conn="Lab",
                     wifi_dev="wlan0", hotspot_hint="")
        host = Mock(conn_state=state)
        host.snapshot.return_value = state
        host.run_async.side_effect = lambda task, done: done(task())
        panel = wifi.HotspotPanel(host, Mock())
        with patch("subprocess.run", return_value=Mock(returncode=1, stdout="", stderr="hostapd: radio busy")) as cmd:
            panel.toggle()
            self.assertEqual(panel.subtitle(), "hostapd: radio busy")
            self.assertFalse(panel.busy)
            self.assertNotIn(panel.password, str(cmd.call_args.args))
            panel.toggle(single=True)
            cmd.assert_called_once()
            cmd.return_value.returncode = 3
            cmd.return_value.stderr = "No STA+AP support"
            panel.toggle()
            self.assertIn("pauses client Wi-Fi", panel.subtitle())
        runner = Mock(return_value=(0, "", ""))
        net.toggle_hotspot(state, "Share", "password", single=True, runner=runner)
        runner.assert_called_once_with(["nmcli", "device", "wifi", "hotspot", "ifname", "wlan0",
                                        "band", "bg", "channel", "6", "ssid", "Share"], timeout=20)
        state.update(hotspot_active=True, hotspot_conn="Hotspot", hotspot_ssid="Share")
        net.toggle_hotspot(state, "Share", "", runner=runner)
        runner.assert_called_with(["nmcli", "connection", "up", "id", "Lab"], timeout=20)

    def test_install(self):
        policy = ET.parse(HERE / "org.soopr.hotspot.policy")
        self.assertEqual(policy.findtext(".//annotate"), net.HELPER)
        self.assertEqual(policy.findtext(".//allow_active"), "auth_admin")
        self.assertIn("unmanaged-devices=interface-name:ap0", (HERE / "90-soopr-hotspot.conf").read_text())
        log = subprocess.check_output(["bash", HERE.parent / "install.sh", "--dry-run",
                                       "--non-interactive", "--skip-build"], text=True)
        for part in ("hostapd", "dnsmasq", "iw", "nftables", net.HELPER, "org.soopr.hotspot.policy",
                     "/etc/NetworkManager/conf.d/90-soopr-hotspot.conf", "soopr-sysmon"):
            self.assertIn(part, log)


class FirstRunTests(unittest.TestCase):
    @unittest.skipUnless(monitor["Gdk"].Display.get_default(), "requires GTK display")
    def test_live_process_cells(self):
        page = monitor["Processes"](None)
        window = Gtk.Window(child=page.widget)
        self.addCleanup(window.destroy)

        def sample(values):
            rows = [monitor["Process"](pid, name, "S", 1, 1, start, 0, ram, cpu)
                    for pid, name, start, ram, cpu in values]
            page.tasks = {p.identity: p for p in rows}
            page.refresh()
            page.widget.allocate(740, 500, -1, None)
            gc.collect()

        def displayed():
            return [int(w.cells[1].get_text()) for w in sorted(page.bound, key=lambda w: w.index)]

        sample([(3, "abc", 1, 0, 99), (2, "abc", 1, 10, 2), (1, "xyz", 1, 10, 1)])
        self.assertEqual(displayed(), [3, 2, 1])
        page.selection.set_selected(0)
        page.headers["rss"].emit("clicked")
        self.assertEqual(displayed(), [1, 2, 3])
        self.assertEqual(page.selection.get_selected(), 2)
        page.headers["rss"].emit("clicked")
        self.assertEqual(displayed(), [3, 1, 2])
        page.search.set_text("abc")
        sample([(3, "abc", 1, 30, 1), (2, "abc", 1, 20, 2), (1, "xyz", 1, 5, 7)])
        self.assertEqual(displayed(), [2, 3])
        page.headers["cpu"].emit("clicked")
        sample([(3, "abc", 1, 30, 8), (4, "abc", 1, 0, 3)])
        self.assertEqual(displayed(), [3, 4])
        self.assertIs(page.current, page.tasks[(3, 1)])
        sample([(3, "abc", 2, 30, 8)])
        self.assertIsNone(page.current)
        for button in (page.pause, page.kill, page.end):
            self.assertFalse(button.get_sensitive())

    def test_startup_ownership_and_legacy_agent(self):
        stock = (HERE.parent / "defaults/soopr.toml").read_text()
        with tempfile.TemporaryDirectory() as root:
            files = monitor["StartupFiles"](Path(root), [])
            files.config.parent.mkdir()
            for source in (stock, stock.replace("    # soopr-session\n", "")):
                files.config.write_text(source)
                self.assertEqual([r.name for r in files.list()], ["Update Checker"])
                files.add("if", 'sh -c "echo polkit"')
                files.add("Custom bar", "waybar --config custom")
                rows = files.list()
                self.assertEqual([r.name for r in rows], ["Custom bar", "if", "Update Checker"])
                original = files.text()
                for i in range(3):
                    files.toggle(files.list()[i])
                    self.assertEqual([r.enabled for r in files.list()], [j != i for j in range(3)])
                    files.toggle(files.list()[i])
                self.assertEqual(files.text(), original)
