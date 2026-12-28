"""Release UI regressions. Never open a browser or change the desktop config."""
import hashlib
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

import release_fixture
import soopr_shortcuts as shortcuts
import soopr_ui as ui
from soopr_ui import Gtk

HERE = Path(__file__).resolve().parent
settings = runpy.run_path(str(HERE / "soopr-settings"), run_name="settings_polish")
Settings = settings["Settings"]


def binding(chord, action, submap="default", **flags):
    return dict(chord=chord, action=action, submap=submap,
                flags=dict(dict(locked=False, on_release=False, repeat=False), **flags))


def workspaces(mods="Super", follow=None):
    return [binding(f"{mods}+{i % 10}", {"Workspace": i} if follow is None else
                    {"MoveToWorkspace": dict(index=i, follow=follow)}) for i in range(1, 11)]


def globals_only(active):
    return [r for r in shortcuts.rows(active, []) if r.group.startswith("Global")]


class ShortcutPresentation(unittest.TestCase):
    def test_decades_search_and_follow(self):
        active = workspaces() + workspaces("Super+Shift", True) + workspaces("Super+Alt", False)
        rows = globals_only(active + [active[0], binding("Super+S", {"ToggleSpecial": "scratch"})])
        self.assertEqual(len(rows), 4)
        self.assertEqual({r.chord for r in rows},
                         {"Super+0–9", "Super+Shift+0–9", "Super+Alt+0–9", "Super+S"})
        for item in active:
            matches = [r for r in rows if shortcuts.matches(item["chord"].replace("+", " + "), r)]
            self.assertEqual(len(matches), 1)
            self.assertIn("0 selects Workspace 10", matches[0].detail)
            self.assertTrue(shortcuts.matches("workspace 10", matches[0]))
        self.assertEqual([r.chord for r in rows if shortcuts.matches("switch workspace 7", r)], ["Super+0–9"])
        self.assertEqual([r.chord for r in rows if shortcuts.matches("follow", r)], ["Super+Shift+0–9"])
        self.assertEqual([r.chord for r in rows if shortcuts.matches("stay", r)], ["Super+Alt+0–9"])

    def test_gaps_remaps_and_missing_actions(self):
        stock = workspaces()
        active = [b for b in stock if b["chord"] != "Super+5"]
        rows = globals_only(active)
        self.assertEqual({r.chord for r in rows}, {"Super+0", "Super+1–4", "Super+6–9"})
        self.assertFalse(any(shortcuts.matches("Super+5", r) for r in rows))
        unbound = [r for r in shortcuts.rows(active, stock) if r.chord == "Unbound"]
        self.assertEqual([r.detail for r in unbound], ["Workspace 5"])
        rows = globals_only(active + [binding("Alt+2", {"Workspace": 5})])
        self.assertEqual([r.detail for r in rows if shortcuts.matches("Alt+2", r)], ["Workspace 5"])

    def test_conflicts_flags_and_modifiers_break_ranges(self):
        for override in [binding("Alt+5", {"Workspace": 5}),
                         binding("Super+5", {"Workspace": 5}, "special"),
                         binding("Super+5", {"Workspace": 5}, repeat=True),
                         binding("Super+5", {"Workspace": 5}, on_release=True)]:
            active = workspaces()
            active[4] = override
            self.assertFalse(any("0–9" in r.chord for r in globals_only(active)))
        rows = globals_only(workspaces() + [binding("Super+5", "Exit")])
        self.assertEqual(len([r for r in rows if "Conflict" in r.detail]), 2)
        self.assertFalse(any("0–9" in r.chord for r in rows))

    def test_direction_and_step_semantics(self):
        active = [binding("Super+" + key, {"Focus": key}) for key in shortcuts.DIRECTIONS]
        active.extend([binding("Shift+H", {"Swap": "Left"}), binding("Shift+L", {"Swap": "Right"}),
                       binding("Shift+K", {"Swap": "Down"}),
                       binding("Alt+Left", {"Resize": dict(dx=-20, dy=0)}),
                       binding("Alt+Right", {"Resize": dict(dx=30, dy=0)})])
        rows = globals_only(active)
        self.assertEqual(len(rows), 5)
        self.assertEqual([r.title for r in rows if shortcuts.matches("super+up", r)], ["Focus window"])
        self.assertIn("Shift+H / L", [r.chord for r in rows])
        self.assertIn("Shift+K", [r.chord for r in rows])

    def test_command_alternatives_require_identical_arguments(self):
        active = [binding("Super+T", {"Spawn": ["kitty"]}),
                  binding("Super+Return", {"Spawn": ["kitty"]}),
                  binding("Super+Y", {"Spawn": ["kitty", "-e", "example"]})]
        rows = globals_only(active)
        self.assertEqual([r.chord for r in rows], ["Super+T / Super+Return", "Super+Y"])
        self.assertTrue(shortcuts.matches("super + return", rows[0]))

    def test_commands_are_tooltips(self):
        item = binding("Super+B", {"Spawn": ["sh", "-c", "firefox || chromium"]})
        for active in ([item], []):
            row = next(shortcuts.rows(active, [item]))
            self.assertNotIn("firefox", " ".join(row[:4]))
            self.assertEqual(row.tooltip, "sh -c 'firefox || chromium'")


class Branding(unittest.TestCase):
    def test_versions_use_binary_metadata(self):
        run = Mock(side_effect=[OSError(), "sooprctl 2.7.4-beta"])
        with patch.dict(Settings.__init__.__globals__, run=run):
            self.assertEqual(settings["installed_version"](), "2.7.4-beta")
        self.assertTrue(all(c.args[1] == "--version" for c in run.call_args_list))

    def test_about_refresh_and_click(self):
        temp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        state = temp / "state.json"
        cfg = temp / "soopr.toml"
        cfg.write_text("[theme]\npreset='dark'\n")
        run = Mock(return_value="sooprwm 2.3.1")
        self.enterContext(patch.dict(Settings.__init__.__globals__, THEME=temp, CONFIG=cfg, run=run))
        self.enterContext(patch.object(Settings, "submit",
                          lambda self, task, callback=None, **kw: callback(task()) if callback else task()))
        svg = self.enterContext(patch.object(ui, "brand_svg", wraps=ui.brand_svg))
        window = Settings(None, "about")
        self.addCleanup(window.destroy)
        self.addCleanup(window.shutdown)
        self.assertEqual(window.index, len(settings["CATEGORIES"]) - 1)
        self.assertIn("2.3.1", window.page.get_first_child().get_last_child().get_text())
        for name, color in (("light", "cyan"), ("dark", "white"),
                            ("catppuccin-latte", "cyan"), ("catppuccin-mocha", "white")):
            state.write_text(json.dumps({"preset": name}))
            window.theme_changed(None, ui.Gio.File.new_for_path(str(state)), None)
            self.assertEqual(svg.call_args.args[0], f"soopr-mark-{color}.svg")
            self.assertIsInstance(window.logo_box.get_first_child(), Gtk.DrawingArea)
        self.assertEqual(run.call_count, 1)
        contact = window.page.get_last_child().get_last_child().get_child()
        with patch.object(ui.Gio.Subprocess, "new") as launch:
            contact.emit("clicked")
            self.assertEqual(launch.call_args.args[0], ["xdg-open", "https://soopr.plooki.es/contact"])
            process = launch.return_value
            process.wait_check_finish.side_effect = ui.GLib.Error("no browser")
            process.wait_check_async.call_args.args[1](process, None)
            self.assertIn("browser", window.notice.get_text())
            failed = Mock()
            settings["open_project_url"]("file:///tmp/example", failed)
            failed.assert_called_once()
            launch.assert_called_once()

    def test_dock_icons_and_transparency(self):
        for key, alias in (("soopr-settings", "org.soopr.Settings.desktop"),
                           ("soopr-files", "org.soopr.Files"), ("soopy", "org.soopr.Soopy")):
            self.assertTrue(ui.dock_art()[key])
            self.assertIsInstance(ui.dock_icon(alias, 48), Gtk.DrawingArea)
            for size in (32, 40, 48, 64, 136):
                surface = ui.cairo.ImageSurface(ui.cairo.FORMAT_ARGB32, size, size)
                cr = ui.cairo.Context(surface)
                cr.scale(size / 32, size / 32)
                ui.draw_dock_icon(cr, ui.dock_art()[key], (1, 1, 1))
                alpha = bytes(surface.get_data())[3::4]
                self.assertEqual(alpha[0], 0)
                self.assertGreaterEqual(max(alpha), 240)
                self.assertTrue(any(0 < byte < 255 for byte in alpha))
        self.assertIsNone(ui.dock_icon("kitty-open.desktop", 32))
        self.assertIsNone(ui.dock_icon("firefox", 32))

    def test_official_vectors_render_with_original_colors_and_alpha(self):
        expected = {
            "soopr-mark-white.svg": ("bc9282c4186b264b88eb92255308bb8341d9f505ad7351f5176bf680886e9e01", "f5fafa"),
            "soopr-mark-cyan.svg": ("4d4eda28aecd7c60c7b85c5deec7f7d065c4348db70990a861fd37578f00592a", "30cdea"),
            "soopr-kitty.svg": ("5f7348cae18b63e53942d2094b4bee243b22667d580617734e1cac6a9a3ba26b", "f5fafa"),
        }
        for name, (digest, color) in expected.items():
            self.assertEqual(hashlib.sha256((ui.branding_dir() / name).read_bytes()).hexdigest(), digest)
            # Capture the GTK draw callback, then render the original through librsvg.
            with patch.object(Gtk, "DrawingArea") as area:
                widget = ui.dock_icon("kitty.desktop", 64) if "kitty" in name else ui.brand_svg(name, 64)
                widget.get_color.return_value.red = 1
                draw = area.return_value.set_draw_func.call_args.args[0]
            for scale in (1, 1.25, 1.5, 2):
                side = int(64 * scale)
                surface = ui.cairo.ImageSurface(ui.cairo.FORMAT_ARGB32, side, side)
                cr = ui.cairo.Context(surface)
                cr.scale(scale, scale)
                draw(widget, cr, 64, 64)
                pixels = bytes(surface.get_data())
                self.assertEqual(pixels[:4], bytes(4))
                self.assertIn(bytes.fromhex(color)[::-1] + bytes([255]), pixels)
                self.assertTrue(any(0 < a < 255 for a in pixels[3::4]))

    def test_isolated_branding_install_and_optional_files(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        branding = root / "assets/branding"
        branding.mkdir(parents=True)
        source = HERE.parent / "assets/branding"
        for name in ("dock.json", "soopr-kitty.svg", "soopr-mark-cyan.svg", "soopr-mark-white.svg"):
            shutil.copy(source / name, branding)
        script = (HERE.parent / "install.sh").read_text()
        start = script.index("for asset in dock.json")
        block = script[start:script.index("\ndone", start) + 5]
        prefix = root / "stage/custom"
        share = prefix / "share/soopr"
        for _ in range(2):
            subprocess.run(["bash", "-eu", "-s", "--", str(root), str(share)],
                           input='REPO_ROOT=$1; SHARE_DIR=$2; SUDO=(); run_cmd() { "$@"; }\n' + block,
                           text=True, check=True)
        with patch.object(ui, "__file__", str(prefix / "bin/soopr_ui.py")):
            self.assertEqual(ui.branding_dir(), share / "branding")
            for path in branding.iterdir():
                self.assertEqual(path.read_bytes(), (ui.branding_dir() / path.name).read_bytes())
            for name in ("Kitty.desktop", "net.kovidgoyal.kitty", "kitty"):
                self.assertIsInstance(ui.dock_icon(name, 40), Gtk.DrawingArea)
            (ui.branding_dir() / "soopr-kitty.svg").unlink()
            self.assertIsNone(ui.dock_icon("kitty", 40))
            self.assertIsNone(ui.brand_svg("absent.svg", 76))


class RuntimeCompatibility(unittest.TestCase):
    def test_skip_build_stops_before_copy_on_unresolved_last_binary(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        release = root / "target/release"
        release.mkdir(parents=True)
        script = root / "install.sh"
        shutil.copy2(HERE.parent / "install.sh", script)
        shutil.copy2(HERE.parent / "Cargo.toml", root)
        for name in ("sooprwm", "sooprctl", "sooprtheme"):
            release_fixture.binary(release / name)
        # Simulate the successful exit status ldd can return for missing libraries.
        probe = root / "ldd"
        probe.write_text('#!/bin/bash\nif [[ ${!#} == */sooprtheme ]]; then echo "libexample.so.3 => not found"; fi\n')
        probe.chmod(0o755)
        stage = root / "stage"
        previous = stage / "usr/local/bin/sooprwm"
        previous.parent.mkdir(parents=True)
        previous.write_text("unchanged")
        result = subprocess.run(["bash", str(script), "--non-interactive", "--skip-deps", "--skip-build",
                                 "--destdir", str(stage), "--prefix", "/usr/local"],
                                env=dict(os.environ, PATH=f"{root}:/usr/bin", HOME=str(root)),
                                capture_output=True, text=True, timeout=15)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("libexample.so.3", result.stderr)
        self.assertIn("sooprtheme", result.stderr)
        self.assertEqual(previous.read_text(), "unchanged")

    def test_lock_screen_and_directional_search(self):
        active = [binding("Super+L", {"Spawn": ["soopr-lock"]}),
                  binding("Super+Alt+L", {"Focus": "Right"})]
        active += [binding("Super+" + key, {"Focus": key}) for key in shortcuts.DIRECTIONS]
        rows = globals_only(active)
        self.assertFalse(any("Conflict" in r.detail for r in rows))
        for query, action in (("Super + L", "Lock screen"), ("Super+Alt+L", "Focus window"),
                              ("Super+Right", "Focus window")):
            self.assertEqual([r.title for r in rows if shortcuts.matches(query, r)], [action])
