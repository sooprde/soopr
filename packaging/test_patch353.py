"""Patch 3.5.3. All writable kernel and boot paths are temporary fixtures."""
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

import soopr_swap as swap
from soopr_ui import Gtk

HERE = Path(__file__).resolve().parent
Settings = runpy.run_path(str(HERE / "soopr-settings"), run_name="settings353")["Settings"]
with patch.object(sys, "path", sys.path.copy()):
    helper = runpy.run_path(str(HERE / "soopr-swap-helper"))["main"].__globals__


class Fixture(unittest.TestCase):
    def setUp(self):
        tmp = self.enterContext(tempfile.TemporaryDirectory())
        self.root = Path(tmp)
        for key in ("VM", "SWAPS", "ZSWAP", "STATE", "BLOCK", "DEBUG"):
            path = self.root / getattr(swap, key).relative_to("/")
            path.parent.mkdir(parents=True, exist_ok=True)
            self.enterContext(patch.object(swap, key, path))
        for path in (swap.VM, swap.ZSWAP, swap.BLOCK, swap.DEBUG):
            path.mkdir(exist_ok=True)
        for key, value in (("swappiness", 55), ("page-cluster", 3),
                           ("watermark_boost_factor", 15000), ("watermark_scale_factor", 10)):
            (swap.VM / key).write_text(str(value))
        (swap.ZSWAP / "max_pool_percent").write_text("19")
        self.shrinker = swap.ZSWAP / "shrinker_enabled"
        self.shrinker.write_text("N")
        paths = {key: self.root / path.relative_to("/") for key, path in helper.items()
                 if isinstance(path, Path) and path.is_absolute()}
        self.enterContext(patch.dict(helper, **paths))
        self.sysctl = helper["SYSCTL"]
        self.rules = helper["TMPFILES"]
        self.enterContext(patch.object(subprocess, "run", side_effect=AssertionError("unexpected command")))
        self.activate([], "N")

    def activate(self, paths, enabled):
        swap.SWAPS.write_text("Filename Type Size Used Priority\n" +
                              "".join(f"{p} partition 4096 0 -2\n" for p in paths))
        (swap.ZSWAP / "enabled").write_text(enabled + "\n")


class DetectionTests(Fixture):
    def test_active_devices_take_precedence_over_module_flag(self):
        for paths, flag, kind in (
            ([], "Y", "none"), ([], "0", "none"),
            (["/dev/zram1"], "N", "zram"), ([swap.ZRAM, swap.DISK], "Y", "zram"),
            ([swap.DISK, swap.ZRAM], "N", "zram"), (["/swapfile"], "1", "zswap"),
            (["/dev/dm-1"], "Y", "zswap"), (["/dev/nvme0n1p3"], "N", "disk"),
            ([swap.DISK], "0", "disk"),
        ):
            with self.subTest(paths=paths, flag=flag):
                self.activate(paths, flag)
                self.assertEqual(swap.backend(swap.devices(), swap.enabled()), kind)
        (swap.ZSWAP / "enabled").unlink()
        self.assertEqual(swap.backend(swap.devices(), swap.enabled()), "disk")
        swap.SWAPS.write_text("")
        with self.assertRaises(ValueError):
            swap.devices()

    def test_optional_stats(self):
        (swap.BLOCK / "zram0").mkdir()
        (swap.BLOCK / "zram0/mm_stat").write_text("8192 2048 4096 0 0 0")
        self.assertEqual(swap.live_settings("zram", [swap.ZRAM])["ratio"], 4)
        (swap.DEBUG / "pool_total_size").write_text("1048576")
        values = swap.live_settings("zswap", [swap.DISK])
        self.assertEqual(values, {"swappiness": "55", "page-cluster": "3",
                                  "max_pool_percent": "19", "shrinker_enabled": "N",
                                  "pool_total_size": "1048576"})
        self.shrinker.unlink()
        (swap.DEBUG / "pool_total_size").unlink()
        values = swap.live_settings("zswap", [swap.DISK])
        self.assertIsNone(values["shrinker_enabled"])
        self.assertIsNone(values["pool_total_size"])


class ProfileTests(Fixture):
    def test_reject_before_privilege_or_io(self):
        with patch.object(os, "geteuid") as uid, patch.object(swap, "devices") as devices:
            for args in ([], ["set-profile"], ["set-profile", "balanced", "vm.swappiness=1"],
                         ["disable", "other"], *[["set-profile", name] for name in
                         ("", "BALANCED", "balanced\n", "aggressive;id", "vm.swappiness", "100")]):
                with self.subTest(args=args), self.assertRaises(ValueError):
                    helper["main"](args)
            uid.assert_not_called()
            devices.assert_not_called()
        with self.assertRaisesRegex(ValueError, "Enable swap"):
            helper["set_profile"]("aggressive")
        self.assertFalse(swap.STATE.exists())

    def test_every_profile_live_and_persistent(self):
        for paths, flag, levels, clusters, supported in (
            ([swap.ZRAM], "N", (60, 100, 150), (0, 0, 0), False),
            ([swap.DISK], "Y", (20, 60, 100), (1, 1, 0), True),
            ([swap.DISK], "Y", (20, 60, 100), (1, 1, 0), False),
            ([swap.DISK], "N", (10, 30, 60), (1, 1, 1), False),
        ):
            self.activate(paths, flag)
            if supported:
                self.shrinker.write_text("N")
            else:
                self.shrinker.unlink(missing_ok=True)
            for name, level, cluster, pool in zip(("conservative", "balanced", "aggressive"),
                                                   levels, clusters, (15, 20, 30)):
                with self.subTest(paths=paths, flag=flag, name=name, supported=supported):
                    helper["set_profile"](name)
                    self.assertEqual(swap.saved_profile(), name)
                    self.assertEqual(swap.STATE.stat().st_mode & 0o777, 0o644)
                    vm = {"swappiness": level, "page-cluster": cluster}
                    if paths == [swap.ZRAM] or flag == "Y":
                        vm["watermark_boost_factor"] = 0
                    if paths == [swap.ZRAM] and name != "conservative":
                        vm["watermark_scale_factor"] = 125
                    self.assertEqual(self.sysctl.read_text(), swap.MARK + "".join(
                        f"vm.{key} = {value}\n" for key, value in vm.items()))
                    for key, value in vm.items():
                        self.assertEqual((swap.VM / key).read_text(), str(value))
                    if flag == "Y":
                        expected = swap.MARK + f"w {swap.ZSWAP}/max_pool_percent - - - - {pool}\n"
                        self.assertEqual((swap.ZSWAP / "max_pool_percent").read_text(), str(pool))
                        if supported and name != "conservative":
                            expected += f"w {self.shrinker} - - - - Y\n"
                            self.assertEqual(self.shrinker.read_text(), "Y")
                        self.assertEqual(self.rules.read_text(), expected)
                    else:
                        self.assertFalse(self.rules.exists())
        self.assertEqual((swap.VM / "watermark_scale_factor").read_text(), "10")
        self.assertEqual((swap.VM / "watermark_boost_factor").read_text(), "15000")

    def test_conflicts_and_failed_publication_preserve_previous_state(self):
        self.activate([swap.DISK], "Y")
        self.sysctl.parent.mkdir()
        self.sysctl.write_text("admin override")
        with self.assertRaisesRegex(ValueError, "unmanaged"):
            helper["set_profile"]("balanced")
        self.assertEqual((swap.VM / "swappiness").read_text(), "55")
        self.sysctl.unlink()
        helper["set_profile"]("balanced")
        before = {path: path.read_bytes() for path in self.root.rglob("*") if path.is_file()}
        replace = os.replace

        def fail(source, target):
            if target == self.rules:
                raise OSError("full")
            replace(source, target)

        with patch.object(os, "replace", fail), self.assertRaisesRegex(OSError, "full"):
            helper["set_profile"]("aggressive")
        self.assertEqual(before, {path: path.read_bytes() for path in self.root.rglob("*") if path.is_file()})

    def test_plain_disk_fallback_does_not_inherit_zram_swappiness(self):
        self.activate([swap.ZRAM], "N")
        helper["set_profile"]("aggressive")
        for key in ("GENERATOR_BIN", "GENERATED_RAM"):
            helper[key].parent.mkdir(parents=True, exist_ok=True)
            helper[key].touch()
        helper["FILE"].parent.mkdir(parents=True, exist_ok=True)

        def systemctl(command, action, *units):
            if action == "stop":
                self.activate([], "N")
            if action == "start":
                self.activate([swap.DISK], "N")

        with patch.dict(helper, run=systemctl, prepare=lambda file, _: file.touch()), \
                patch.object(swap, "memory", return_value=dict(MemTotal=4096000, MemAvailable=3000000,
                                                               SwapTotal=4096, SwapFree=4096)), \
                self.assertRaisesRegex(ValueError, "did not match"):
            helper["apply"]("zswap", 4096, 20, 8192)
        self.assertEqual((swap.VM / "swappiness").read_text(), "60")
        self.assertEqual(self.sysctl.read_text(), swap.MARK + "vm.swappiness = 60\nvm.page-cluster = 1\n")
        self.assertFalse(self.rules.exists())
        self.assertTrue(helper["FILE"].exists())

    def test_switches_retune_before_activation_and_disable_restores_defaults(self):
        for key in ("GENERATOR_BIN", "GENERATED_RAM", "FILE"):
            helper[key].parent.mkdir(parents=True, exist_ok=True)
        helper["GENERATOR_BIN"].touch()
        helper["GENERATED_RAM"].touch()
        levels = []

        def systemctl(command, action, *units):
            self.assertEqual(command, "systemctl")
            if action == "stop":
                self.activate([], "N")
            if action == "start":
                levels.append(int((swap.VM / "swappiness").read_text()))
                ram = units == (helper["RAM_UNIT"],)
                self.activate([swap.ZRAM] if ram else [swap.DISK], "N" if ram else "Y")

        # Model a root-owned swapfile without running the suite as root.
        real_stat = Path.stat

        def stat(path, **kwargs):
            info = real_stat(path, **kwargs)
            if path == helper["FILE"]:
                return os.stat_result((*info[:4], 0, *info[5:]))
            return info

        with patch.dict(helper, run=systemctl, guidance=lambda: "resume",
                        prepare=lambda file, _: file.write_bytes(b"mock")), patch.object(Path, "stat", stat), \
                patch.object(swap, "memory", return_value=dict(MemTotal=4096000, MemAvailable=3000000,
                                                               SwapTotal=4096, SwapFree=4096)):
            helper["apply"]("zram", 4096, 90, 8192)
            self.assertEqual(swap.saved_profile(), "balanced")
            helper["set_profile"]("aggressive")
            helper["apply"]("zswap", 4096, 90, 8192)
            self.assertIn("max_pool_percent - - - - 30", self.rules.read_text())
            helper["apply"]("zram", 4096, 20, 8192)
            self.assertFalse(self.rules.exists())
            helper["apply"]("zswap", 4096, 20, 8192)
            self.assertEqual(levels, [100, 100, 150, 100])
            helper["apply"]("none", 0, 0, 0)
            self.assertEqual(swap.devices(), [])
            self.assertFalse(swap.enabled())
            self.assertFalse(self.sysctl.exists())
            self.assertFalse(self.rules.exists())
            self.assertEqual(swap.saved_profile(), "aggressive")
            self.assertEqual((swap.VM / "swappiness").read_text(), "55")
            self.assertEqual(self.shrinker.read_text(), "N")


def widgets(parent):
    for child in parent:
        yield child
        yield from widgets(child)


class CardTests(Fixture):
    def window(self):
        self.enterContext(patch.dict(Settings.load_style.__globals__, THEME=self.root, CONFIG=self.root / "config"))
        (self.root / "config").write_text("[theme]\nsurface_style = 'glass'\n")
        window = Settings(None, "swap")
        self.addCleanup(window.destroy)
        self.addCleanup(window.shutdown)
        return window

    def test_glass_presets_and_backend_states(self):
        window = self.window()
        errors = []
        window.provider.connect("parsing-error", lambda _, _section, error: errors.append(str(error)))
        for preset, bg, fg, accent in (
            ("dark", "#1e1e2e", "#f4f5ff", "#89b4fa"),
            ("light", "#f5f7fb", "#282c3a", "#2563eb"),
            ("catppuccin-mocha", "#1e1e2e", "#cdd6f4", "#89b4fa"),
            ("catppuccin-latte", "#eff1f5", "#4c4f69", "#1e66f5"),
        ):
            (self.root / "gtk4.css").write_text(
                f"@define-color window_bg_color {bg}; @define-color window_fg_color {fg}; "
                f"@define-color accent_bg_color {accent}; @define-color accent_fg_color {bg};")
            window.config["theme"]["preset"] = preset
            window.load_style()
            self.assertEqual(errors, [], preset)
            for paths, flag, status in (([swap.ZRAM], "Y", "Active: ZRAM"),
                                        ([swap.DISK], "Y", "Active: Zswap + Disk Swap"),
                                        ([swap.DISK], "N", "Active: Disk Swap"),
                                        ([], "Y", "No Swap Active")):
                with self.subTest(preset=preset, status=status):
                    self.activate(paths, flag)
                    window.show_page(7)
                    card = next(w for w in widgets(window.page) if w.has_css_class("reclaim"))
                    badge = next(w for w in widgets(card) if w.has_css_class("badge"))
                    self.assertEqual(badge.get_text(), status)
                    selector = next(w for w in card if w.has_css_class("segments"))
                    self.assertEqual(selector.get_sensitive(), bool(paths))
                    self.assertEqual([w.get_label() for w in selector],
                                     ["Conservative", "Balanced", "Aggressive"])
                    self.assertEqual([w.get_label() for w in selector if w.has_css_class("selected")],
                                     ["Balanced"])
                    labels = " ".join(w.get_text() for w in card if isinstance(w, Gtk.Label))
                    self.assertIn("swappiness  55", labels)
                    if not paths:
                        self.assertIn("Enable swap", labels)
                    if status.startswith("Active: Zswap"):
                        self.assertIn("Zswap pool  19%", labels)
                    minimum, _, _, _ = card.measure(Gtk.Orientation.HORIZONTAL, -1)
                    self.assertLess(minimum, 540)
                    self.assertGreater(card.measure(Gtk.Orientation.VERTICAL, 540)[0], 0)

    def test_click_refreshes_immediately_and_reopens(self):
        self.activate([swap.ZRAM], "N")
        window = self.window()
        run = Mock(side_effect=lambda *args, **kwargs: helper["set_profile"](args[-1]))

        def submit(job, finished, **_):
            finished(job())

        with patch.dict(Settings.swap_page.__globals__, run=run), patch.object(window, "submit", submit):
            next(w for w in widgets(window.page) if isinstance(w, Gtk.Button)
                 and w.get_label() == "Aggressive").emit("clicked")
            run.assert_called_once_with("/usr/bin/pkexec", "/usr/lib/soopr/soopr-swap-helper",
                                        "set-profile", "aggressive", timeout=None)
        for page in (window.page, self.window().page):
            self.assertTrue(any(isinstance(w, Gtk.Label) and "swappiness  150" in w.get_text()
                                for w in widgets(page)))
            self.assertTrue(any(isinstance(w, Gtk.Button) and w.get_label() == "Aggressive"
                                and w.has_css_class("selected") for w in widgets(page)))

    def test_switch_and_denied_profile_refresh_without_timer(self):
        self.activate([swap.ZRAM], "N")
        window = self.window()
        buttons = {w.get_label(): w for w in widgets(window.page) if isinstance(w, Gtk.Button)}
        badge = next(w for w in widgets(window.page) if w.has_css_class("badge"))
        with patch.object(window, "submit") as submit, patch.object(swap, "guard"):
            buttons["Aggressive"].emit("clicked")
            submit.call_args.kwargs["on_error"]()
            self.assertTrue(buttons["Balanced"].has_css_class("selected"))
            buttons["Zswap + Disk Swapfile"].emit("clicked")
            buttons["Apply"].emit("clicked")
            self.activate([swap.DISK], "Y")
            helper["set_profile"]("balanced")
            submit.call_args.args[1]("Applied")
            self.assertEqual(badge.get_text(), "Active: Zswap + Disk Swap")
            self.assertTrue(any(isinstance(w, Gtk.Label) and "Zswap pool  20%" in w.get_text()
                                for w in widgets(window.page)))
