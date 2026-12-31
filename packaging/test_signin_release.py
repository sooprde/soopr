"""Release checks using synthetic credentials, temporary paths and fake sessions."""
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

import release_fixture
import soopr_auth
import soopr_login as login
import soopr_signin as signin
import soopr_version as versions
from soopr_ui import Gtk

HERE = Path(__file__).parent
locker = runpy.run_path(str(HERE / "soopr-lock"))
settings = runpy.run_path(str(HERE / "soopr-settings"), run_name="settings_signin_test")


class Retry(unittest.TestCase):
    def test_one_attempt_across_outputs_and_type_during_delay(self):
        lock, gate = Mock(), locker["Attempts"]()
        calls = []
        jobs = []
        def auth(value):
            calls.append(bytes(value))
            return len(calls) == 2
        with patch.object(login, "work"):
            windows = [Gtk.Window(), Gtk.Window()]
            for window in windows:
                self.addCleanup(window.destroy)
            first, second = [locker["LockScreen"](window, lock, auth, gate) for window in windows]
        with patch.object(login, "work", lambda task, done: jobs.append((task, done))):
            first.submit()
            self.assertEqual(jobs, [])
            first.prompt.entry.set_text("bad")
            first.submit()
            second.prompt.entry.set_text("next")
            for _ in range(6):
                first.submit()
                second.submit()
            self.assertEqual(len(jobs), 1)
            task, done = jobs.pop()
            done(task())
            lock.unlock.assert_not_called()
            self.assertEqual(second.prompt.entry.get_text(), "next")
            second.submit()
            task, done = jobs.pop()
            done(task())
            second.submit()
            self.assertEqual(calls, [b"bad", b"next"])
            self.assertEqual(jobs, [])
            lock.unlock.assert_called_once()

    def test_child_exit_alone_never_unlocks(self):
        for code, output, result in [(0, b"", None), (1, b"accepted", None), (-9, b"", None),
                                     (1, b"rejected", False), (0, b"accepted", True)]:
            with patch.object(subprocess, "run", return_value=Mock(returncode=code, stdout=output)) as run:
                self.assertIs(soopr_auth.authenticate(bytearray(b"fixture")), result)
                self.assertNotIn("fixture", str(run.call_args.args))
                self.assertEqual(run.call_args.kwargs["input"], b"fixture")

    def test_handoff_waits_for_success_and_finishes_with_frame_clock(self):
        greeter = runpy.run_path(str(HERE / "soopr-greeter"))["Greeter"]
        window = Gtk.Window()
        self.addCleanup(window.destroy)
        view = greeter(window, {}, preview=True)
        app = Mock()
        with patch.object(window, "get_application", return_value=app), \
                patch.object(window, "get_mapped", return_value=True), \
                patch.object(window, "add_tick_callback") as tick, \
                patch.object(login.GLib, "timeout_add") as timeout, \
                patch.object(login.GLib, "get_monotonic_time", return_value=1000):
            view.finished(("error", "Retry"))
            tick.assert_not_called()
            app.quit.assert_not_called()
            view.finished(("success", ""))
            cb = tick.call_args.args[0]
            clock = Mock()
            clock.get_frame_time.return_value = 181000
            self.assertTrue(cb(window, clock))
            self.assertGreater(view.form.get_parent().get_margin_bottom(), 0)
            self.assertLess(window.get_child().get_opacity(), 1)
            clock.get_frame_time.return_value = 361000
            self.assertFalse(cb(window, clock))
            app.quit.assert_called_once()
            self.assertEqual(timeout.call_args.args[0], 510)


class Cache(unittest.TestCase):
    def test_poster_bounds_speed_scale_and_kind(self):
        def read(header):
            return signin.read_poster(io.BytesIO(header.encode() + b" " + b"a"*64 + b"\n" + bytes(16)))
        self.assertEqual(read("SOOPR1 2 2 2 0.5 webp")[3:], (2., .5, "webp"))
        for fields in ("2 2 nan 1 gif", "4000 2 1 1 gif", "3 2 1 1 gif", "0 2 1 1 still",
                       "2 2 1 -1 still", "2 2 1 1 ../mp4", "2 2 1 1 https"):
            with self.assertRaises(ValueError):
                read("SOOPR1 " + fields)

    def test_reject_symlinks_hardlinks_permissions_and_wrong_owner(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        owner = root / "owner"
        owner.write_text(str(os.getuid()))
        self.enterContext(patch.multiple(signin, CACHE=root, OWNER=owner))
        self.enterContext(patch.object(Path, "lstat", return_value=Mock(
            st_mode=0o042770, st_uid=0, st_gid=os.getgid())))
        cache = root / "current"
        cache.symlink_to(owner)
        with self.assertRaises(OSError):
            signin.open_cache()
        cache.unlink()
        cache.hardlink_to(owner)
        cache.chmod(0o640)
        with self.assertRaises(ValueError):
            signin.open_cache()
        cache.unlink()
        cache.write_bytes(b"fixture")
        cache.chmod(0o644)
        with self.assertRaises(ValueError):
            signin.open_cache()
        cache.chmod(0o640)
        with signin.open_cache() as f:
            self.assertEqual(f.read(), b"fixture")
        owner.write_text(str(os.getuid()+1))
        with self.assertRaises(ValueError):
            signin.open_cache()

    def test_missing_cache_keeps_fallback_without_player(self):
        with patch.object(signin, "open_cache", side_effect=PermissionError()), \
                patch.object(subprocess, "Popen") as popen:
            image = Mock()
            wallpaper = signin.Wallpaper([image])
            wallpaper.close()
            self.assertFalse(wallpaper.worker.is_alive())
            image.set_paintable.assert_not_called()
            popen.assert_not_called()


class Release(unittest.TestCase):
    def test_installed_components_and_running_session(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        binary = root / "opt/custom/bin"
        binary.mkdir(parents=True)
        self.enterContext(patch.object(versions, "BIN", binary))
        version = "2.7.4-beta.1+arch"
        meta = binary.parent / "share/soopr/VERSION"
        meta.parent.mkdir(parents=True)
        meta.write_text("malformed")
        self.assertEqual(versions.installed_version(), versions.UNKNOWN)
        meta.write_text(version)
        for name in versions.COMPONENTS:
            release_fixture.binary(binary / name, version)
        self.assertEqual(versions.installed_version(), version)
        def run(*args, timeout):
            if "--json" in args:
                return json.dumps(dict(version="2.6.0"))
            return versions.query(*args, timeout=timeout)
        self.assertEqual(versions.compositor_version(run), f"Installed {version} · Running 2.6.0")
        release_fixture.binary(binary / "sooprtheme", "2.6.0")
        self.assertIn("sooprtheme 2.6.0", versions.installed_version())

    def test_links_are_exact_and_explicit(self):
        links = [
            "https://soopr.plooki.es",
            "https://github.com/sooprde/soopr/tree/main/docs",
            "https://github.com/sooprde/soopr",
            "https://plooki.es",
            "mailto:hi@plooki.es",
            "https://soopr.plooki.es/contact",
        ]
        self.assertEqual(list(dict(settings["ABOUT_LINKS"]).values()), links)
        with patch.object(settings["Gio"].Subprocess, "new") as launch:
            for link in links:
                settings["open_project_url"](link, self.fail)
                self.assertEqual(launch.call_args.args[0], ["xdg-open", link])
