"""Patch 3.2B integration checks. Network, package and service changes are simulated."""
import json
from pathlib import Path
import runpy
import subprocess
import tempfile
import tomllib
import unittest
from unittest.mock import patch

import soopr_network as network
import soopr_ui as ui
from soopr_ui import Gtk
import soopr_wifi as wifi

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
INSTALL = ROOT / "install.sh"
DEFAULTS = ROOT / "defaults"
TEMPLATES = ROOT / "assets/templates"
settings = runpy.run_path(str(HERE / "soopr-settings"), run_name="settings_patch32b")


def descendants(widget):
    for child in widget:
        yield child
        yield from descendants(child)


class SettingsTest(unittest.TestCase):
    def setUp(self):
        self.window = settings["Settings"](None, "swap")
        self.addCleanup(self.window.shutdown)

    def test_shared_surface_switches_and_steppers(self):
        window = self.window
        panel = window.get_child()
        self.assertTrue(panel.has_css_class("panel"))
        self.assertNotIn(".settings.memory", settings["CSS"])
        spins = [w for w in descendants(window.page) if isinstance(w, Gtk.SpinButton)]
        self.assertEqual(len(spins), 3)
        for spin in spins:
            self.assertEqual(spin.get_width_chars(), 6)
            self.assertEqual(spin.get_alignment(), 1)
        for index in (0, 7):
            window.show_page(index)
            self.assertFalse(window.has_css_class("memory"))
            self.assertEqual(window.get_child(), panel)
        for css in (ui.BASE, (TEMPLATES / "gtk4.css.j2").read_text()):
            track = css.split("switch:not(:checked) {")[1].split("}")[0]
            self.assertIn("background: alpha(@window_fg_color", track)
            self.assertIn("border: none", track)
        errors = []
        provider = Gtk.CssProvider()
        provider.connect("parsing-error", lambda *args: errors.append(str(args[-1])))
        provider.load_from_string(ui.FALLBACK + ui.BASE + settings["CSS"])
        self.assertFalse(errors)

    def check_network(self, backend):
        commands = []
        station = ["iwctl", "station", "wlan0"]

        def runner(argv, timeout):
            commands.append(argv)
            if argv[0] == "nmcli":
                if backend == "iwd":
                    return 8, "", "NetworkManager is not running"
                if argv == ["nmcli", "radio", "wifi"]:
                    return 0, "enabled", ""
                if argv[:-1] == network.NM_LIST:
                    return 0, "*:Lab:88:WPA2:wlan0\n:Guest WiFi:49:WPA2:wlan0", ""
                return 0, "", ""
            if argv == ["iwctl", "station", "list"]:
                return 0, "wlan0 connected no", ""
            if argv == station + ["show"]:
                return 0, "Connected network   Lab", ""
            if argv == station + ["get-networks", "rssi-dbms"]:
                return 0, "> Lab psk -5500\nGuest WiFi psk -7500", ""
            return 0, "", ""

        def labels():
            return [w.get_text() for w in descendants(self.window.page) if isinstance(w, Gtk.Label)]

        def button(name):
            return next(w for w in descendants(self.window.page)
                        if isinstance(w, Gtk.Button) and (w.get_label() == name or any(
                            isinstance(c, Gtk.Label) and c.get_text() == name for c in descendants(w))))

        query = network.query_connectivity_snapshot
        scan = network.scan_networks
        with patch.object(self.window, "submit", lambda work, done, **_: done(work())), \
             patch.object(network, "query_connectivity_snapshot",
                          lambda **kw: query(runner, {"nmcli", "iwctl"}.__contains__, **kw)), \
             patch.object(wifi, "scan_networks", lambda s, force: scan(s, force, runner)), \
             patch.object(wifi, "run_cmd", runner):
            self.window.show_page(4)
            self.assertGreaterEqual(labels().count("Lab"), 2)
            self.assertIn("Connected", labels())
            self.assertIn("▂▄▆█", labels())
            self.assertNotIn("Unavailable", labels())
            self.assertNotIn("Browse Networks", labels())
            button("Rescan").emit("clicked")
            button("Guest WiFi").emit("clicked")
            password = next(w for w in descendants(self.window.page) if isinstance(w, Gtk.PasswordEntry))
            password.set_text("masked test")
            button("Connect").emit("clicked")
            button("Disconnect").emit("clicked")
        device = "wlan0" if backend == "iwd" else None
        self.assertIn(network.wifi_connect_argv("Guest WiFi", "masked test", iwd_device=device), commands)
        self.assertIn(station + ["scan"] if device else network.NM_LIST + ["yes"], commands)
        self.assertIn(station + ["disconnect"] if device else ["nmcli", "device", "disconnect", "wlan0"],
                      commands)

    def test_inline_networkmanager(self):
        self.check_network("nmcli")

    def test_inline_iwd_fallback(self):
        self.check_network("iwd")

    def test_unmanaged_wifi_with_running_networkmanager(self):
        def runner(argv, timeout):
            if argv[-2:] == ["device", "status"]:
                return 0, "eth0:ethernet:connected\nwlan0:wifi:unmanaged", ""
            if argv == ["iwctl", "station", "list"]:
                return 0, "wlan0 connected no", ""
            if argv[-1] == "show" and argv[0] == "iwctl":
                return 0, "Connected network   Office", ""
            return 0, "", ""

        snap = network.query_connectivity_snapshot(runner, {"nmcli", "iwctl"}.__contains__)
        self.assertEqual((snap["wifi_backend"], snap["wifi_ssid"]), ("iwd", "Office"))

    def test_bar_attachment_and_opacity(self):
        cfg = tomllib.loads((DEFAULTS / "soopr.toml").read_text())
        rules = {rule.get("match_app_id"): rule for rule in cfg["window_rule"]}
        for app in ("soopr-power", "soopr-quick-settings"):
            rule = rules[f"^{app}$"]
            self.assertEqual((rule["anchor"], rule["blur"], rule["rounding"]), ("top-right", "live", 0))
            self.assertTrue(rule["no_shadow"])
        self.assertNotIn("anchor", rules["^soopr-settings$"])
        self.assertIn("background: @soopr_bar_bg;", ui.BAR_CSS)
        self.assertIn("border-radius: 0 0 20px 20px", ui.BAR_CSS)
        for name in ("soopr-clock", "soopr-power", "soopr-quick-settings"):
            source = (HERE / name).read_text()
            self.assertIn("ui.BAR_CSS", source)
            self.assertIn('"bar-popup"', source)
        for name in ("gtk4", "waybar", "swaync"):
            css = (TEMPLATES / f"{name}.css.j2").read_text()
            self.assertIn("bar_bg_base | alpha(surface_opacity)", css)
        center = json.loads((DEFAULTS / "swaync/config.json").read_text())
        self.assertEqual(center["control-center-margin-top"], 0)
        self.assertTrue(center["control-center-exclusive-zone"])
        self.assertIn("--disk: @cc_button_bg", (DEFAULTS / "swaync/style.css").read_text())
        tooltip = (DEFAULTS / "waybar/style.css").read_text().split("tooltip.background {")[1].split("}")[0]
        for text in ("margin: 0", "background: @bar_bg", "border-top-left-radius: 0",
                     "border-top-right-radius: 0"):
            self.assertIn(text, tooltip)


class InstallerTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.log = self.root / "calls"
        self.env = dict(PATH=f"{self.root}:/usr/bin", HOME=tmp.name, SOOPR_NO_GUM="1",
                        LOG=str(self.log), NO_COLOR="1")
        (self.root / "Cargo.toml").write_bytes((INSTALL.parent / "Cargo.toml").read_bytes())
        helpers = self.root / "helpers"
        self.functions = 'source "$HOME/helpers"\n'
        helpers.write_text(INSTALL.read_text().split("\ndetect_hardware\n", 1)[0] + """
USE_TUI=1
run_as_target_user() { "$@"; }
""")
        self.mock("sudo", 'exec "$@"')
        for name in ("pacman", "systemctl", "NetworkManager", "nmcli", "iwctl", "curl", "fish"):
            self.mock(name, "exit 1")

    def mock(self, name, body):
        script = self.root / name
        script.write_text(f'#!/bin/bash\necho "{name} $*" >> "$LOG"\n{body}\n')
        script.chmod(0o755)

    def shell(self, code, data=""):
        return subprocess.run(["bash", "-c", self.functions + code], env=self.env, input=data,
                              capture_output=True, text=True, check=True, timeout=10)

    def test_syntax_and_dry_run(self):
        subprocess.run(["bash", "-n", INSTALL], check=True)
        result = subprocess.run(["bash", INSTALL, "--dry-run", "--non-interactive", "--skip-build"],
                                env=self.env, capture_output=True, text=True, check=True, timeout=10)
        for item in ("networkmanager", "wpa_supplicant", "dnsmasq", "7zip", "unzip", "fish",
                     "systemctl enable --now NetworkManager.service", "soopr_network.py", "soopr_wifi.py"):
            self.assertIn(item, result.stdout)
        self.assertFalse(self.log.exists())

    def test_offline_skips_optional_packages(self):
        self.mock("pacman", "exit 0")
        result = self.shell("prepare_internet; ARCH_PACKAGES=(mesa); install_packages", "n\n")
        self.assertIn("Continuing offline", result.stderr)
        self.assertIn("pacman -S --needed --noconfirm mesa", self.log.read_text())
        self.assertNotIn("appstream", self.log.read_text())

    def test_picker_uses_cached_list_and_native_secret_prompts(self):
        self.mock("curl", 'test -f "$HOME/online"')
        for backend in ("nmcli", "iwctl"):
            with self.subTest(backend=backend):
                self.log.write_text("")
                (self.root / "online").unlink(missing_ok=True)
                self.mock("nmcli", """
case "$*" in
  *"device status") echo wifi:disconnected ;;
  *"wifi list --rescan no") printf 'Lab: West\\nLab: West\\n' ;;
  "--ask device wifi connect Lab: West") touch "$HOME/online" ;;
esac""" if backend == "nmcli" else "exit 8")
                self.mock("iwctl", """
case "$*" in
  "station list") echo wlan0 disconnected no ;;
  *get-networks*) echo '   Lab: West    psk    -4900' ;;
  "station wlan0 connect Lab: West") touch "$HOME/online" ;;
esac""")
                result = self.shell("prepare_internet; test $OFFLINE = 0", "y\n1\n")
                self.assertIn("Internet access verified", result.stdout)
                calls = self.log.read_text()
                self.assertEqual(calls.count("curl "), 2)
                self.assertIn("wifi rescan" if backend == "nmcli" else "wlan0 scan", calls)
                self.assertIn("nmcli --ask device wifi connect Lab: West" if backend == "nmcli"
                              else "iwctl station wlan0 connect Lab: West", calls)

    def test_slow_scan_does_not_block_refresh_or_overlap(self):
        self.mock("nmcli", """
case "$*" in
  *"device status") echo wifi:disconnected ;;
  *"wifi list --rescan no") echo Lab ;;
  *"wifi rescan") sleep 4 ;;
esac""")
        self.shell('wifi_picker < <(sleep 3.4; printf q) || test $? = 1')
        calls = self.log.read_text()
        self.assertEqual(calls.count("wifi rescan"), 1)
        self.assertGreaterEqual(calls.count("wifi list --rescan no"), 3)

    def test_iwd_is_stopped_only_for_ready_independent_networkmanager(self):
        self.mock("systemctl", "exit 0")
        self.mock("nmcli", 'echo "wifi:disconnected"')
        self.mock("iwctl", 'echo "wlan0 ${STATE:-disconnected} no"')
        self.mock("NetworkManager", 'echo "wifi.backend=${BACKEND:-wpa_supplicant}"')
        for options, expected in [("", "disable --now iwd.service"), ("BACKEND=iwd", ""),
                                  ("STATE=connected", "disable iwd.service")]:
            self.log.write_text("")
            self.shell(options + " setup_networkmanager")
            calls = self.log.read_text()
            self.assertIn("enable --now NetworkManager.service", calls)
            self.assertEqual("disable" in calls, bool(expected))
            self.assertIn(expected, calls)
        self.mock("nmcli", "exit 8")
        self.log.write_text("")
        self.shell("setup_networkmanager || true; SKIP_DEPS=1 setup_networkmanager")
        self.assertNotIn("disable", self.log.read_text())
        self.assertEqual(sum(line.startswith("systemctl enable") for line in self.log.read_text().splitlines()), 1)

    def test_nm_owns_wlan0_and_only_repairs_unconfigured_dns(self):
        self.mock("systemctl", "exit 0")
        self.mock("NetworkManager", 'echo "wifi.backend=wpa_supplicant"')
        self.mock("nmcli", 'echo "wlan0:wifi:connected"')
        self.mock("iwctl", 'echo "wlan0 connected no"')
        self.shell("setup_networkmanager")
        self.assertIn("disable --now iwd.service", self.log.read_text())
        source = self.root / "nm-dns"
        source.write_text("nameserver 192.0.2.1\n")
        resolv = self.root / "resolv.conf"
        setup = 'setup_network_dns "" "$HOME/resolv.conf" "$HOME/nm-dns"'
        self.shell(setup)
        self.assertEqual(resolv.resolve(), source)
        resolv.unlink()
        resolv.write_text("nameserver 192.0.2.2\n")
        self.shell(setup)
        self.assertEqual(resolv.read_text(), "nameserver 192.0.2.2\n")
        self.mock("systemctl", '[[ $1 == enable ]]')
        resolv.write_text("nameserver 127.0.0.53\n")
        self.shell(setup)
        self.assertIn("enable --now systemd-resolved.service", self.log.read_text())

    def test_kitty_preserves_user_preferences(self):
        kitty = self.root / ".config/kitty/kitty.conf"
        zsh = self.root / ".zshrc"
        zsh.write_text("existing")
        setup = 'SHARE_DIR="$PWD"; setup_kitty; setup_kitty'
        self.shell(f'cd "{ROOT}"; ' + setup)
        snippet = kitty.with_name("soopr-shell.conf")
        self.assertEqual(snippet.read_text(), f"shell {self.root}/fish\n")
        snippet.unlink()
        kitty.write_text("shell /bin/zsh\n")
        self.shell(f'cd "{ROOT}"; ' + setup)
        self.assertFalse(snippet.exists())
        self.assertEqual(kitty.read_text(), "shell /bin/zsh\n")
        self.assertEqual(zsh.read_text(), "existing")
