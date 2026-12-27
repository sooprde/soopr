"""Transient media picker and active shortcut presentation regressions."""
import json
import runpy
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import soopr_shortcuts as shortcuts
import soopr_ui as ui


class Multimedia(unittest.TestCase):
    def test_playback_controls_follow_decoded_state_without_feedback(self):
        path = Path(self.enterContext(tempfile.TemporaryDirectory())) / "state.json"
        edits = []
        speed = ui.WallpaperSpeed(path, edits.append, "Speed")
        self.assertFalse(speed.get_visible())
        for moving in (False, True, False):
            path.write_text(json.dumps(dict(wallpaper="clip.gif", moving=moving, wallpaper_speed=0.1)))
            speed.refresh()
            self.assertEqual(speed.get_visible(), moving)
            if moving:
                self.assertEqual(speed.selector.get_selected(), 0)
                self.assertEqual(edits, [])
                for i in range(1, 8):
                    speed.selector.set_selected(i)
                speed.get_last_child().emit("clicked")
                self.assertEqual(edits, [0.25, 0.5, 1., 1.5, 2., 4., 8., 1.])
                speed.selector.set_selected(0)
                self.assertEqual(edits[-1], 0.1)
        self.assertEqual(ui.MOTION_SCALES, (0.25, 0.5, 1., 1.5, 2., 4., 8.))

    def test_picker_rejects_renamed_documents_before_publishing(self):
        picker = runpy.run_path(str(Path(__file__).with_name("soopr-wallpaper-picker")), run_name="test_media_picker")
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        library = root / "library"
        load = picker["import_image"]
        self.enterContext(patch.dict(load.__globals__, LIBRARY=library))
        with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 1, b"")) as run:
            for name in ("-broken.png", "report.mp4", "text.webp", "test;echo x.gif"):
                path = root / name
                path.write_text("# Not a wallpaper")
                with self.assertRaises(ValueError):
                    load(path)
                self.assertEqual(run.call_args.args[0][:3], ["sooprtheme", "thumbnail", "--"])
                self.assertFalse(run.call_args.kwargs.get("shell", False))
                self.assertEqual(list(library.iterdir()), [])
            for name in ("office.docx", "script", "image.svg", "test.md", "test.pdf", "music.mp3"):
                path = root / name
                path.write_text("Invalid")
                with self.assertRaises(ValueError):
                    load(path)
            self.assertEqual(run.call_count, 4)

    def test_picker_adds_media_filter_only_for_wallpapers(self):
        with patch.object(ui.Gio.Subprocess, "new") as spawn:
            for wallpaper in (True, False):
                ui.pick_path(None, "image", "Test", lambda *_: None, wallpaper=wallpaper)
                self.assertEqual("--wallpaper" in spawn.call_args.args[0], wallpaper)

    def test_active_shortcuts_search_conflicts_and_unbound(self):
        def binding(key, action, submap="default"):
            return {"flags": dict(on_release=False, locked=False, repeat=False),
                    "chord": key, "action": action, "submap": submap}
        record = {"Spawn": ["soopr-record", "toggle"]}
        shipped = [binding("Shift+Print", record), binding("Super+Q", "CloseActive")]
        custom = binding("Super+F6", record)
        active = [custom, custom, binding("Super+F6", "FocusNext"), binding("Super+F6", "Exit", "other")]
        rows = list(shortcuts.rows(active, shipped))
        self.assertEqual(len([r for r in rows if shortcuts.matches("super + f6", r)]), 3)
        self.assertEqual(len([r for r in rows if shortcuts.matches("conflict", r)]), 2)
        self.assertEqual([r[2] for r in rows if shortcuts.matches("recording", r)], ["Super+F6"])
        self.assertTrue(any(r[2] == "Unbound" and r[1] == "Close active" for r in rows))
        self.assertTrue(any(r[0] == "Local · Files" for r in rows))
        self.assertTrue(any(shortcuts.matches("shift+print", r) for r in shortcuts.rows(shipped, shipped)))
