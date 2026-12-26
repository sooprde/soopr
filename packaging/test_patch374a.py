"""Real GTK lifecycle tests with an isolated chooser and no wallpaper changes."""
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import soopr_ui as ui

HERE = Path(__file__).resolve().parent
PICKER = HERE / "soopr-wallpaper-picker"


class WallpaperPicker(unittest.TestCase):
    def test_upload_cancel_selection_and_late_callback(self):
        picker = runpy.run_path(str(PICKER), run_name="test_wallpaper")
        cls = picker["Picker"]
        with tempfile.TemporaryDirectory() as tmp, \
                patch.dict(cls.__init__.__globals__, THEME=Path(tmp), list_images=lambda: [],
                           close_panel=lambda: None), patch.object(ui.Gio.Subprocess, "new") as spawn:
            window = cls(None)
            try:
                for button, result in ((window.upload, None), (window.fab, Path(tmp) / "a b.png")):
                    button.emit("clicked")
                    self.assertEqual(spawn.call_args.args[0][:4],
                                     ["soopr-files", "--pick-image", "--title", "Add Wallpaper"])
                    self.assertTrue(window.get_sensitive())
                    self.assertFalse(window.content.get_sensitive())
                    child = spawn.return_value
                    child.get_successful.return_value = result is not None
                    child.get_exit_status.return_value = 0 if result else 1
                    child.communicate_utf8_finish.return_value = True, f"{result}\n" if result else "", None
                    with patch.object(window.work, "submit") as submit:
                        child.communicate_utf8_async.call_args.args[-1](child, None)
                        self.assertTrue(window.get_sensitive())
                        if result:
                            submit.assert_called_once_with(picker["import_image"], result)
                        else:
                            submit.assert_not_called()
                window.shutdown()
                with patch.object(window.work, "submit") as submit:
                    window.chosen(Path(tmp) / "late.png", None)
                    submit.assert_not_called()
            finally:
                window.shutdown()
                window.destroy()

    def test_close_and_sigterm_exit_even_with_blocked_thumbnail(self):
        code = """
import os, runpy, signal, sys, threading
from pathlib import Path
picker = runpy.run_path(sys.argv[1], run_name='picker_lifecycle')
main = picker['main']
ctx = main.__globals__
root = Path(os.environ['XDG_CONFIG_HOME'])
blocked = threading.Event()
def decode(path):
    blocked.set()
    threading.Event().wait(30)
ctx.update(thumbnail=decode, list_images=lambda: [(root / 'test.png', False)], close_panel=lambda: None)
cls = picker['Picker']
present = cls.present
def show(window):
    present(window)
    def exercise():
        if not blocked.is_set():
            return True
        if not (root / 'opened').exists():
            if window.content.get_sensitive():
                window.upload.emit('clicked')
            return True
        if os.environ['CASE'] == 'cancel':
            if not window.content.get_sensitive():
                return True
            window.close()
        else:
            os.kill(os.getpid(), signal.SIGTERM)
        return False
    picker['GLib'].timeout_add(20, exercise)
cls.present = show
sys.argv = [sys.argv[1]]
sys.exit(main())
"""
        for mode in ("cancel", "terminate"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as tmp:
                fake = Path(tmp) / "soopr-files"
                fake.write_text('#!/bin/sh\necho $$ > "$XDG_CONFIG_HOME/opened"\n'
                                'if [ "$CASE" = cancel ]; then exit 1; fi\nexec sleep 8\n')
                fake.chmod(0o700)
                env = dict(os.environ, XDG_CONFIG_HOME=tmp, XDG_CACHE_HOME=tmp, CASE=mode,
                           PYTHONPATH=str(HERE), PATH=tmp + ":" + os.environ["PATH"])
                result = subprocess.run([sys.executable, "-c", code, PICKER], env=env,
                                        capture_output=True, timeout=5, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn("Traceback", result.stderr)
                self.assertTrue((Path(tmp) / "opened").exists())
