"""No real credentials, network mutations or package transactions."""
from pathlib import Path
import runpy
import subprocess
import unittest
from unittest.mock import Mock, patch
import xml.etree.ElementTree as ET

import greetd_client as ipc
import soopr_login as login
import soopr_network as network
import soopr_popup as popup
from soopr_ui import Gtk, Gdk, GLib

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
lock = runpy.run_path(str(HERE / "soopr-lock"))
Greeter = runpy.run_path(str(HERE / "soopr-greeter"))["Greeter"]
Spotlight = runpy.run_path(str(HERE / "soopr-spotlight"))["Spotlight"]
QuickSettings = runpy.run_path(str(HERE / "soopr-quick-settings"))["QuickSettings"]


class AuthenticationAndWifiTests(unittest.TestCase):
    def window(self):
        window = Gtk.Window(decorated=False, css_classes=["shell"])
        self.addCleanup(window.destroy)
        return window

    def test_pam_exact_text_and_account_check(self):
        client = Mock(code=7)
        client.authenticate.return_value = True
        password = "  àe\u0301漢字  "
        self.assertTrue(lock["verify_password"](client, "ana", password))
        client.authenticate.assert_called_once_with("ana", password, service="soopr-lock", resetcreds=False)
        for invalid in ("foo\n", "foo\r", "foo\0bar"):
            self.assertFalse(lock["verify_password"](client, "ana", invalid))
        self.assertEqual(client.authenticate.call_count, 1)
        client.authenticate.return_value = False
        self.assertIs(lock["verify_password"](client, "ana", password), False)
        client.code = 4
        self.assertIsNone(lock["verify_password"](client, "ana", password))
        stack = [line.split() for line in (HERE / "soopr-lock.pam").read_text().splitlines()]
        for check in ("auth", "account"):
            self.assertIn([check, "include", "system-auth"], stack)

    def test_frameless_lock_enter_and_refocus_after_error(self):
        window = self.window()
        authenticate = Mock(side_effect=lambda value: captured.append(bytes(value)) or False)
        captured = []
        with patch.object(login, "disk_swap", return_value=False), \
                patch.object(login, "work", lambda task, done: done(task())):
            view = lock["LockScreen"](window, Mock(), authenticate)
            entry = view.prompt.entry
            self.assertEqual(list(view.form), [entry, view.prompt.status])
            self.assertFalse(view.form.has_css_class("glass"))
            self.assertFalse(entry.get_visibility())
            self.assertTrue(entry.get_property("truncate-multiline"))
            entry.set_text("  üñî  ")
            entry.emit("activate")
            authenticate.assert_called_once()
            self.assertEqual(captured, ["  üñî  ".encode()])
            self.assertFalse(any(authenticate.call_args.args[0]))
            view.lock.unlock.assert_not_called()
            self.assertTrue(entry.has_css_class("invalid"))
            self.assertTrue(window.get_focus().is_ancestor(entry))
            authenticate.side_effect = RuntimeError()
            entry.set_text("retry")
            entry.emit("activate")
            self.assertEqual(view.prompt.status.get_text(), "Authentication unavailable")
            view.lock.unlock.assert_not_called()

    def test_frameless_editable_greeter_and_fixed_session(self):
        window = self.window()
        with patch.object(ipc, "human_users", return_value=["primary", "guest"]), \
                patch.object(ipc, "sessions", side_effect=AssertionError("no session picker")):
            view = Greeter(window, {}, preview=True)
        self.assertFalse(view.form.has_css_class("glass"))
        self.assertEqual(list(view.form), [view.manual, view.prompt.entry, view.prompt.status])
        self.assertIsInstance(view.manual, Gtk.Entry)
        self.assertEqual(view.manual.get_text(), "primary")
        self.assertTrue(view.manual.get_editable())
        self.assertTrue(window.get_focus().is_ancestor(view.prompt.entry))
        view.manual.set_text("another")
        view.manual.emit("activate")
        view.prompt.entry.set_text("ä ")
        with patch.object(view.conversation, "submit", return_value=("error", "Try again")) as submit, \
                patch.object(login, "work", lambda task, done: done(task())):
            view.prompt.entry.emit("activate")
            self.assertEqual(submit.call_args.args[:3], ("another", "ä ", ipc.SOOPR_SESSION))
        self.assertEqual(ipc.SOOPR_SESSION.cmd, ("start-soopr",))

    def test_spotlight_hover_and_single_click(self):
        window = self.window()
        with patch.object(GLib, "idle_add"):
            view = Spotlight(window)
        self.assertIn("Click or Enter", view.status.get_text())
        row = list(view.rows)[1]
        self.assertIsInstance(row, Gtk.Button)
        self.assertFalse(row.get_focusable())
        motion = next(c for c in row.observe_controllers() if isinstance(c, Gtk.EventControllerMotion))
        motion.emit("enter", 10., 10.)
        self.assertEqual(view.index, 1)
        self.assertTrue(row.has_css_class("selected"))
        with patch.object(window, "close") as close, patch.object(popup, "spawn") as spawn:
            row.emit("clicked")
            spawn.assert_called_once_with(("soopr-wallpaper-picker",))
            close.assert_called_once()
        view.entry.set_text("#123")
        with patch.object(window, "close"), patch.object(popup, "copy") as copy:
            list(view.rows)[2].emit("clicked")
            copy.assert_called_once_with(view.items[2].text.encode())
            view.keypress(None, Gdk.KEY_Down)
            view.keypress(None, Gdk.KEY_Return)
            self.assertEqual(copy.call_args.args, (view.items[1].text.encode(),))

    def test_polling_and_cached_lists_never_scan(self):
        waybar = (ROOT / "defaults/waybar/config.jsonc").read_text()
        self.assertIn('"exec": "exec sooprctl network --waybar"', waybar)
        self.assertNotIn("rescan", waybar)
        for tool in ("nmcli", "iwctl"):
            calls = []

            def run(cmd, timeout):
                calls.append(cmd)
                return 0, {"wifi": "enabled", "list": "wlan0 connected no",
                           "status": "wlan0:wifi:connected", "show": " Connected network  Lab"}.get(cmd[-1], ""), ""

            for _ in range(3):
                snap = network.query_connectivity_snapshot(run, lambda name: name == tool)
                network.scan_networks(snap, False, run)
            for cmd in calls:
                self.assertNotIn("scan", cmd)
                if "--rescan" in cmd:
                    self.assertEqual(cmd[-2:], ["--rescan", "no"])
            network.scan_networks(snap, True, run)
            self.assertEqual(sum(cmd[-1] in ("scan", "yes") for cmd in calls), 1)

    def test_quick_settings_only_scans_on_open(self):
        view = QuickSettings(self.window(), mode="connectivity", initial_expand="wifi")
        self.addCleanup(view.closed)
        snap = dict(network.empty_snapshot(), wifi_backend="nmcli", wifi_enabled=True, wifi_dev="wlan0")
        with patch.object(view, "scan_wifi") as scan:
            view.apply_connectivity_snapshot(snap)
            scan.assert_called_once_with(rescan=True)
            scan.reset_mock()
            view.apply_connectivity_snapshot(dict(snap, wifi_ssid="New connection"))
            scan.assert_called_once_with(rescan=False)
            view.expand_tile("wifi")
            view.expand_tile("wifi")
            scan.assert_called_with(rescan=True)

    def test_installer_scope_and_fish_greeting(self):
        plan = subprocess.check_output(["bash", ROOT / "install.sh", "--dry-run", "--non-interactive",
                                        "--skip-build", "--update-configs"], text=True, timeout=15)
        for path in ("/etc/pam.d/soopr-lock", "/etc/polkit-1/rules.d/50-soopr-soopy.rules",
                     "/usr/lib/systemd/system/soopr-hotspot.service", "fish/conf.d/soopr.fish",
                     "init --update-configs", "systemd-resolved.service"):
            self.assertIn(path, plan)
        self.assertIn("set -g fish_greeting", (ROOT / "defaults/fish/conf.d/soopr.fish").read_text().splitlines())
        action = ET.parse(HERE / "org.soopr.soopy.policy").find("action")
        self.assertEqual(action.get("id"), "org.soopr.soopy.manage-packages")
        rule = " ".join((HERE / "50-soopr-soopy.rules").read_text().split())
        self.assertIn('if (action.id === "org.soopr.soopy.manage-packages" && subject.active && '
                      'subject.local && subject.isInGroup("wheel")) { return polkit.Result.YES;', rule)
        self.assertEqual(rule.count("polkit.Result.YES"), 1)
