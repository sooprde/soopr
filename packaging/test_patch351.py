"""Patch 3.5.1 regression tests. No external sockets, real PAM or package transactions."""
from datetime import datetime
import json
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, call, patch

import greetd_client as ipc
import soopr_login as login
from soopr_ui import Gdk, GLib, Gtk

HERE = Path(__file__).resolve().parent
LockScreen = runpy.run_path(str(HERE / "soopr-lock"))["LockScreen"]
Greeter = runpy.run_path(str(HERE / "soopr-greeter"))["Greeter"]
UpdatePanel = runpy.run_path(str(HERE / "soopr-settings"), run_name="settings351")["UpdatePanel"]


class UpdateTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name)
        self.cache = self.home / ".cache/soopr/updates.json"
        self.cache.parent.mkdir(parents=True)
        self.main = runpy.run_path(str(HERE / "soopr-check-updates"))["main"]
        self.net = Mock(return_value=True)
        self.ns = self.main.__globals__
        self.ns.update(CACHE=self.cache, reachable=self.net, dependency_error=Mock(return_value=""))
        self.child = self.enterContext(patch.object(subprocess, "Popen"))
        self.proc = self.child.return_value.__enter__.return_value
        self.proc.returncode = 2
        self.proc.communicate.return_value = (b"", b"")

    def result(self):
        return json.loads(self.cache.read_text())

    def test_exit_codes_and_private_cache(self):
        self.net.return_value = False
        db = self.cache.parent / "checkupdates-db"
        db.mkdir()
        (db / "db.lck").touch()
        self.proc.returncode = 0
        self.proc.communicate.return_value = (b"linux 1 -> 2\nfoo 3 -> 4\n", b"")
        self.main("--now")
        self.assertEqual(self.result()["count"], 2)
        self.assertEqual(self.result()["packages"][1]["new_version"], "4")
        self.assertEqual(self.child.call_args.kwargs["env"]["CHECKUPDATES_DB"], str(db))
        self.assertFalse((db / "db.lck").exists())
        self.proc.returncode = 2  # Ignore even unexpected stdout for exit 2.
        self.main("--now")
        self.assertEqual(self.result()["count"], 0)
        self.assertEqual(self.result()["status"], "ok")
        self.net.assert_not_called()

    def test_online_failure_vs_offline(self):
        for code in (1, 9):
            self.proc.returncode = code
            self.proc.communicate.return_value = (b"", b"Failed to sync mirror")
            for online, status in [(True, "error"), (False, "offline")]:
                self.net.return_value = online
                self.main("--now")
                self.assertEqual(self.result()["status"], status)
                if online:
                    self.assertIn("mirror", self.result()["error"])

    def test_online_timeout_kills_helpers_and_reports_mirror_error(self):
        self.proc.pid = 1234
        self.proc.communicate.side_effect = [subprocess.TimeoutExpired("checkupdates", 45), (b"", b"")]
        with patch("os.killpg") as kill:
            self.main("--now")
        kill.assert_called_once_with(1234, self.ns["signal"].SIGKILL)
        self.assertEqual(self.result()["status"], "error")
        self.assertIn("timed out", self.result()["error"])

    def test_missing_fakeroot_actionable_even_offline(self):
        check = runpy.run_path(str(HERE / "soopr-check-updates"))["dependency_error"]
        self.ns.update(dependency_error=check)
        with patch("shutil.which", side_effect=["/usr/bin/checkupdates", None]):
            self.main()
        self.assertEqual(self.result()["status"], "error")
        self.assertIn("Install fakeroot", self.result()["error"])
        self.net.assert_not_called()
        self.child.assert_not_called()

    def test_boot_wait_stops_on_first_success(self):
        self.net.side_effect = [False, False, True]
        with patch("time.sleep") as sleep:
            self.main()
        self.assertEqual(sleep.call_args_list, [call(3), call(6)])
        self.child.assert_called_once()
        self.assertEqual(self.result()["status"], "ok")

    def test_boot_wait_is_bounded_and_exits_offline(self):
        self.net.return_value = False
        with patch("time.sleep") as sleep:
            self.main()
        self.assertEqual(self.net.call_count, 7)
        self.assertLessEqual(sum(c.args[0] for c in sleep.call_args_list), 120)
        self.child.assert_not_called()
        self.assertEqual(self.result()["status"], "offline")

    def test_page_rechecks_only_missing_or_offline_cache(self):
        window = Mock()
        with patch.object(Path, "home", return_value=self.home):
            panel = UpdatePanel(window)
            self.addCleanup(panel.busy)
            window.submit.assert_not_called()
            for status in (None, "offline", "ok", "error"):
                if status:
                    report = self.ns["report"]({"offline": None, "ok": 2, "error": 1}[status],
                                               "", "Bad mirror")
                    self.cache.write_text(json.dumps(report))
                window.submit.reset_mock()
                panel.load(auto=True)
                if status in (None, "offline"):
                    task, done = window.submit.call_args.args
                    with patch.dict(task.__globals__, run=self.main_for_panel):
                        task()
                    done("")
                    window.submit.assert_called_once()
                    self.assertIsNone(panel.timer)
                else:
                    window.submit.assert_not_called()
                self.assertEqual(panel.summary.get_text(), "Bad mirror" if status == "error" else "Up to date")

    def main_for_panel(self, name, mode, **kwargs):
        self.assertEqual((name, mode), ("soopr-check-updates", "--if-online"))
        self.main(mode)


class LoginTests(unittest.TestCase):
    def window(self):
        window = Gtk.Window(decorated=False)
        self.addCleanup(window.destroy)
        return window

    def test_lock_clock_is_populated_before_map_and_updates_at_midnight(self):
        start = datetime(2026, 12, 21, 23, 59, 59)
        end = datetime(2026, 12, 22)
        window = self.window()
        with patch.object(login, "datetime") as now, patch.object(login, "work"):
            now.now.return_value = start
            view = LockScreen(window, Mock(), Mock())
            stack = view.form.get_parent()
            clock, date, form = list(stack)
            self.assertIs(form, view.form)
            self.assertFalse(form.has_css_class("glass"))
            self.assertEqual(clock.get_text(), "23:59")
            self.assertEqual(date.get_text(), start.strftime("%A, %d %B %Y"))
            with patch.object(GLib, "timeout_add", return_value=777) as schedule, \
                    patch.object(GLib, "source_remove") as remove:
                window.present()
                interval, tick = schedule.call_args.args
                self.assertEqual(interval, 1000)
                with patch.object(clock, "set_text") as change:
                    tick()
                    change.assert_not_called()
                now.now.return_value = end
                self.assertTrue(tick())
                self.assertEqual(clock.get_text(), "00:00")
                self.assertEqual(date.get_text(), end.strftime("%A, %d %B %Y"))
                window.set_visible(False)
                remove.assert_called_once_with(777)

    def test_keypad_in_lock_and_greeter(self):
        with patch.object(login, "work", lambda task, done: done(task())), \
                patch.object(login, "disk_swap", return_value=False), \
                patch.object(ipc, "human_users", return_value=["test"]):
            captured = []
            auth = Mock(side_effect=lambda value: captured.append(bytes(value)) or False)
            lock = LockScreen(self.window(), Mock(), auth)
            greeter = Greeter(self.window(), {}, preview=True)
            with patch.object(greeter.conversation, "submit", return_value=("error", "Retry")) as submit:
                for view in (lock, greeter):
                    entry = view.prompt.entry
                    controller = next(c for c in entry.observe_controllers()
                                      if isinstance(c, Gtk.EventControllerKey)
                                      and c.get_propagation_phase() == Gtk.PropagationPhase.CAPTURE)
                    def press(key):
                        return controller.emit("key-pressed", key, 0, Gdk.ModifierType(0))
                    self.assertFalse(press(Gdk.KEY_KP_End))
                    for n in range(10):
                        self.assertTrue(press(Gdk.KEY_KP_0 + n))
                    self.assertEqual(entry.get_text(), "0123456789")
                    self.assertTrue(press(Gdk.KEY_KP_Enter))
                auth.assert_called_once()
                self.assertEqual(captured, [b"0123456789"])
                self.assertEqual(submit.call_args.args[:2], ("test", "0123456789"))
