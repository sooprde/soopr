"""Exercise the launchers without using the login seat or the host user bus."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import soopr_notifications as notifications
import soopr_panel

HERE = Path(__file__).parent


class SessionStartup(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def greeter(self):
        script = (HERE / "soopr-greeter-session").read_text().replace(
            '/run/user/$uid', str(self.root)).replace(
            '/usr/local/bin/sooprwm --greeter /usr/local/bin/soopr-greeter', '/usr/bin/env')
        return subprocess.run(["sh", "-c", script], text=True, capture_output=True,
                              env=dict(HOME="/", XDG_RUNTIME_DIR="/private", WAYLAND_DISPLAY="secret",
                                       DISPLAY=":55", GTK_USE_PORTAL="1", SOOPR_SOCKET="private",
                                       DBUS_SESSION_BUS_ADDRESS="unix:path=/private/bus",
                                       XDG_STATE_HOME="/.local/state", GREETD_SOCK="/fixture/greetd"))

    def test_greeter_allowlist_and_runtime(self):
        for _ in range(2):
            result = self.greeter()
            self.assertEqual(result.returncode, 0, result.stderr)
            env = dict(line.split("=", 1) for line in result.stdout.splitlines())
            for key in ("SOOPR_SOCKET", "DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
                self.assertNotIn(key, env)
            self.assertEqual(env["GREETD_SOCK"], "/fixture/greetd")
            self.assertEqual(env["XDG_RUNTIME_DIR"], str(self.root))
            self.assertEqual(env["GTK_USE_PORTAL"], "0")
            self.assertNotIn("/private", env["DBUS_SESSION_BUS_ADDRESS"])
            for key in ("HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"):
                path = Path(env[key])
                self.assertTrue(path.resolve().is_relative_to(self.root))
                self.assertEqual(path.stat().st_uid, os.getuid())
                self.assertEqual(path.stat().st_mode & 0o777, 0o700)

    def test_reject_insecure_or_redirected_runtime(self):
        self.root.chmod(0o755)
        self.assertNotEqual(self.greeter().returncode, 0)
        self.root.chmod(0o700)
        home = self.root / "soopr-greeter"
        home.symlink_to(self.root)
        self.assertNotEqual(self.greeter().returncode, 0)
        self.assertFalse((self.root / "state").exists())

    def test_activation_coalesces_and_leaves_foreign_owner_alone(self):
        with patch.object(notifications, "owner", side_effect=[None, ":1.5", ":1.6", ":1.6"]), \
                patch.object(notifications, "call", return_value=42) as call:
            notifications.session(None, True)
            call.assert_not_called()
            notifications.session(None, True)
            self.assertEqual([args.args[1] for args in call.call_args_list],
                             ["GetConnectionUnixProcessID"])

    def test_cleanup_does_not_signal_another_login(self):
        with patch.object(notifications, "owner", return_value=":1.5"), \
                patch.object(notifications, "call", return_value=os.getpid()), \
                patch.dict(os.environ, SOOPR_SOCKET=str(self.root / "unique.sock")), \
                patch.object(notifications.signal, "pidfd_send_signal") as send:
            notifications.session(None, False)
            send.assert_not_called()

    def test_passive_center_calls_cannot_activate(self):
        with patch.object(subprocess, "run") as run:
            soopr_panel.close_center()
            soopr_panel.center_call("ReloadConfig")
            self.assertEqual(run.call_count, 2)
            for args in run.call_args_list:
                self.assertIn("--auto-start=no", args.args[0])

    def test_compositor_failure_is_visible_and_propagated(self):
        script = self.root / "start-soopr"
        script.write_bytes((HERE / "start-soopr").read_bytes())
        wm = self.root / "sooprwm"
        wm.write_text("#!/bin/sh\necho 'seat unavailable' >&2\nexit 19\n")
        wm.chmod(0o700)
        result = subprocess.run(["sh", script], capture_output=True, text=True,
                                env=dict(HOME=str(self.root), PATH="/usr/bin",
                                         XDG_RUNTIME_DIR=str(self.root),
                                         DBUS_SESSION_BUS_ADDRESS="unix:path=/unused"))
        self.assertEqual(result.returncode, 19)
        self.assertIn("seat unavailable", result.stderr)
