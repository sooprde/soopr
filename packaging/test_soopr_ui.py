"""Run with python3 packaging/test_soopr_ui.py on a GTK display."""
import io
import json
import os
import signal
from pathlib import Path
import re
import runpy
import subprocess
import tempfile
import tomllib
import unittest
from unittest.mock import Mock, patch

import soopr_ui as ui
from soopr_ui import Gdk, Gtk
from gi.repository import Pango

HERE = Path(__file__).resolve().parent
DEFAULTS = HERE.parent / "defaults"
dock, power, launcher = [runpy.run_path(str(HERE / ("soopr-" + name)))
                         for name in ("minimized-dock", "power", "launcher")]


class ShellTests(unittest.TestCase):
    def test_motion_rescales_from_baseline_and_honors_disable(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        path = root / "soopr/soopr.toml"
        path.parent.mkdir()
        with patch.object(ui.GLib, "get_user_config_dir", return_value=str(root)):
            window = self.window()
            ui.style(window, ".shell button { transition: opacity 130ms ease-out; }")
        stack = Gtk.Stack(transition_duration=260)
        window.soopr_motion.register(stack)
        self.present(window)
        for setting, expected in [("duration_scale=0.25", 65), ("duration_scale=8.0", 2080),
                                  ("duration_scale=nan", 260), ("enabled=false", 0)]:
            replacement = path.with_suffix(".tmp")
            replacement.write_text("[animations]\n" + setting)
            replacement.replace(path)
            self.present(window, lambda: stack.get_transition_duration() == expected)
            self.assertEqual(stack.get_transition_duration(), expected)
        self.assertEqual(ui.motion_css("transition: opacity 130ms; padding: 2px;", 1.5),
                         "transition: opacity 195ms; padding: 2px;")

    def window(self, *classes):
        window = Gtk.Window(css_classes=["shell", *classes])
        self.addCleanup(window.destroy)
        return window

    @staticmethod
    def present(window, ready=lambda: True):
        import time
        window.present()
        ctx = ui.GLib.MainContext.default()
        deadline = time.monotonic() + 0.5
        while (window.get_width() <= 0 or not ready()) and time.monotonic() < deadline:
            ctx.iteration(False)
            time.sleep(0.002)
        while ctx.pending():
            ctx.iteration(False)

    def test_native_dock_suppresses_only_waybar(self):
        windows = [{"id": 1, "app_id": "kitty"}]
        with patch.object(subprocess, "check_output") as status:
            self.assertEqual(dock["shelf_windows"]([]), [])
            status.assert_not_called()
            for active in (True, False):
                status.return_value = json.dumps({"active": active})
                visible = dock["shelf_windows"](windows)
                self.assertEqual(bool(dock["waybar"](visible)["text"]), not active)
            status.side_effect = OSError
            self.assertEqual(dock["shelf_windows"](windows), windows)

    def test_dock_geometry(self):
        for count in (1, 2, 3, 9, 10):
            window = self.window("dock")
            ui.style(window, dock["CSS"])
            root, row = dock["dock_row"](count)
            window.set_child(root)
            for _ in range(count):
                row.append(ui.button(child=ui.icon("soopr-monitor", None, 32)))
            self.assertEqual(root.measure(Gtk.Orientation.HORIZONTAL, -1).natural,
                             min(count, 9) * 42 - 6 + 14)
            self.assertEqual(root.measure(Gtk.Orientation.VERTICAL, -1).natural, 50)

    def test_desktop_catalog(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            png = directory / "logo.png"
            surface = ui.cairo.ImageSurface(ui.cairo.FORMAT_ARGB32, 64, 64)
            surface.write_to_png(str(png))
            entry = directory / "org.test.Editor.desktop"
            entry.write_text("[Desktop Entry]\nType=Application\nName=Editor\n"
                             f"Icon={png}\nExec=/bin/true\nStartupWMClass=FancyEditor\n")
            (directory / "bad.desktop").write_text("invalid")
            [(ident, app)] = ui.desktop_apps([directory])
            self.assertIn("fancyeditor", ui.aliases(ident, app))
            self.assertEqual(ident, "org.test.Editor")
            self.assertIsInstance(ui.icon(ident, app, 32).get_paintable(), Gdk.Texture)
            for name in (*ui.SYSTEM, "org.soopr.Clock"):
                self.assertIsInstance(ui.icon(name, app, 32), Gtk.DrawingArea)

    def test_contrast_and_css(self):
        for bg, fg, light_ink in [("#181825", "#eef0ff", True), ("#eff1f5", "#303040", False)]:
            with tempfile.TemporaryDirectory() as tmp:
                theme = Path(tmp) / "gtk4.css"
                theme.write_text(f"@define-color window_bg_color {bg};\n"
                                 f"@define-color window_fg_color {fg};\n")
                with patch.object(ui, "THEME", theme):
                    w = self.window("dock")
                    ui.style(w, dock["CSS"])
                    icon = ui.icon("soopr-settings", None, 32)
                    w.set_child(icon)
                    self.assertEqual(icon.get_color().red > .5, light_ink)
        errors = []
        for css in (dock["CSS"], power["CSS"], launcher["CSS"]):
            provider = Gtk.CssProvider()
            provider.connect("parsing-error", lambda _, section, error: errors.append(str(error)))
            provider.load_from_string(ui.FALLBACK + ui.BASE + css)
        self.assertFalse(errors)

    def test_power_popup_geometry_and_status(self):
        w = self.window()
        cards, keypress = power["build"](w)
        self.assertFalse(w.get_resizable())
        self.assertFalse(w.is_fullscreen())
        self.assertEqual(tuple(w.get_default_size()), (268, 248))
        panel = w.get_child()
        grid, status = panel.get_first_child(), panel.get_last_child()
        self.assertFalse(status.get_visible())
        for i, name in enumerate(("Lock", "Hibernate", "Reboot", "Shutdown")):
            self.assertEqual(grid.get_child_at(i % 2, i // 2), cards[name])
        for axis in (Gtk.Orientation.HORIZONTAL, Gtk.Orientation.VERTICAL):
            self.assertLess(panel.measure(axis, -1).natural, 320)
        with patch.dict(keypress.__globals__, can_hibernate=lambda: False):
            keypress(None, Gdk.KEY_h)
            self.assertTrue(status.get_visible())
            self.assertEqual(status.get_text(), power["UNAVAILABLE"])
            width, height = w.get_default_size()
            self.assertEqual(width, 268)
            self.assertTrue(248 < height < 320)
        with patch.object(w, "child_focus") as move:
            self.assertTrue(keypress(None, Gdk.KEY_Right))
            move.assert_called_once_with(Gtk.DirectionType.RIGHT)
        with patch.object(w, "get_mapped", return_value=True), \
                patch.object(w, "is_active", return_value=False), patch.object(w, "close") as close, \
                patch.object(ui.GLib, "timeout_add", return_value=0) as timer:
            w.notify("is-active")
            timer.call_args.args[1]()
            close.assert_called_once()

    def test_power_keys_and_exit(self):
        for locked in (True, False):
            names = ["Hibernate", "Reboot", "Shutdown"]
            if not locked:
                names.insert(0, "Lock")
            for name in names + ["Escape"]:
                w = self.window()
                cards, keypress = power["build"](w, locked)
                self.assertEqual(list(cards), names)
                with patch.dict(keypress.__globals__, invoke=lambda action: self.assertEqual(action, name) or ""), patch.object(w, "close") as close:
                    if locked:
                        self.assertFalse(keypress(None, Gdk.KEY_l))
                    key = Gdk.KEY_Escape if name == "Escape" else ord(name[0])
                    self.assertTrue(keypress(None, key))
                    close.assert_called_once()

    def test_hibernate(self):
        for value, ready in (("yes", True), ("challenge", True), ("no", False), ("na", False)):
            with patch.object(subprocess, "run") as run:
                run.return_value.stdout = f's "{value}"'
                self.assertEqual(power["can_hibernate"](), ready)
                if not ready:
                    self.assertTrue(power["invoke"]("Hibernate"))
                    self.assertTrue(all(c.args[0][0] == "busctl" for c in run.call_args_list))

    def test_native_menu_only_dispatches_visible_actions(self):
        native = power["native"]
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, XDG_RUNTIME_DIR=tmp), \
                patch.object(subprocess, "run") as lookup, patch.object(os, "kill") as refresh, \
                patch.dict(native.__globals__, invoke=lambda name: power["UNAVAILABLE"]):
            lookup.return_value = subprocess.CompletedProcess([], 0, stdout="999")
            self.assertEqual(native("--native-click", "Lock"), 2)
            native("--native-click", "Shutdown")
            refresh.assert_not_called()
            native("--native-click", "toggle")
            refresh.assert_called_with(999, signal.SIGUSR2)
            native("--native-click", "Hibernate")
            with patch("sys.stdout", new_callable=io.StringIO) as output:
                native("--native-label", "status")
                self.assertIn(power["UNAVAILABLE"], output.getvalue())
            native("--native-click", "toggle")
            self.assertFalse(list(Path(tmp).iterdir()))

    def test_shortcuts_and_search(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            file = path / "launcher_shortcuts.json"
            save = launcher["save_shortcut"]
            rows = save(file, path, "Sample folder")
            self.assertEqual(rows, launcher["read_shortcuts"](file))
            apps = [launcher["Item"]("Sample app", "app")]
            self.assertEqual(len(launcher["filtered"](apps, rows, "saMPle")), 2)
            self.assertEqual(save(file, path, "Renamed"),
                             [dict(name="Renamed", path=str(path), kind="folder")])
            self.assertEqual(save(file, path, None), [])
            self.assertEqual(json.loads(file.read_text()), [])

    def launcher_view(self, apps):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        directory = Path(tmp.name)
        cls = launcher["Launcher"]
        namespace = patch.dict(cls.__init__.__globals__, catalog=lambda: apps, CONFIG=directory,
                               STATE=directory / "launcher_state.json",
                               SHORTCUTS=directory / "launcher_shortcuts.json")
        namespace.start()
        self.addCleanup(namespace.stop)
        return cls(self.window()), directory

    def test_launcher_overlay_owns_the_entire_output(self):
        layer = Mock()
        window = self.window()
        with patch.dict(launcher["overlay"].__globals__, Launcher=Mock()):
            launcher["overlay"](window, layer)
        layer.set_layer.assert_called_once_with(window, layer.Layer.OVERLAY)
        layer.set_exclusive_zone.assert_called_once_with(window, -1)
        layer.set_keyboard_mode.assert_called_once_with(window, layer.KeyboardMode.EXCLUSIVE)
        layer.set_respect_close.assert_called_once_with(window, True)
        for edge in (layer.Edge.LEFT, layer.Edge.RIGHT, layer.Edge.TOP, layer.Edge.BOTTOM):
            layer.set_margin.assert_any_call(window, edge, 0)
            layer.set_anchor.assert_any_call(window, edge, True)

    def test_launcher_yields_to_picker_and_returns_after_cancel_or_selection(self):
        view, root = self.launcher_view([])
        (root / "soopr.toml").write_text('[default_apps]\nfile_picker = "gtk"\n')
        self.present(view.window)
        for folder in (True, False):
            with patch.object(ui.Gio.Subprocess, "new") as spawn:
                view.choose(Mock(), folder)
                self.assertFalse(view.window.get_visible())
                self.assertEqual(spawn.call_args.args[0][:2], ["soopr-files",
                                 "--pick-folder" if folder else "--pick-file"])
                picker = spawn.return_value
                picker.get_successful.return_value = not folder
                picker.get_exit_status.return_value = 1 if folder else 0
                picker.communicate_utf8_finish.return_value = True, "" if folder else str(root / "file"), None
                picker.communicate_utf8_async.call_args.args[-1](picker, None)
                self.assertTrue(view.window.get_visible())
                self.assertEqual(len(view.shortcuts), 0 if folder else 1)

    def test_shortcut_picker_reopens_after_icon_choice(self):
        view, root = self.launcher_view([])
        self.present(view.window)
        (root / "soopr.toml").write_text('[default_apps]\nfile_picker = "gtk"\n')
        view.dropdown.popup()
        icon = root / "custom.svg"
        icon.write_text('<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"/>')
        options = list(view.dropdown.get_child())
        self.assertFalse(any(isinstance(widget, Gtk.Entry) for widget in options))
        button = options[2]
        self.assertEqual(button.get_label(), "Choose Icon Image...")
        with patch.object(ui.Gio.Subprocess, "new") as spawn:
            picker = spawn.return_value
            button.emit("clicked")
            self.assertEqual(spawn.call_args.args[0][:2], ["soopr-files", "--pick-image"])
            picker.communicate_utf8_finish.return_value = True, str(icon), None
            picker.communicate_utf8_async.call_args.args[-1](picker, None)
            self.present(view.window, lambda: bool(view.shortcut_icon))
            self.assertEqual(view.shortcut_icon, str(icon))
            view.dropdown.get_child().get_first_child().get_next_sibling().emit("clicked")
            picker.communicate_utf8_finish.return_value = True, str(root), None
            picker.communicate_utf8_async.call_args.args[-1](picker, None)
        self.assertEqual(view.icons, {"path:" + str(root): str(icon)})

    def test_icon_overrides_and_reset(self):
        app = launcher["Item"]("Editor", "org.test.Editor")
        view, root = self.launcher_view([app])
        path = root / "Docs"
        path.mkdir()
        svg = root / "custom.svg"
        svg.write_text('<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24">'
                       '<circle cx="12" cy="12" r="10" fill="red"/></svg>')
        view.update(path, "Docs", view.validate_icon(str(svg)))
        key = view.matches[0].key
        view.update(path, "Renamed")
        view.apply_icon(Mock(), app, "folder")
        icons = launcher["read_icons"](view.icon_file)
        self.assertEqual(icons, {key: str(svg), app.key: "folder"})
        self.assertEqual(launcher["custom_icon"](icons[key], 48, 2).get_overflow(), Gtk.Overflow.HIDDEN)
        view.apply_icon(Mock(), app, "")
        self.assertEqual(launcher["read_icons"](view.icon_file), {key: str(svg)})
        view.update(path, None)
        self.assertEqual(launcher["read_icons"](view.icon_file), {})

    def test_electron_shortcut(self):
        view, root = self.launcher_view([])
        target = root / "antigravity-app"
        target.write_bytes(b"\x7fELF")
        target.chmod(0o755)
        (root / "chrome-sandbox").touch()
        view.update(target, "Demo")
        with patch.object(subprocess, "Popen") as spawn, patch.object(view.window, "close"):
            view.launch(view.matches[0])
        self.assertEqual(spawn.call_args.args[0], [str(target), "--no-sandbox"])
        self.assertEqual(spawn.call_args.kwargs["cwd"], str(root))
        self.assertTrue(spawn.call_args.kwargs["start_new_session"])

    def test_launcher_catalog(self):
        entries = []
        for name in (*ui.SYSTEM, "soopr-minimized-dock", "example"):
            app = Mock()
            app.get_display_name.return_value = name
            app.get_executable.return_value = "/usr/bin/" + name
            entries.append(("org.soopr.Clock" if name == "soopr-clock" else name, app))
        with patch.object(ui, "desktop_apps", return_value=entries):
            self.assertEqual({i.ident for i in launcher["catalog"]()},
                             {"example", "soopr-settings", "soopr-wallpaper-picker"})

    def test_terminal_exec_and_info(self):
        view, root = self.launcher_view([])
        desktop = root / "example.desktop"
        desktop.write_text("[Desktop Entry]\nType=Application\nName=Example\nTerminal=true\n"
                           f"Path={root}\nCategories=Utility;\n"
                           'Exec=/bin/true "two words" %f %F %u %U %i %c %k 100%% %%u\n')
        [(ident, app)] = ui.desktop_apps([root])
        item = launcher["Item"]("Example", ident, app)
        info = dict(item.details())
        self.assertEqual(info["Path"], str(desktop))
        self.assertEqual(info["Desktop ID"], desktop.name)
        self.assertEqual(info["Terminal"], "Yes")
        self.assertEqual(info["Categories"], "Utility;")
        self.assertIn("%F", info["Exec"])
        for config, prefix in [("", ["kitty"]), ("bad =", ["kitty"]),
                               ('[general]\nterminal = ["custom", "--flag"]', ["custom", "--flag"])]:
            (root / "soopr.toml").write_text(config)
            with patch.object(subprocess, "Popen") as spawn, patch.object(view.window, "close"):
                view.launch(item)
                spawn.assert_called_once_with([*prefix, "-e", "/bin/true", "two words", "100%", "%u"],
                                              cwd=str(root), start_new_session=True)

    def assert_info_layout(self, menu, expected, *, overflow=False):
        box = menu.get_child()
        width = box.measure(Gtk.Orientation.HORIZONTAL, -1).minimum
        self.assertGreaterEqual(width, 320)
        # Allocate at minimum width without waiting for a compositor frame.
        height = box.measure(Gtk.Orientation.VERTICAL, width).natural
        box.allocate(width, height, -1, None)
        scroll, close = box.get_first_child(), box.get_last_child()
        self.assertIsInstance(scroll, Gtk.ScrolledWindow)
        self.assertEqual(scroll.get_policy()[0], Gtk.PolicyType.NEVER)
        self.assertTrue(scroll.get_propagate_natural_height())
        self.assertEqual(scroll.get_max_content_height(), 320)

        fields = scroll.get_child().get_child()
        actual = []
        for field in fields:
            self.assertEqual(field.get_orientation(), Gtk.Orientation.VERTICAL)
            key, value = field.get_first_child(), field.get_last_child()
            actual.append((key.get_text(), value.get_text()))
            self.assertTrue(value.get_selectable())
            self.assertTrue(value.get_wrap())
            self.assertEqual(value.get_wrap_mode(), Pango.WrapMode.WORD_CHAR)
            self.assertGreaterEqual(value.get_width(), 310)
            self.assertGreaterEqual(value.get_height(),
                                    value.measure(Gtk.Orientation.VERTICAL, value.get_width()).natural)
        self.assertEqual(actual, expected)

        adjustment = scroll.get_vadjustment()
        if overflow:
            self.assertGreater(adjustment.get_upper(), adjustment.get_page_size())
        adjustment.set_value(adjustment.get_upper())
        box.allocate(width, height, -1, None)
        self.assertEqual(close.get_label(), "Close")
        for widget, parent in [(fields.get_last_child(), scroll), (close, box)]:
            ok, bounds = widget.compute_bounds(parent)
            self.assertTrue(ok)
            self.assertGreater(bounds.get_height(), 0)
            self.assertGreaterEqual(bounds.get_y(), 0)
            self.assertLessEqual(bounds.get_y() + bounds.get_height(), parent.get_height())

    def test_app_info_layout(self):
        view, root = self.launcher_view([])
        desktop = root / "example.desktop"
        command = "/bin/true --target=" + "long-path/" * 60
        desktop.write_text("[Desktop Entry]\nType=Application\nName=Example\n"
                           f"Exec={command}\nTerminal=true\nCategories=Utility;\n")
        [(ident, app)] = ui.desktop_apps([root])
        menu = Gtk.Popover()
        view.info(menu, launcher["Item"]("Example", ident, app))
        self.assert_info_layout(menu, [
            ("Name", "Example"), ("Desktop ID", desktop.name), ("Exec", command),
            ("Path", str(desktop)), ("Terminal", "Yes"), ("Categories", "Utility;"),
        ], overflow=True)

    def test_frameless_builtin_icons(self):
        view, _ = self.launcher_view([])
        for ident in ("soopr-settings", "soopr-files", "soopy", "soopr-wallpaper-picker"):
            tile = view.tile(launcher["Item"](ident, ident))
            icon = tile.get_child().get_child().get_first_child()
            self.assertIsInstance(icon, Gtk.DrawingArea)
            self.assertFalse(icon.has_css_class("system-icon"))
        self.assertNotIn("system-icon", launcher["CSS"])

    def test_launcher_tiles_and_menus(self):
        apps = [launcher["Item"]("Editor", "editor"), launcher["Item"]("Settings", "soopr-settings")]
        view, root = self.launcher_view(apps)
        state = root / "launcher_state.json"
        grid = view.stack.get_visible_child()
        for index in range(2):
            tile = grid.get_child_at(index, 0)
            self.assertIsInstance(tile, Gtk.Button)
            self.assertTrue(tile.has_css_class("tile"))
            box = tile.get_child().get_child()
            self.assertFalse(box.get_first_child().has_css_class("system-icon"))
            self.assertTrue(box.get_last_child().has_css_class("caption"))
            self.assertTrue(any(isinstance(g, Gtk.GestureClick) and g.get_button() == 3
                                for g in tile.observe_controllers()))
        self.assertRegex(launcher["CSS"], r"\.caption\s*\{[^}]*background: transparent; text-shadow:")
        self.assertIn("background: transparent; padding: 8px; border-radius: 16px", launcher["CSS"])
        add = view.head.get_last_child()
        self.assertIsInstance(add, Gtk.MenuButton)
        self.assertFalse(add.get_always_show_arrow())
        self.assertIsInstance(add.get_child(), Gtk.DrawingArea)
        self.assertEqual(add.get_prev_sibling(), view.pill)
        self.present(view.window)

        def context(item):
            tile = view.stack.get_visible_child().get_child_at(view.matches.index(item), 0)
            with patch.object(view, "launch") as launch, patch.object(view.window, "close") as close:
                menu = view.context(tile, item, 1, 1)
                launch.assert_not_called()
                close.assert_not_called()
            return menu

        item = apps[1]
        menu = context(item)
        pin = menu.get_child().get_first_child()
        self.assertEqual(pin.get_label(), "Pin to top")
        pin.emit("clicked")
        self.assertEqual(view.matches[0], item)
        self.assertEqual(launcher["read_state"](state), (set(), [item.key]))
        menu = context(item)
        unpin = menu.get_child().get_first_child()
        self.assertEqual(unpin.get_label(), "Unpin")
        unpin.emit("clicked")
        self.assertEqual(view.matches, apps)
        menu = context(item)
        info = menu.get_child().get_last_child()
        self.assertEqual(info.get_label(), "App Info")
        info.emit("clicked")
        self.assertEqual(menu.get_child().get_last_child().get_label(), "Close")
        with patch.object(view.window, "close") as close:
            self.assertTrue(view.keypress(None, Gdk.KEY_Escape))
            self.assertFalse(menu.get_visible())
            close.assert_not_called()
        for restore_all in (False, True):
            menu = context(item)
            hide = menu.get_child().get_first_child().get_next_sibling()
            self.assertEqual(hide.get_label(), "Hide")
            hide.emit("clicked")
            self.assertNotIn(item, view.matches)
            self.assertEqual(launcher["read_state"](state), ({item.key}, []))
            add.popup()
            options = view.dropdown.get_child()
            self.assertGreaterEqual(options.measure(Gtk.Orientation.HORIZONTAL, -1).minimum, 220)
            self.assertEqual(options.get_first_child().get_label(), "Add file or script")
            self.assertEqual(options.get_first_child().get_next_sibling().get_label(), "Add folder")
            self.assertEqual(options.get_last_child().get_label(), "Hidden apps (1)")
            options.get_last_child().emit("clicked")
            box = view.dropdown.get_child()
            self.assertGreaterEqual(box.measure(Gtk.Orientation.HORIZONTAL, -1).minimum, 220)
            if restore_all:
                button = box.get_last_child()
            else:
                viewport = box.get_first_child().get_child()
                button = viewport.get_child().get_first_child().get_last_child()
            self.assertEqual(button.get_label(), "Restore all" if restore_all else "Restore")
            button.emit("clicked")
            self.assertEqual(view.matches, apps)
            self.assertEqual(launcher["read_state"](state), (set(), []))

    def test_shortcut_context(self):
        view, root = self.launcher_view([])
        view.update(root, "Docs")
        self.present(view.window)

        def menu():
            tile = view.stack.get_visible_child().get_child_at(0, 0)
            return view.context(tile, view.matches[0], 1, 1)

        menu().get_child().get_first_child().emit("clicked")
        pop = menu()
        pop.get_child().get_first_child().get_next_sibling().emit("clicked")
        pop.get_child().get_first_child().set_text("Documents")
        pop.get_child().get_last_child().emit("clicked")
        item = view.matches[0]
        self.assertEqual(item.name, "Documents")
        self.assertEqual(view.pinned, [item.key])
        self.assertEqual(dict(item.details())["Path"], str(root))
        pop = menu()
        info = pop.get_child().get_last_child().get_prev_sibling()
        self.assertEqual(info.get_label(), "Info")
        info.emit("clicked")
        self.assert_info_layout(pop, [("Name", "Documents"), ("Type", "Folder"), ("Path", str(root))])
        pop.get_child().get_last_child().emit("clicked")
        menu().get_child().get_last_child().emit("clicked")
        self.assertFalse(view.matches)
        self.assertFalse(view.pinned)

    def test_compact_grid_allocated_pitch_and_search(self):
        for count in (8, 20, 50, 100):
            apps = [launcher["Item"](f"Long Application Name {n}", f"app-{n}") for n in range(count)]
            view, _ = self.launcher_view(apps)
            view.resize(None, 1280, 800)
            grid = view.stack.get_visible_child()
            grid.allocate(1280, 600, -1, None)
            def center(x, y):
                tile = grid.get_child_at(x, y)
                box = tile.get_child().get_child()
                self.assertEqual(box.get_last_child().get_lines(), 2)
                valid, bounds = box.get_first_child().compute_bounds(grid)
                self.assertTrue(valid)
                self.assertEqual(bounds.get_width(), 52)
                return bounds.get_x() + 26, bounds.get_y() + 26
            x, y = center(0, 0)
            self.assertEqual(center(1, 0), (x + 120, y))
            self.assertEqual(center(0, 1), (x, y + 120))
            self.assertEqual(grid.get_width(), 720)
            self.assertEqual(view.pages, (count + 29) // 30)
            view.show_page(1)
            view.search.set_text("app-7")
            self.assertEqual(view.page, 0)
            self.assertEqual(view.matches, [a for a in apps if "app-7" in a.ident])
            with patch.object(view, "launch") as launch:
                view.first(None)
                launch.assert_called_once_with(apps[7])

    def test_six_columns_scaled_and_last_page_pitch(self):
        for width, expected in [(1920, 6), (1280, 6), (int(1200/1.5), 6), (783, 5), (540, 3)]:
            self.assertEqual(launcher["layout"](width, 720)[0], expected)
        apps = [launcher["Item"](str(i), str(i)) for i in range(26)]
        view, _ = self.launcher_view(apps)
        view.show_page(1)
        grid = view.grid
        grid.allocate(1280, 400, -1, None)
        a, b = (grid.get_child_at(i, 0).compute_bounds(grid)[1] for i in (0, 1))
        self.assertEqual((grid.get_width(), b.get_x() - a.get_x()), (720, 120))

    def test_custom_order_relaunch_search_reconcile_and_reset(self):
        item = launcher["Item"]
        apps = [item("Same", "a"), item("Same", "b"), item("Other", "c")]
        view, root = self.launcher_view(apps)
        view.update(root, "Documents")
        shortcut = view.matches[0].key
        dock = root / "soopr.toml"
        dock.write_text('[dock]\npinned_apps=["a", "b"]')
        view.commit(0, 2)
        view.commit(3, 0)
        self.assertEqual(view.order, ["c", "a", "b", shortcut])
        view.search.set_text("same")
        self.assertEqual(view.matches, apps[:2])
        view.press(Mock(), 0, 0)
        self.assertIsNone(view.drag)
        view.search.set_text("")
        self.assertEqual([i.key for i in view.matches], view.order)
        view.update(root, "Renamed")
        apps[:] = [item("Added", "d"), item("Renamed", "a"), apps[-1]]
        restarted = launcher["Launcher"](self.window())
        self.assertEqual([i.key for i in restarted.matches], ["c", "a", shortcut, "d"])
        self.assertEqual(restarted.matches[2].name, "Renamed")
        restarted.resize(None, 600, 500)
        self.assertEqual(launcher["read_order"](view.order_file), restarted.order)
        menu = Gtk.Popover()
        restarted.reset_order(menu)
        self.assertTrue(view.order_file.exists())
        menu.get_child().get_last_child().emit("clicked")
        self.assertFalse(view.order_file.exists())
        self.assertEqual([i.key for i in restarted.matches], [shortcut, "d", "a", "c"])
        self.assertEqual(tomllib.loads(dock.read_text())["dock"]["pinned_apps"], ["a", "b"])

    def test_order_recovery_and_large_catalog(self):
        apps = [launcher["Item"](str(i), str(i)) for i in range(1001)]
        view, root = self.launcher_view(apps)
        self.assertEqual(len(view.grid.tiles), view.capacity)
        file = view.order_file
        for bad in ("[", "null", '{"order":1}', '[null,1,{},[]]'):
            file.write_text(bad)
            self.assertEqual(launcher["read_order"](file), [])
        file.write_text('["900","900","missing","70"]')
        view.order = launcher["read_order"](file)
        view.show_page(0, reset=True)
        self.assertEqual(len(set(view.order)), 1001)
        self.assertEqual(view.order[:3], ["900", "70", "0"])
        with patch("os.replace", side_effect=OSError("read-only")):
            self.assertFalse(view.commit(0, 2))
        self.assertEqual(launcher["read_order"](file), view.order)
        self.assertEqual(view.matches[0].key, "900")

    def test_drag_threshold_cancel_interrupt_and_unmap(self):
        apps = [launcher["Item"](str(i), str(i)) for i in range(50)]
        view, _ = self.launcher_view(apps)
        view.window.set_default_size(960, 650)
        self.present(view.window)
        gesture = Mock()
        _, grid = view.grid.compute_bounds(view.window)
        x, y = grid.get_x() + 60, grid.get_y() + 60
        with patch.object(view, "launch") as launch:
            view.press(gesture, x, y)
            view.track(gesture, 1, 1)
            self.assertIsNone(view.drag.ghost)
            view.release(gesture, 1, 1)
            view.grid.tiles["0"].emit("clicked")
            launch.assert_called_once_with(apps[0])
            for scale in ui.MOTION_SCALES:
                view.window.soopr_motion.scale = scale
                view.press(gesture, x, y)
                view.track(gesture, 120, 0)
                view.track(gesture, 0, 120)
                self.assertEqual(view.drag.target, view.cols)
                self.assertTrue(view.grid.tick)
                view.grid.tiles["0"].emit("clicked")
                view.keypress(None, Gdk.KEY_Escape)
                self.assertIsNone(view.drag)
                self.assertEqual(view.matches, apps)
            view.press(gesture, x, y)
            view.track(gesture, 120, 0)
            view.release(gesture, 0, -y)
            self.assertFalse(view.order_file.exists())
            view.press(gesture, x, y)
            view.track(gesture, view.geometry[0] - x - 4, 0)
            self.assertTrue(view.drag.timer)
            view.window.set_visible(False)
            self.assertIsNone(view.drag)
            self.assertFalse(view.grid.tick)
            self.assertIsNone(view.floating.get_first_child())
            launch.assert_called_once()

    def test_drag_across_pages_and_keyboard_move(self):
        apps = [launcher["Item"](str(i), str(i)) for i in range(120)]
        view, _ = self.launcher_view(apps)
        view.window.set_default_size(900, 640)
        self.present(view.window)
        _, grid = view.grid.compute_bounds(view.window)
        x, y = grid.get_x() + 60, grid.get_y() + 60
        g = Mock()
        view.press(g, x, y)
        view.track(g, 120, 0)
        view.release(g, 120, 0)
        self.assertEqual(view.matches[1], apps[0])
        self.present(view.window, lambda: not view.grid.tick)
        view.press(g, x + 120, y)
        view.track(g, 0, 120)
        view.release(g, 0, 120)
        self.assertEqual(view.matches[view.cols + 1], apps[0])
        self.present(view.window, lambda: not view.grid.tick)
        view.press(g, x, y)
        edge = view.geometry[0] - x - 3
        view.track(g, edge, 0)
        self.assertEqual(view.page, 0)
        ui.GLib.source_remove(view.drag.timer)
        view.turn_page()
        view.track(g, edge, 0)
        self.assertFalse(view.drag.timer)
        self.assertEqual(view.page, 1)
        view.track(g, 0, 0)
        view.release(g, 0, 0)
        self.assertEqual(view.matches[view.capacity], apps[1])
        self.assertEqual(launcher["read_order"](view.order_file), [a.key for a in view.matches])
        view.move_action(Mock(), apps[1], -1)
        self.assertEqual(view.page, 0)
        self.assertEqual(view.matches[view.capacity - 1], apps[1])

    def test_pages_and_close(self):
        apps = [launcher["Item"](str(i), f"test-{i}") for i in range(100)]
        view, _ = self.launcher_view(apps)
        w = view.window
        for width, height, cols, rows, pages in [(1280, 720, 6, 4, 5), (1920, 1080, 6, 7, 3)]:
            view.resize(None, width, height)
            self.assertEqual((view.cols, view.rows, view.pages), (cols, rows, pages))
            self.assertLess(w.get_child().measure(Gtk.Orientation.VERTICAL, width).minimum, height)
            self.assertLess(w.get_child().measure(Gtk.Orientation.HORIZONTAL, -1).minimum, width)
            view.keypress(None, Gdk.KEY_Right)
            self.assertEqual(view.page, 1)
        with patch.object(w, "close") as close:
            view.keypress(None, Gdk.KEY_Escape)
            view.background(None, 1, 0, 0)
            self.assertEqual(close.call_count, 2)

    def test_default_integrations(self):
        bar = json.loads(re.sub(r"(?m)^\s*//.*$", "", (DEFAULTS / "waybar/config.jsonc").read_text()))
        self.assertEqual(bar["modules-right"][-1], "custom/power")
        self.assertEqual(bar["custom/power"]["on-click"], "soopr-power")
        cfg = tomllib.loads((DEFAULTS / "soopr.toml").read_text())
        self.assertEqual(cfg["general"]["terminal"], "kitty")
        rule = next(r for r in cfg["window_rule"] if r.get("match_app_id") == "^soopr-power$")
        self.assertEqual(rule["anchor"], "top-right")
        self.assertTrue(rule["blur"])
        for name in ("soopr-launcher", "soopr-power"):
            self.assertTrue(any(rule.get("match_app_id") == f"^{name}$" and rule["tier"] == "popup"
                                and rule["float"] for rule in cfg["window_rule"]))
        for mods, key, command in [(["SUPER"], "Space", "soopr-launcher"),
                                   (["SUPER"], "d", "soopr-launcher"),
                                   (["SUPER", "SHIFT"], "e", "soopr-power"),
                                   ([], "XF86PowerOff", "soopr-power")]:
            self.assertEqual([b["action"] for b in cfg["bind"]
                              if b["mods"] == mods and b["key"] == key], [{"spawn": [command]}])
        lock = (DEFAULTS / "hypr/hyprlock.conf").read_text()
        self.assertEqual(lock.count("{"), lock.count("}"))
        for name in (*power["actions"](True).values(), "toggle"):
            self.assertIn("onclick = soopr-power --native-click " + name, lock)
        self.assertNotIn("onclick = soopr-power --lockscreen", lock)
        subprocess.run(["bash", "-n", HERE.parent / "install.sh"], check=True)


if __name__ == "__main__":
    unittest.main()
