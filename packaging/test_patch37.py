"""Panel orientation and shake controls with temporary settings and no live IPC."""
import json
from pathlib import Path
import re
import runpy
import tempfile
import tomllib
import unittest
from unittest.mock import Mock, patch

import soopr_ui as ui
from soopr_ui import GLib, Gtk

HERE = Path(__file__).resolve().parent
settings = runpy.run_path(str(HERE / "soopr-settings"), run_name="settings37")
quick = runpy.run_path(str(HERE / "soopr-quick-settings"))
clock = runpy.run_path(str(HERE / "soopr-clock"), run_name="clock37")
clipboard = runpy.run_path(str(HERE / "soopr-clipboard"))
power = runpy.run_path(str(HERE / "soopr-power"))


def descendants(widget):
    for child in widget:
        yield child
        yield from descendants(child)


class PanelPositionTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.config = self.root / "soopr/soopr.toml"
        self.config.parent.mkdir()
        self.config.write_text("[appearance]\nbar_position='top'\n[input]\n")
        self.enterContext(patch.object(GLib, "get_user_config_dir", return_value=str(self.root)))

    def test_settings_controls_persist_and_reload_panel(self):
        commands = []

        def run(*args, **kwargs):
            commands.append(args)
            if args[:2] == ("sooprctl", "set-config"):
                self.assertEqual(args[-1], "--persist")
                section, key = args[2].split(".")
                cfg = tomllib.loads(self.config.read_text())
                cfg[section][key] = json.loads(args[3])
                self.config.write_text("".join(
                    f"[{name}]\n" + "".join(f"{k}={json.dumps(v)}\n" for k, v in table.items())
                    for name, table in cfg.items()))
            return "[]"

        self.enterContext(patch.dict(settings["persist"].__globals__, CONFIG=self.config,
                                     THEME=self.root, run=run, socket_status=lambda: "Test"))
        window = settings["Settings"](None)
        self.addCleanup(window.destroy)
        self.addCleanup(window.shutdown)
        self.enterContext(patch.object(window, "submit", lambda work, done, **_: done(work())))

        def control(name):
            label = next(c for c in descendants(window.page)
                         if isinstance(c, Gtk.Label) and c.get_text() == name)
            return label.get_parent().get_parent().get_last_child()

        self.assertTrue(window.get_resizable())
        self.assertFalse(window.get_modal())
        controls = window.maximize_button.get_parent()
        self.assertEqual([b.get_tooltip_text() for b in controls], ["Minimize", "Maximize", "Close"])
        for maximized, method in ((False, "maximize"), (True, "unmaximize")):
            with patch.object(window, "is_maximized", return_value=maximized), \
                    patch.object(window, method) as toggle:
                window.maximize_button.emit("clicked")
                toggle.assert_called_once()
        with patch.dict(window.choose_wallpaper.__globals__, launch=Mock()) as namespace:
            control("Wallpaper").emit("clicked")
            namespace["launch"].assert_called_once_with("soopr-wallpaper-picker")
        self.config.write_text(self.config.read_text() + "[animations]\n")
        self.config.write_text(self.config.read_text() + "[theme]\n")
        size, value, reset_size = control("Cursor Size")
        self.assertEqual(size.get_value(), 34)
        size.set_value(24)
        window.flush_sliders()
        self.assertEqual(commands[-2][2:4], ("theme.cursor_size", "24"))
        reset_size.emit("clicked")
        self.assertEqual(size.get_value(), 34)
        self.assertEqual(commands[-2][2:4], ("theme.cursor_size", "34"))
        picker, reset_motion = control("Animation Duration Scale")
        self.assertEqual(picker.get_selected_item().get_string(), "1.0×")
        for index, value in enumerate(ui.MOTION_SCALES):
            picker.set_selected(index)
            self.assertEqual(commands[-1][2:4], ("animations.duration_scale", str(value)))
        reset_motion.emit("clicked")
        self.assertEqual(commands[-1][2:4], ("animations.duration_scale", "1.0"))
        top, left = control("Panel Position")
        self.assertEqual((top.get_label(), left.get_label()), ("Top", "Left"))
        self.assertTrue(top.has_css_class("selected"))
        for button in (left, top):
            button.emit("clicked")
            self.assertEqual(ui.bar_position(), button.get_label().lower())
            self.assertTrue(button.has_css_class("selected"))
            self.assertEqual(commands[-1], ("sooprtheme", "reload"))
        window.show_page(1)
        toggle = control("Shake to Locate Cursor")
        self.assertTrue(toggle.get_active())
        toggle.set_active(False)
        scale = control("Maximum Cursor Size").get_first_child()
        self.assertEqual(scale.get_value(), 450)
        self.assertEqual(scale.get_adjustment().get_upper(), 1000)
        scale.set_value(1000)
        control("Maximum Cursor Size").get_last_child().emit("clicked")
        self.assertEqual(scale.get_value(), 450)
        scale.set_value(240)
        window.flush_sliders()
        self.assertEqual(tomllib.loads(self.config.read_text())["input"],
                         {"shake_cursor": False, "shake_cursor_max_size": 240})
        for controller in window.scroll.observe_controllers():
            if isinstance(controller, Gtk.EventControllerScroll):
                self.assertFalse(controller.get_flags() & Gtk.EventControllerScrollFlags.KINETIC)
        cursor, readout, reset = control("Cursor Sensitivity")
        cursor.set_value(-0.5)
        self.assertEqual(readout.get_text(), "-0.50")
        window.flush_sliders()
        self.assertEqual(commands[-1], ("sooprctl", "set-config", "input.accel_speed", "-0.5", "--persist"))
        reset.emit("clicked")
        scroll, factor, scroll_reset = control("Scroll Sensitivity")
        scroll.set_value(2.25)
        self.assertEqual(factor.get_text(), "2.25×")
        window.flush_sliders()
        control("Pointer Acceleration").get_last_child().emit("clicked")
        control("Natural Scrolling").set_active(True)
        control("Tap-to-Click").set_active(False)
        saved = tomllib.loads(self.config.read_text())["input"]
        self.assertEqual((saved["accel_speed"], saved["scroll_factor"], saved["accel_profile"]),
                         (0.0, 2.25, "flat"))
        self.assertTrue(saved["natural_scroll"])
        self.assertFalse(saved["tap_to_click"])
        scroll.set_value(2.85)
        scroll_reset.emit("clicked")
        default = settings["DEFAULTS"]["input"]["scroll_factor"]
        self.assertEqual((scroll.get_value(), factor.get_text()), (default, f"{default:.2f}×"))
        self.assertNotIn("input.scroll_factor", window.pending)
        self.assertEqual(commands[-1][2:4], ("input.scroll_factor", str(default)))
        for scale in (cursor, scroll):
            controllers = list(scale.observe_controllers())
            self.assertTrue(any(isinstance(c, Gtk.GestureDrag) for c in controllers))
            self.assertTrue(any(isinstance(c, Gtk.EventControllerKey) for c in controllers))
            self.assertFalse(any(isinstance(c, Gtk.EventControllerScroll) and
                                 c.get_propagation_phase() != Gtk.PropagationPhase.NONE
                                 for c in controllers))
        touch = [c for c in descendants(window.page) if isinstance(c, Gtk.Label)
                 and c.get_text() == "Scroll Sensitivity"][-1]
        pad, _, pad_reset = touch.get_parent().get_parent().get_last_child()
        pad.set_value(0.35)
        window.flush_sliders()
        self.assertEqual(commands[-1][2:4], ("input.scroll_factor_touchpad", "0.35"))
        pad_reset.emit("clicked")
        self.assertEqual(commands[-1][2:4], ("input.scroll_factor_touchpad", str(
            settings["DEFAULTS"]["input"]["scroll_factor_touchpad"])))
        jobs = []
        with patch.object(window, "submit", lambda work, done, **_: jobs.append((work, done))):
            for value in (-0.25, -0.75, -0.001, 0.55):
                cursor.set_value(value)
                self.assertNotEqual(readout.get_text(), "-0.00")
                window.flush_sliders()
            self.assertEqual(window.value("input.accel_speed", None), 0.55)
        before = len(commands)
        for work, done in jobs:
            done(work())
        self.assertEqual([args[3] for args in commands[before:]], ["0.55"])

    def test_top_status_spacing_and_authentication_startup(self):
        defaults = HERE.parent / "defaults"
        config = (defaults / "waybar/config.jsonc").read_text()
        bar = json.loads(re.sub(r"(?m)^\s*//.*$", "", config))
        self.assertEqual(bar["modules-right"][4:], [
            "custom/control-center", "custom/clipboard", "custom/clock", "wireplumber",
            "custom/network", "custom/battery", "custom/power"])
        self.assertNotIn("{volume}", config)
        css = (defaults / "waybar/style.css").read_text()
        self.assertIn("#wireplumber", css)
        self.assertEqual(bar["temperature"]["on-click"], "soopr-monitor")
        for event, command in [("click", "soopr-quick-settings --mode sound"),
                               ("click-right", "sooprctl volume mute"),
                               ("scroll-up", "sooprctl volume up"), ("scroll-down", "sooprctl volume down")]:
            self.assertEqual(bar["wireplumber"]["on-" + event], command)
        for module in bar["modules-right"][4:]:
            selector = "#" + module.replace("/", "-")
            margins = [value.strip() for group, body in re.findall(r"([^{}]+)\{([^{}]*)\}", css)
                       if selector in [part.strip() for part in group.split(",")]
                       for value in re.findall(r"margin:\s*([^;]+);", body)]
            self.assertEqual(margins, ["0 4px" if module == "custom/clock" else "3px 4px"])
        startup = (HERE / "start-soopr").read_text()
        self.assertLess(startup.index("sooprtheme reload --no-sync"), startup.index('exec "${SOOPRWM_BIN}"'))
        self.assertIn("border-radius: 0 20px 20px 0", ui.BAR_CSS)

    def test_popup_bounds(self):
        for size in [(quick["WIDTH"], 520), (356, 396), (530, 460),
                     (power["POPUP_WIDTH"], power["POPUP_HEIGHT"]), (1600, 900)]:
            for y in (-50, 360, 1000):
                for position in ("top", "left"):
                    x, top, w, h = ui.bar_popup_rect(position, (1280, 720), size, y)
                    self.assertGreaterEqual(x, 0)
                    self.assertGreaterEqual(top, 0)
                    self.assertLessEqual(x + w, 1280)
                    self.assertLessEqual(top + h, 720)
                    if position == "left":
                        self.assertEqual(x, 8 + 36)
                        for edge in (42, 54, 71):
                            rect = ui.bar_popup_rect(position, (1280, 720), size, y, edge)
                            self.assertEqual(rect[0], edge)
                            self.assertLessEqual(rect[0] + rect[2], 1280)
                        if y == 360:
                            self.assertEqual(top + h // 2, y)
                    else:
                        self.assertEqual((x + w, top), (1244, 35))

    def test_transient_windows_read_panel_position(self):
        self.enterContext(patch.dict(clipboard["history"].__globals__,
                                     history=lambda: ([], ""), load_pins=lambda _: []))
        self.enterContext(patch.dict(quick["ctl"].__globals__, ctl=lambda *_: {}))
        self.enterContext(patch.dict(clock["Clock"].__init__.__globals__,
                                     CONFIG=self.config, Thread=Mock()))
        for position in ("top", "left"):
            self.config.write_text(f"[appearance]\nbar_position='{position}'\n")
            windows = [clock["Clock"](None)]
            for build in (clipboard["Clipboard"], power["build"],
                          lambda w: quick["QuickSettings"](w, mode="nightlight")):
                window = Gtk.Window()
                build(window)
                windows.append(window)
            for window in windows:
                self.assertEqual(window.has_css_class("panel-left"), position == "left")
                self.assertTrue(window.has_css_class("bar-popup"))
                # Unmapped GTK windows do not dispatch close-request.
                if isinstance(window, clock["Clock"]):
                    window.cleanup()
                window.destroy()

    def test_left_clock_keeps_two_lines_and_updates_saved_top(self):
        self.config.write_text("[appearance]\nbar_position='left'\n[clock]\nuse_24h=true\n")
        path = self.root / "waybar/config.jsonc"
        path.parent.mkdir()
        original = json.dumps({"clock": {"format": "{:%H\n%M}"}})
        path.write_text(original)
        saved = path.with_name("soopr-top.jsonc")
        saved.write_text('{"clock": {}}')
        sync = settings["sync_waybar_clock"]
        with patch.dict(sync.__globals__, CONFIG=self.config, reload_waybar=lambda: None):
            sync()
        self.assertEqual(path.read_text(), original)
        self.assertEqual(json.loads(saved.read_text())["clock"]["format"], "{:%a %H:%M}")
