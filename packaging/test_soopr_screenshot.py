"""Exercise the transient helper without reading the desktop or clipboard."""
from datetime import datetime
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch


HERE = Path(__file__).resolve().parent
script = runpy.run_path(str(HERE / "soopr-screenshot"))


class ScreenshotTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.enterContext(patch.dict(os.environ, HOME=str(root), XDG_CACHE_HOME=str(root)))
        self.folder = root / "Pictures/Screenshots"
        theme = root / "soopr/theme"
        theme.mkdir(parents=True)
        (theme / "gtk4.css").write_text("@define-color accent_bg_color #abcdef;")
        self.windows = []
        self.commands = []
        self.selection = (0, "-80,20 120x30", "")
        self.png = b"\x89PNG\r\n\x1a\ncontent"
        self.enterContext(patch.object(subprocess, "run", side_effect=self.run_tool))

    def run_tool(self, args, **kw):
        self.commands.append(args)
        if args[0] == "slurp":
            return subprocess.CompletedProcess(args, *self.selection)
        if args[0] == "grim":
            Path(args[-1]).write_bytes(self.png)
        if args[0] == "wl-copy":
            self.assertEqual(kw["stdin"].read(), self.png)
        data = []
        if args == ["sooprctl", "monitors", "--json"]:
            data = [{"name": "HDMI-A-1"}, {"name": "DP-1", "focused": True}]
        if args == ["sooprctl", "window", "list", "--json"]:
            data = self.windows
        return subprocess.CompletedProcess(args, 0, json.dumps(data))

    def test_full_and_unfocused_window_use_active_output(self):
        with patch.dict(script["main"].__globals__) as env:
            class FixedClock:
                @staticmethod
                def now():
                    return datetime(2026, 12, 20, 9, 8, 7)
            env["datetime"] = FixedClock
            for mode in ("full", "window"):
                self.assertEqual(script["main"]([mode]), 0)
                self.assertEqual(self.commands[-3][:-1], ["grim", "-o", "DP-1"])
                self.assertEqual(self.commands[-2], ["wl-copy", "--type", "image/png"])
                self.assertEqual(self.commands[-1], ["sooprctl", "osd", "show", "custom",
                                                    "--value", "Screenshot copied"])
        self.assertEqual({p.name for p in self.folder.iterdir()},
                         {"soopr-20261220-090807.png", "soopr-20261220-090807-1.png"})

    def test_window_geometry_includes_fractional_edges(self):
        self.windows = [{"focused": False}, {"is_focused": True, "rect": {
            "x": -121.25, "y": 14.5, "width": 120, "height": 40.25}}]
        self.assertEqual(script["main"](["window"]), 0)
        self.assertEqual(self.commands[1][:-1], ["grim", "-g", "-122,14 121x41"])
        self.assertIsNone(script["window_geometry"]([{"focused": True, "rect": {}}]))

    def test_region_uses_current_accent_and_geometry(self):
        self.assertEqual(script["main"](["region"]), 0)
        self.assertIn("#abcdefff", self.commands[0])
        self.assertEqual(self.commands[1][:-1], ["grim", "-g", "-80,20 120x30"])

    def test_escape_has_no_side_effects(self):
        self.selection = (1, "", "selection cancelled\n")
        with patch("sys.stderr") as err:
            self.assertEqual(script["main"](["region"]), 0)
            err.write.assert_not_called()
        self.assertFalse(self.folder.exists())
        self.assertEqual(len(self.commands), 1)

    def test_empty_capture_and_invalid_cli(self):
        self.png = b""
        with patch("sys.stderr"):
            self.assertEqual(script["main"](["full"]), 1)
            with self.assertRaises(SystemExit):
                script["main"](["unknown"])
        self.assertEqual(list(self.folder.iterdir()), [])
        self.assertFalse(any(args[0] == "wl-copy" for args in self.commands))
