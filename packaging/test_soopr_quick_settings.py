"""Quick Settings and signal-driven Waybar integrations, on a GTK 4 display."""
import json
from pathlib import Path
import runpy
import subprocess
import tomllib
import unittest
from unittest.mock import patch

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
            "Battery health": "91.3%", "Cycle count": "240",
        }))
        data.update(status="Discharging", seconds=14, percent=42)
        level, status, rows = details(data)
        self.assertEqual((level, status, rows["Time remaining"]), ("42%", "Discharging", "1 min"))
        data.update(status="Plugged in", watts=0, cycles=0)
        self.assertEqual(details(data)[2], {
            "Power": "0.00 W", "Battery health": "91.3%", "Cycle count": "0"})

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

    def test_waybar_and_popup_defaults(self):
        source = (DEFAULTS / "waybar/config.jsonc").read_text()
        bar = json.loads("\n".join(s for s in source.splitlines() if not s.lstrip().startswith("//")))
        self.assertEqual(bar["modules-right"][-3:], ["custom/caffeine", "custom/battery", "custom/power"])
        battery, cup = bar["custom/battery"], bar["custom/caffeine"]
        self.assertNotIn("interval", battery)
        self.assertIn("sooprctl battery --waybar", battery["exec"])
        self.assertEqual(battery["on-click"], "soopr-quick-settings")
        self.assertEqual((cup["interval"], cup["signal"]), ("once", 10))
        self.assertEqual(cup["on-click"], "sooprctl caffeine toggle")
        self.assertEqual(cup["exec"], "sooprctl caffeine status --waybar")
        cfg = tomllib.loads((DEFAULTS / "soopr.toml").read_text())
        rules = {r.get("match_app_id"): r for r in cfg["window_rule"]}
        self.assertEqual(rules["^soopr-quick-settings$"],
                         dict(rules["^soopr-power$"], match_app_id="^soopr-quick-settings$"))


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


if __name__ == "__main__":
    unittest.main()
