"""Only synthetic Pacman records and unprivileged child processes."""
import fcntl
import os
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

from soopr_updates import Transaction, capture
from soopr_ui import Gtk

settings = runpy.run_path(str(Path(__file__).with_name("soopr-settings")), run_name="update_tests")


class ProgressTests(unittest.TestCase):
    def setUp(self):
        self.tx = Transaction()

    def sample(self, text):
        self.tx.feed(text)
        return self.tx.drain()[:2]

    def test_parallel_aggregate_not_file_average(self):
        self.assertEqual(self.sample(":: Retrieving packages...\nfirst [###] 100%\rsecond [ ] 0%\r"),
                         ("Downloading packages", None))
        self.sample("\x1b[2ATot")
        self.assertEqual(self.sample("al ( 1/20) 25.4 MiB [## ] 84%\r"), ("Downloading packages", 84))
        self.assertEqual(self.sample("second [####] 100%\r")[1], 84)
        self.assertIsNone(self.sample("warning: retrying transfer\n")[1])
        self.assertEqual(self.sample("Total ( 0/23)  8 MiB [# ] 7%\r")[1], 7)
        self.assertEqual(self.sample("Total (23/23) [###] 100%\r")[1], 99)

    def test_split_bar_no_newline_and_unreliable_total(self):
        self.sample(":: Retrieving packages...\nTotal (1/4) [##] 4")
        self.assertEqual(self.sample("8%")[1], 48)
        self.assertIsNone(self.sample("\rTotal (0/0) [##] 75%")[1])
        self.assertIsNone(self.sample("\rTotal (1/2) [##] 105%")[1])

    def test_concurrent_check_prevents_upgrade_start(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(Path, "home", return_value=Path(tmp)), \
                patch("soopr_updates.capture") as fake:
            lock = Path(tmp) / ".cache/soopr/updates.lock"
            lock.parent.mkdir(parents=True)
            with lock.open("a") as handle:
                fcntl.flock(handle, fcntl.LOCK_EX)
                with self.assertRaisesRegex(RuntimeError, "already running"):
                    settings["privileged"](("fixture",), b"test", self.tx)
                fake.assert_not_called()

    def test_unwritable_log_cannot_abort_child(self):
        with tempfile.TemporaryDirectory() as tmp:
            file = Path(tmp) / "occupied"
            file.touch()
            cmd = [sys.executable, "-c", "print('completed')"]
            code, _ = capture(cmd, None, os.environ, self.tx, file)
            self.assertEqual(code, 0)
            self.assertIsNone(self.tx.log_path)
            self.assertIn("completed", self.tx.drain()[2])

    def test_cached_upgrade_and_hooks(self):
        self.assertEqual(self.sample(":: Synchronizing package databases...\r\n"),
                         ("Synchronizing package databases", None))
        self.assertEqual(self.sample("( 3/10) checking package integrity [##  ] 30%\r"),
                         ("Verifying package integrity", 30))
        self.assertEqual(self.sample(":: Processing package changes...\n(2/4) upgrading a [# ] 50%\r"),
                         ("Updating system", 37))
        self.assertEqual(self.sample("(4/4) installing b [###] 100%\r")[1], 99)
        self.assertEqual(self.sample(":: Running post-transaction hooks...\n(2/4) Rebuilding...\n"),
                         ("Running post-transaction hooks", 25))
        self.assertEqual(self.sample("(4/4) Reloading...\nTotal (2/2) [###] 100%\r")[1], 75)
        self.sample("error: command failed to execute correctly\n")
        self.assertTrue(self.tx.hook_failed)

    def test_unknown_and_revised_totals(self):
        for line in ("localized text 74%", "(4/0) upgrading a [ ] 30%", "(99/4) upgrading a"):
            self.assertIsNone(self.sample(line + "\n")[1])
        self.assertEqual(self.sample("(2/4) upgrading a [#] 20%\r")[1], 30)
        self.assertEqual(self.sample("(2/8) upgrading a [#] 20%\r")[1], 15)
        self.assertIsNone(self.sample(":: Running post-transaction hooks...\n")[1])

    def test_pty_private_full_log_and_bounded_preview(self):
        with tempfile.TemporaryDirectory() as directory:
            cmd = [sys.executable, "-c", """
import os, sys
assert os.isatty(1) and not os.isatty(0)
assert sys.stdin.readline().strip() == 'fake-secret'
print('begin')
print('package output\\n' * 12000)
print(':: Retrieving packages...')
print('Total (1/3) [## ] 61%', end='\\r')
sys.exit(7)
"""]
            code, _ = capture(cmd, b"fake-secret\n", os.environ, self.tx, Path(directory))
            self.assertEqual(code, 7)
            _, pct, preview = self.tx.drain()
            self.assertEqual(pct, 61)
            self.assertLessEqual(len(preview), 112000)
            data = self.tx.log_path.read_bytes()
            self.assertTrue(data.startswith(b"begin"))
            self.assertNotIn(b"fake-secret", data)
            self.assertEqual(data.count(b"package output"), 12000)
            self.assertEqual(self.tx.log_path.stat().st_mode & 0o777, 0o600)

    def test_privileged_invocation_and_failure(self):
        run = settings["privileged"]
        args = ("/usr/bin/pacman", "-Syu", "--noconfirm")
        with tempfile.TemporaryDirectory() as tmp, patch.object(Path, "home", return_value=Path(tmp)), \
                patch("soopr_updates.capture") as fake:
            for code in (-2, 1, 130):
                fake.return_value = (code, "")
                with self.assertRaisesRegex(RuntimeError, f"exit {code}"):
                    run(args, b"fixture", self.tx)
            fake.return_value = (0, "")
            self.assertTrue(run(args, b"fixture", self.tx))
            self.assertEqual(fake.call_args.args[0], ["/usr/bin/sudo", "-S", "-p", "", *args])
            self.assertEqual(fake.call_args.args[2]["LC_ALL"], "C")
            self.tx.hook_failed = True
            with self.assertRaisesRegex(RuntimeError, "hook failed"):
                run(args, b"fixture", self.tx)


class UpdatePanelTests(unittest.TestCase):
    def setUp(self):
        self.window = Mock()
        self.panel = settings["UpdatePanel"](self.window)
        self.addCleanup(self.panel.busy)

    def test_manual_output_state_across_checks_navigation_and_failure(self):
        panel = self.panel
        self.assertFalse(panel.output.get_expanded())
        panel.refresh()
        panel.start_upgrade()
        self.window.authorize.assert_not_called()
        self.assertFalse(panel.output.get_expanded())
        self.window.submit.call_args.args[1]("")
        panel.start_upgrade()
        panel.start_upgrade()
        self.window.authorize.assert_called_once()
        self.assertFalse(panel.output.get_expanded())
        page = Gtk.Box()
        page.append(panel)
        tx = panel.transaction
        for i in range(500):
            tx.feed("fixture line\r")
        self.assertEqual(panel.log.get_buffer().get_char_count(), 0)
        page.remove(panel)
        panel.pulse()
        self.assertGreater(panel.log.get_buffer().get_char_count(), 500)
        self.assertFalse(panel.output.get_expanded())
        page.append(panel)
        panel.output.set_expanded(True)
        tx.feed(":: Retrieving packages...\nTotal (1/4) [# ] 8%\r")
        panel.pulse()
        self.assertTrue(panel.output.get_expanded())
        self.assertEqual(panel.percentage.get_text(), "8%")
        panel.output.set_expanded(False)
        self.window.authorize.call_args.args[2](False)
        self.assertFalse(panel.output.get_expanded())
        self.assertIn("failed", panel.phase.get_text())
        self.assertNotEqual(panel.percentage.get_text(), "100%")
        self.assertIsNone(panel.timer)

    def test_only_success_reaches_100_and_retains_manual_choice(self):
        for expanded in (False, True):
            panel = self.panel
            panel.output.set_expanded(expanded)
            panel.start_upgrade()
            panel.transaction.feed(":: Retrieving packages...\nTotal (2/2) [##] 100%\r")
            panel.pulse()
            self.assertEqual(panel.percentage.get_text(), "99%")
            panel.transaction.feed(":: Running post-transaction hooks...\n")
            panel.pulse()
            self.assertEqual(panel.percentage.get_text(), "—")
            self.window.authorize.call_args.args[2](True)
            self.assertEqual(panel.percentage.get_text(), "100%")
            self.window.submit.call_args.args[1]("")
            self.assertEqual(panel.progress.get_fraction(), 1)
            self.assertEqual(panel.output.get_expanded(), expanded)
            self.assertIsNone(panel.timer)
