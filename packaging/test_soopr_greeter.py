"""Login, protected surface and installer regressions. Never use the host login service."""
import json
import os
from pathlib import Path
import runpy
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import tomllib
import unittest
from unittest.mock import Mock, patch

import greetd_client as ipc
import soopr_login as login
from soopr_ui import Gdk, Gtk

HERE = Path(__file__).resolve().parent
INSTALL = HERE.parent / "install.sh"
Greeter = runpy.run_path(str(HERE / "soopr-greeter"))["Greeter"]
LockScreen = runpy.run_path(str(HERE / "soopr-lock"))["LockScreen"]


class Protocol(unittest.TestCase):
    def test_fragmented_handshake_retry_and_second_factor(self):
        prompt = lambda kind, text: dict(type="auth_message", auth_message_type=kind, auth_message=text)
        ok = dict(type="success")
        replies = [prompt("secret", "Password"), dict(type="error", error_type="auth_error",
                                                    description="Incorrect password"), ok,
                   prompt("info", "Hello"), prompt("error", "Notice"), prompt("secret", "Password"),
                   prompt("visible", "Challenge"), prompt("secret", "OTP"), ok, ok]
        received = []
        errors = []

        def server():
            try:
                conn, _ = listener.accept()
                with conn, conn.makefile("rb") as stream:
                    conn.settimeout(3)
                    for reply in replies:
                        size, = struct.unpack("@I", stream.read(4))
                        received.append(json.loads(stream.read(size)))
                        data = json.dumps(reply).encode()
                        frame = struct.pack("@I", len(data)) + data
                        for byte in frame:
                            conn.sendall(bytes([byte]))
            except Exception as error:
                errors.append(error)

        with tempfile.TemporaryDirectory() as tmp, socket.socket(socket.AF_UNIX) as listener:
            path = tmp + "/greetd"
            listener.bind(path)
            listener.listen()
            listener.settimeout(3)
            worker = threading.Thread(target=server)
            worker.start()
            with patch.dict(os.environ, GREETD_SOCK=path):
                client = ipc.GreetdClient(timeout=3)
            flow = ipc.Conversation(client)
            messages = []
            session = ipc.sessions()[0]

            def submit(password):
                return flow.submit("ana", password, session, lambda *args: messages.append(args))
            self.assertEqual(submit("bad"), ("error", "Incorrect password"))
            self.assertEqual(submit("sëcret"), ("visible", "Challenge"))
            self.assertEqual(submit("hello"), ("secret", "OTP"))
            self.assertEqual(submit("123"), ("success", ""))
            self.assertIsNone(client.sock)
            worker.join(4)
            self.assertFalse(worker.is_alive())
            self.assertFalse(errors)
        self.assertEqual(messages, [("info", "Hello"), ("error", "Notice")])
        create = dict(type="create_session", username="ana")
        answer = lambda value: dict(type="post_auth_message_response", response=value)
        self.assertEqual(received, [create, answer("bad"), dict(type="cancel_session"), create,
                                    answer(None), answer(None), answer("sëcret"), answer("hello"),
                                    answer("123"), dict(type="start_session", cmd=["start-soopr"],
                                                        env=list(session.env))])

    def test_bad_frame_resets_connection(self):
        for frame in (b"\x04", struct.pack("=I", 2**31), struct.pack("=I", 2) + b"{}"):
            client = ipc.GreetdClient("/unused")
            client.sock, peer = socket.socketpair()
            with peer:
                peer.sendall(frame)
                peer.shutdown(socket.SHUT_WR)
                with self.assertRaises((ConnectionError, ValueError)):
                    client.cancel_session()
                self.assertIsNone(client.sock)

    def test_session_start_rejection_cancels(self):
        client = Mock()
        client.create_session.return_value = dict(type="success")
        client.start_session.return_value = dict(type="error", description="Failed to start")
        self.assertEqual(ipc.Conversation(client).submit("ana", "", ipc.sessions()[0], Mock()),
                         ("error", "Failed to start"))
        client.cancel_session.assert_called_once()


class Catalog(unittest.TestCase):
    def test_uid_limits_and_non_login_shells(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "passwd"
            self.assertEqual(ipc.human_users(path), [])
            path.write_text("malformed\n" + "".join(
                f"{name}:x:{uid}:100::/home/{name}:{shell}\n"
                for name, uid, shell in (("alice", 1000, "/bin/sh"), ("bob", 60000, "/bin/bash"),
                                         ("system", 999, "/bin/sh"), ("guest", 60001, "/bin/sh"),
                                         ("false", 1001, "/bin/false"), ("locked", 1002, "/usr/bin/nologin"),
                                         ("broken", 1003, "/missing-shell"))))
            self.assertEqual(ipc.human_users(path), ["alice", "bob"])

    def test_desktop_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            wayland, x11 = Path(tmp) / "wayland", Path(tmp) / "x11"
            wayland.mkdir()
            x11.mkdir()
            (wayland / "broken.desktop").write_text("invalid")
            (wayland / "soopr.desktop").write_text("[Desktop Entry]\nName=soopr\nExec=start-soopr")
            (wayland / "example.desktop").write_text('[Desktop Entry]\nName=Example\nExec=wm "two words" %f')
            (wayland / "hidden.desktop").write_text("[Desktop Entry]\nName=Hide\nExec=hidden\nHidden=true")
            (x11 / "classic.desktop").write_text("[Desktop Entry]\nName=Classic\nExec=/usr/bin/classic")
            items = ipc.sessions(wayland, x11)
            self.assertEqual([s.name for s in items], ["soopr", "Example", "Classic (X11)"])
            self.assertEqual(items[0].cmd, ("start-soopr",))
            self.assertEqual(items[1].cmd, ("wm", "two words"))
            self.assertEqual(items[2].cmd, ("startx", "/usr/bin/classic", "--", "vt1"))
            self.assertIn("XDG_SESSION_TYPE=x11", items[2].env)


def immediate(task, done):
    done(task())


class Screens(unittest.TestCase):
    def screen(self, locked):
        window = Gtk.Window(css_classes=["shell"])
        self.addCleanup(window.destroy)
        if locked:
            with patch.object(login, "work", immediate), patch.object(login, "disk_swap", return_value=True), \
                    patch.object(login, "can_hibernate", return_value=True):
                return LockScreen(window, Mock(), Mock(return_value=False))
        return Greeter(window, {}, preview=True)

    def test_upward_menu_is_shared_and_dismisses(self):
        for locked in (True, False):
            screen = self.screen(locked)
            menu = screen.power
            self.assertIsInstance(menu, login.PowerMenu)
            box = menu.trigger.get_parent()
            self.assertEqual(box.get_orientation(), Gtk.Orientation.VERTICAL)
            self.assertEqual((box.get_halign(), box.get_valign()), (Gtk.Align.END, Gtk.Align.END))
            self.assertEqual(menu.trigger.get_prev_sibling(), menu.reveal)
            self.assertEqual(menu.reveal.get_transition_type(), Gtk.RevealerTransitionType.CROSSFADE)
            self.assertTrue(menu.card.has_css_class("glass"))
            self.assertEqual(menu.card.get_orientation(), Gtk.Orientation.VERTICAL)
            menu.trigger.emit("clicked")
            self.assertTrue(menu.open)
            self.assertEqual(list(menu.rows), ["Hibernate", "Reboot", "Shutdown"])
            for name, row in menu.rows.items():
                icon, text = row.get_child()
                self.assertIsInstance(icon, Gtk.DrawingArea)
                self.assertEqual(text.get_text(), name)
            menu.key(Gdk.KEY_Down)
            self.assertEqual(menu.window.get_focus(), menu.rows["Reboot"])
            menu.key(Gdk.KEY_Up)
            self.assertEqual(menu.window.get_focus(), menu.rows["Hibernate"])
            self.assertTrue(menu.key(Gdk.KEY_Escape))
            self.assertFalse(menu.open)
            menu.show(True)
            menu.dismiss(menu.rows["Shutdown"])
            self.assertTrue(menu.open)
            menu.dismiss(screen.prompt.entry)
            self.assertFalse(menu.open)

    def test_preview_never_dispatches_or_connects(self):
        view = self.screen(False)
        with patch.object(subprocess, "run") as run, patch.object(ipc.GreetdClient, "_request") as request, \
                patch.object(login, "work", immediate):
            for row in view.power.rows.values():
                view.power.show(True)
                row.grab_focus()
                self.assertTrue(view.power.key(Gdk.KEY_Return))
                self.assertFalse(view.power.open)
            view.prompt.entry.set_text("wrong")
            view.prompt.entry.emit("activate")
            self.assertTrue(view.prompt.entry.has_css_class("invalid"))
            self.assertFalse(view.prompt.entry.get_visibility())
            self.assertEqual(view.prompt.entry.get_text(), "")
            with patch.object(view.window, "get_application", return_value=Mock()) as app:
                view.prompt.entry.set_text("soopr")
                view.prompt.entry.emit("activate")
                app.return_value.quit.assert_called_once()
            self.assertTrue(view.accepted)
            run.assert_not_called()
            request.assert_not_called()

    def test_lock_only_unlocks_on_pam_success(self):
        view = self.screen(True)
        with patch.object(login, "work", immediate):
            view.prompt.entry.set_text("wrong")
            view.submit()
            view.lock.unlock.assert_not_called()
            self.assertTrue(view.prompt.entry.has_css_class("invalid"))
            captured = []
            view.authenticate.side_effect = lambda value: captured.append(bytes(value)) or True
            view.prompt.entry.set_text("correct")
            view.submit()
            self.assertEqual(captured, [b"correct"])
            self.assertFalse(any(view.authenticate.call_args.args[0]))
            view.lock.unlock.assert_called_once()

    def test_no_users_and_no_swap(self):
        with patch.object(ipc, "human_users", return_value=[]):
            window = Gtk.Window(css_classes=["shell"])
            self.addCleanup(window.destroy)
            view = Greeter(window, {})
            self.assertTrue(view.manual.get_visible())
            view.submit()
            self.assertIn("username", view.prompt.status.get_text())
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "swaps"
            path.write_text("Filename Type\n/dev/zram0 partition\n")
            self.assertFalse(login.disk_swap(path))
            path.write_text("Filename Type\n/swapfile file\n")
            self.assertTrue(login.disk_swap(path))

    def test_systemctl_argv_and_hidden_hibernate(self):
        view = self.screen(True)
        with patch.object(login, "work", immediate), patch.object(subprocess, "run") as run:
            for name, action in login.POWER.items():
                view.power.show(True)
                view.power.activate(name)
                run.assert_called_with(["systemctl", action], check=True, timeout=20)
            run.reset_mock()
            view.power.rows["Hibernate"].set_visible(False)
            view.power.show(True)
            view.power.activate("Hibernate")
            run.assert_not_called()

    def test_preview_process_all_presets(self):
        # Close through GTK after the first frame, without adding a production test timer.
        script = """
from soopr_ui import GLib, Gtk
import runpy, sys
def close():
    for window in Gtk.Window.list_toplevels():
        if window.get_title() == "soopr-greeter" and window.get_width() > 0:
            print("mapped", flush=True)
            window.close()
            return False
    return True
GLib.timeout_add(150, close)
sys.argv[0] = "soopr-greeter"
runpy.run_path(sys.argv[0], run_name="__main__")
"""
        for preset in login.PRESETS:
            with self.subTest(preset=preset):
                self.assertIn("0.55", login.palette({"surface_opacity": "55%"}, preset))
                with subprocess.Popen([sys.executable, "-c", script, "--preview", "--preset", preset],
                                      cwd=HERE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                      text=True, start_new_session=True) as proc:
                    try:
                        stdout, stderr = proc.communicate(timeout=8)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        raise
                    self.assertEqual(proc.returncode, 0, stderr)
                    self.assertIn("mapped", stdout)
                    self.assertNotIn("Traceback", stderr)
                    with self.assertRaises(ProcessLookupError):
                        os.killpg(proc.pid, 0)


class Install(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.config = self.root / "etc/greetd/config.toml"
        self.theme = self.root / "etc/soopr/greeter.toml"
        self.log = self.root / "calls"

    def test_no_login_options(self):
        help_text = subprocess.check_output([INSTALL, "--help"], text=True)
        self.assertIn("automatically installs soopr-greeter", help_text)
        self.assertIn("via sooprctl init", help_text)
        for flag in ("--greeter", "--disable-greeter", "--auto-boot", "--autologin", "--disable-auto-boot"):
            self.assertNotIn(flag, help_text)
            result = subprocess.run([INSTALL, "--dry-run", "--non-interactive", flag],
                                    text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("unknown option", result.stderr)

    def test_dry_runs(self):
        for flags in ([], ["--profile", "minimal", "--skip-build"],
                      ["--profile", "custom", "--update-configs", "--preset", "latte"]):
            with self.subTest(flags=flags):
                out = subprocess.check_output([INSTALL, "--non-interactive", "--dry-run", *flags], text=True)
                self.assertRegex(out, r"pacman -S .*\bgreetd\b")
                for token in ("systemctl enable greetd.service", "soopr-greeter-session", "sooprwm --greeter",
                              "greetd_client.py", "/etc/soopr/greeter.toml", "surface_opacity=", "vt = 1"):
                    self.assertIn(token, out)

    def setup_greeter(self, *, live=True, fail="", preset="dark"):
        # Exercise the full helper, including its privileged shell, inside a private root.
        script = INSTALL.read_text().split("\ndetect_hardware\n", 1)[0]
        script = script.replace("/run/systemd/system", '"$HOME/run/systemd/system"')
        if live:
            (self.root / "run/systemd/system").mkdir(parents=True, exist_ok=True)
        script += """
SUDO=()
DESTDIR=$HOME
id() {
    [[ -f $HOME/account ]] || return 1
    echo 997
}
useradd() {
    echo "useradd $*" >> "$HOME/calls"
    touch "$HOME/account"
}
runuser() {
    echo "runuser $*" >> "$HOME/calls"
    if [[ $* == *--help* ]]; then echo --greeter; fi
    [[ $fail != permissions ]]
}
systemctl() {
    echo "$*" >> "$HOME/calls"
    case "$1" in
        cat|daemon-reload) return 0 ;;
        get-default) cat "$HOME/target" ;;
        set-default) echo "$2" > "$HOME/target" ;;
        is-enabled) if [[ -f $HOME/$2 ]]; then echo enabled; else echo disabled; return 1; fi ;;
        disable) rm -f "$HOME/$2"; [[ $fail != "$2" ]] ;;
        enable) touch "$HOME/$2"; [[ $fail != "$2" ]] ;;
        *) exit 2 ;;
    esac
}
export -f systemctl id useradd runuser
PRESET=$preset
setup_greeter
"""
        if not (self.root / "target").exists():
            (self.root / "target").write_text("multi-user.target\n")
        env = dict(PATH="/usr/bin", HOME=str(self.root), PREFIX="/usr", fail=fail, preset=preset)
        (self.root / "Cargo.toml").write_bytes((INSTALL.parent / "Cargo.toml").read_bytes())
        helper = self.root / "test-install.sh"
        helper.write_text(script)
        result = subprocess.run(["bash", helper], env=env, text=True, capture_output=True, timeout=10)
        if fail:
            self.assertNotEqual(result.returncode, 0)
        else:
            self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def test_conflict_switch_and_repeat(self):
        units = ("sddm", "gdm", "lightdm", "ly", "ly@tty1", "lxdm", "lemurs")
        for name in units:
            (self.root / f"{name}.service").touch()
        dropin = self.root / "etc/systemd/system/getty@tty1.service.d/soopr-autologin.conf"
        dropin.parent.mkdir(parents=True)
        dropin.write_text("# Managed by soopr for testuser\n")
        result = self.setup_greeter()
        calls = self.log.read_text().splitlines()
        for name in units:
            unit = f"{name}.service"
            self.assertLess(calls.index(f"disable {unit}"), calls.index("enable greetd.service"))
            self.assertIn(f"Replacing enabled {unit} with greetd.service", result.stdout)
            self.assertFalse((self.root / unit).exists())
        self.assertFalse(dropin.exists())
        backups = list(self.root.rglob("*.bak.*"))
        self.assertEqual(len(backups), 1)
        self.assertEqual(backups[0].read_text(), "# Managed by soopr for testuser\n")
        self.assertIn("set-default graphical.target", calls)
        self.assertTrue((self.root / "greetd.service").exists())
        self.assertIn(f"runuser -u greeter -- test -r {self.theme}", calls)
        self.assertIn("runuser -u greeter -- test -x /usr/bin/soopr-greeter-session", calls)
        self.assertIn("useradd --system", self.log.read_text())
        self.assertNotRegex(self.log.read_text(), r"--now|\bstop\b|\brestart\b")

        self.log.write_text("")
        self.theme.chmod(0o600)
        self.theme.parent.chmod(0o700)
        dropin.write_text("# local admin override\n")
        self.setup_greeter()
        self.assertEqual(dropin.read_text(), "# local admin override\n")
        self.assertEqual(self.theme.stat().st_mode & 0o777, 0o644)
        self.assertEqual(self.theme.parent.stat().st_mode & 0o777, 0o755)
        self.assertEqual(list(self.root.rglob("*.bak.*")), backups)
        self.assertNotRegex(self.log.read_text(), r"useradd|disable |set-default")
        self.assertIn("enable greetd.service", self.log.read_text())

    def test_failure_rollback(self):
        prior = self.root / "sddm.service"
        prior.touch()
        dropin = self.root / "etc/systemd/system/getty@tty1.service.d/soopr-autologin.conf"
        dropin.parent.mkdir(parents=True)
        dropin.write_text("# Managed by soopr for testuser\n")
        self.config.parent.mkdir(parents=True)
        self.config.write_text("# original")
        for failure in ("permissions", "sddm.service", "greetd.service"):
            self.log.write_text("")
            self.setup_greeter(fail=failure)
            self.assertTrue(prior.exists())
            self.assertTrue(dropin.exists())
            self.assertFalse((self.root / "greetd.service").exists())
            self.assertEqual(self.config.read_text(), "# original")
            self.assertFalse(self.theme.exists())
            if failure != "greetd.service":
                self.assertNotIn("enable greetd.service", self.log.read_text())

        self.setup_greeter()
        self.log.write_text("")
        self.setup_greeter(fail="greetd.service", preset="light")
        self.assertTrue((self.root / "greetd.service").exists())
        self.assertNotIn("disable greetd.service", self.log.read_text())
        self.assertFalse(prior.exists())
        self.assertEqual(tomllib.loads(self.theme.read_text())["theme"]["preset"], "dark")

    def test_config_only_without_service_manager(self):
        self.config.parent.mkdir(parents=True)
        self.config.write_text("# original")
        for _ in range(2):
            self.setup_greeter(live=False, preset="catppuccin-latte")
        self.assertFalse(self.log.exists())
        self.assertEqual([p.read_text() for p in self.config.parent.glob("config.toml.bak.*")], ["# original"])
        data = tomllib.loads(self.config.read_text())
        self.assertEqual(data["terminal"]["vt"], 1)
        self.assertEqual(data["default_session"], {"user": "greeter", "command": "/usr/bin/soopr-greeter-session"})
        cfg = tomllib.loads(self.theme.read_text())
        self.assertEqual(cfg["wallpaper"], "/usr/share/soopr/wallpapers/soopr-cyan-current-4k.png")
        bundled = HERE.parent / "assets/wallpaper" / Path(cfg["wallpaper"]).name
        self.assertTrue(bundled.is_file())
        self.assertEqual(login.wallpaper({}), str(bundled))
        self.assertEqual(cfg["theme"], {"preset": "catppuccin-latte", "surface_opacity": 0.55})
