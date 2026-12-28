"""Run with python3 packaging/test_soopr_clock.py under a GTK 4 display."""
from datetime import date, datetime
import json
from pathlib import Path
import runpy
import tempfile
import time
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
settings = runpy.run_path(str(HERE / "soopr-settings"), run_name="soopr_settings")
clock = runpy.run_path(str(HERE / "soopr-clock"), run_name="soopr_clock")
Gtk, GLib, Gdk = (clock[k] for k in ("Gtk", "GLib", "Gdk"))


def parse_default(source):
    return json.loads("\n".join(line for line in source.splitlines()
                                if not line.lstrip().startswith("//")))


class WaybarTest(unittest.TestCase):
    def test_formats_and_reload(self):
        default = (HERE.parent / "defaults/waybar/config.jsonc").read_text()
        self.assertEqual(parse_default(default)["custom/clock"], {
            "exec": "exec soopr-clock --waybar 12", "return-type": "json", "restart-interval": 2,
            "exec-on-event": False, "escape": True, "tooltip": True, "on-click": "soopr-clock",
        })
        sync = settings["sync_waybar_clock"]
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "waybar/config.jsonc"
            path.parent.mkdir()
            path.write_text(default)
            config = Path(root) / "soopr.toml"
            snapshots = []

            def reload(*args, **kwargs):
                self.assertIn("-USR2", args)
                snapshots.append(parse_default(path.read_text()))

            with patch.dict(sync.__globals__, CONFIG=config, run=reload), \
                    patch.object(GLib, "get_user_config_dir", return_value=root):
                for full, seconds, bar, detail in [
                    (True, False, "%H:%M", "%H:%M:%S"),
                    (True, True, "%H:%M:%S", "%H:%M:%S"),
                    (False, True, "%I:%M:%S %p", "%I:%M:%S %p"),
                    (False, False, "%I:%M %p", "%I:%M:%S %p"),
                ]:
                    config.write_text(f"[clock]\nuse_24h={str(full).lower()}\n"
                                      f"show_seconds={str(seconds).lower()}\n")
                    sync()
                    module = snapshots[-1]["custom/clock"]
                    mode = "24" if full else "12"
                    self.assertEqual(module["exec"], "exec soopr-clock --waybar " + mode +
                                     (" --seconds" if seconds else ""))
                    now = datetime(2027, 1, 1, 21, 23, 56)
                    data = clock["waybar_text"](now, mode, seconds)
                    self.assertEqual(data["text"], now.strftime("%a " + bar))
                    self.assertEqual(data["tooltip"], now.strftime("%A, %d %B %Y\n" + detail))
                    self.assertEqual(clock["waybar_text"](now, "left", False)["text"], "21\n23")
            self.assertEqual(path.read_text(), default)

    def test_legacy_calendar(self):
        old = '''{"clock": {"calendar": {}, "actions": {"on-scroll-up": "shift_up"},
                   "tooltip-format": "{calendar}"}, "custom/link": {"format":"https://example.org"}}'''
        updated = json.loads(settings["waybar_clock"](old, True, False))
        self.assertNotIn("calendar", updated["clock"])
        self.assertNotIn("actions", updated["clock"])
        self.assertEqual(updated["custom/link"]["format"], "https://example.org")


def wait_for(predicate):
    deadline = time.monotonic() + 2
    context = GLib.MainContext.default()
    while not predicate() and time.monotonic() < deadline:
        context.iteration(False)
        time.sleep(.001)
    return predicate()


class PopupTest(unittest.TestCase):
    def test_popup(self):
        app = Gtk.Application(flags=clock["Gio"].ApplicationFlags.NON_UNIQUE)
        app.register()
        # Keep the baseline independent of the desktop's saved animation scale.
        root = self.enterContext(tempfile.TemporaryDirectory())
        config = Path(root) / "soopr/soopr.toml"
        config.parent.mkdir()
        with patch.object(GLib, "get_user_config_dir", return_value=root), \
                patch.dict(clock["Clock"].__init__.__globals__, CONFIG=config):
            window = clock["Clock"](app)
        self.addCleanup(window.close)
        window.present()
        self.assertTrue(wait_for(lambda: window.is_active() and window.get_width() > 0))
        self.assertEqual((window.get_width(), window.get_height()), (356, 396))
        self.assertEqual(window.stack.get_visible_child_name(), "calendar")
        window.month = date(2026, 12, 1)
        window.pick(date(2026, 12, 16))
        self.assertIn("51", window.info.get_text())
        window.move_month(1)
        self.assertEqual(window.month, date(2027, 1, 1))
        window.go_today()
        self.assertEqual(window.selected, date.today())
        window.key_pressed(None, Gdk.KEY_Right)
        self.assertEqual(window.stack.get_visible_child_name(), "clock")
        self.assertEqual(window.stack.get_transition_duration(), 260)
        self.assertTrue(wait_for(lambda: window.dial.get_height() > 0 and
                                 not window.stack.get_transition_running()))
        self.assertGreaterEqual(window.dial.get_height(), 128)
        config.write_text("[animations]\nduration_scale = 8.0\n")
        self.assertTrue(wait_for(lambda: window.stack.get_transition_duration() == 2080))
        config.write_text("[animations]\nduration_scale = 1.0\n")
        self.assertTrue(wait_for(lambda: window.stack.get_transition_duration() == 260))
        window.swiped(None, 200, 0)
        self.assertEqual(window.stack.get_visible_child_name(), "calendar")
        window.scrolled(None, 1, 0)
        self.assertEqual(window.stack.get_visible_child_name(), "clock")
        window.key_pressed(None, Gdk.KEY_Escape)
        self.assertTrue(window.closed)


if __name__ == "__main__":
    unittest.main(warnings="default")
