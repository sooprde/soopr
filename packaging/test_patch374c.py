"""Native picker, private portal bus, Bluetooth and detached recorder tests."""
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

from soopr_ui import GLib
from soopr_wifi import BluetoothPanel

HERE = Path(__file__).resolve().parent
PORTAL = HERE / "xdg-desktop-portal-soopr"
RECORDER = HERE / "soopr-record"
FILES = HERE / "soopr-files"
portal = runpy.run_path(str(PORTAL))


class PortalAndRecorderTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def test_default_recorder_dependency(self):
        installer = HERE.parent / "install.sh"
        for flags in ([], ["--profile", "recommended"], ["--skip-deps"]):
            with self.subTest(flags=flags):
                plan = subprocess.check_output(
                    [installer, "--non-interactive", "--dry-run", *flags], text=True)
                installs = [line for line in plan.splitlines() if "pacman -S " in line]
                packages = [arg for line in installs for arg in line.split()]
                self.assertEqual(packages.count("wf-recorder"), int("--skip-deps" not in flags))
                if "wf-recorder" in packages:
                    self.assertRegex(plan, r"pacman -S --needed --noconfirm .*\bgreetd\b.*\bwf-recorder\b")

    def test_directory_cli_and_app_id(self):
        code = """
import runpy, sys
app = runpy.run_path(sys.argv[2])
cls = app["SooprFilesWindow"]
present = cls.present
def select(window):
    present(window)
    assert app["GLib"].get_prgname() == "soopr-files-picker"
    app["GLib"].idle_add(window.accept_picker)
cls.present = select
sys.exit(app["main"](sys.argv[3:] + ["--current-folder",sys.argv[1]]))
"""
        for args in (["--pick-directory"], ["--pick-file", "--directory"]):
            result = subprocess.run([sys.executable, "-c", code, self.root, FILES, *args],
                                    capture_output=True, text=True, timeout=5, check=True)
            self.assertEqual(json.loads(result.stdout)["paths"], [str(self.root)])

    def test_portal_options_and_batch_collisions(self):
        self.assertEqual(portal["filename"]([47, 97, 0]), "/a")
        opts = {"current_folder": b"/a b\0", "current_name": "-x;echo hi"}
        args = portal["picker_args"]("SaveFile", "Write", opts)
        self.assertIn("--save-file", args)
        self.assertIn("--current-folder=/a b", args)
        self.assertIn("--current-name=-x;echo hi", args)
        self.assertIn("--multiple", portal["picker_args"]("OpenFile", "", {"multiple": True}))
        (self.root / "a #.txt").touch()
        result = portal["results"]("SaveFiles", {"files": [b"a #.txt\0"] * 2},
                                   json.dumps({"paths": [str(self.root)]}))
        self.assertEqual(result["uris"].unpack(), [(self.root / f"a # ({i}).txt").as_uri()
                                                    for i in (1, 2)])
        with self.assertRaises(ValueError):
            portal["destinations"](self.root, [b"../bad\0"])
        start = (HERE / "start-soopr").read_text()
        self.assertIn("export GTK_USE_PORTAL=1", start)
        self.assertIn("WAYLAND_DISPLAY GTK_USE_PORTAL", start)

    def test_request_close_and_idle_exit(self):
        shutil.copy(PORTAL, self.root)
        child = self.root / "soopr-files"
        child.write_text("""#!/usr/bin/env python3
import json, os, sys, time
from pathlib import Path
if '--title=wait' in sys.argv:
    Path('child').write_text(str(os.getpid()))
    time.sleep(20)
else:
    print(json.dumps({'paths':['/tmp/a #é'], 'current_filter':['Text',[[0,'*.txt']]]}))
""")
        child.chmod(0o755)
        code = """
import os, subprocess, time
from pathlib import Path
from gi.repository import Gio, GLib
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
name = 'org.freedesktop.impl.portal.desktop.soopr'
desktop = '/org/freedesktop/portal/desktop'
iface = 'org.freedesktop.impl.portal.FileChooser'
handle = desktop + '/request/test/one'
proc = subprocess.Popen(['./xdg-desktop-portal-soopr'])
try:
    subprocess.run(['gdbus','wait','--session','--timeout','3',name],check=True)
    args = lambda title: GLib.Variant('(osssa{sv})',(handle,'app','',title,
        {'filters': GLib.Variant('a(sa(us))',[('Text',[(0,'*.txt')])])}))
    code, data = bus.call_sync(name,desktop,iface,'OpenFile',args('ok'),None,0,3000).unpack()
    assert code == 0 and data['uris'] == ['file:///tmp/a%20%23%C3%A9'], (code,data)
    assert data['current_filter'] == ('Text',[(0,'*.txt')])
    loop = GLib.MainLoop()
    response = []
    def done(bus,res):
        response.append(bus.call_finish(res).unpack()[0])
        loop.quit()
    bus.call(name,desktop,iface,'OpenFile',args('wait'),None,0,4000,None,done)
    for i in range(150):
        if Path('child').exists():
            break
        time.sleep(.01)
    pid = int(Path('child').read_text())
    bus.call_sync(name,handle,'org.freedesktop.impl.portal.Request','Close',None,None,0,2000)
    GLib.timeout_add(2500,loop.quit)
    loop.run()
    assert response == [1] and not Path(f'/proc/{pid}').exists(), response
    start = time.monotonic()
    assert proc.wait(timeout=7) == 0 and time.monotonic()-start >= 4
finally:
    if proc.poll() is None:
        proc.terminate()
        proc.wait()
"""
        subprocess.run(["dbus-run-session", "--", sys.executable, "-c", code],
                       cwd=self.root, timeout=15, check=True)

    def test_bluetooth_guard(self):
        host = Mock(conn_state={"bt_powered": True})
        panel = BluetoothPanel(host)
        self.addCleanup(panel.close)
        row = dict(mac="one", name="TWS", icon="bluetooth", paired=False, connected=False)
        panel.devices = [row]
        for action, note in [("pair", "Pairing…"), ("connect", "Connecting…"),
                             ("disconnect", "Disconnecting…")]:
            host.run_async.reset_mock()
            panel.refresh(action=action, mac="one")
            arc = panel.arc
            self.assertTrue(arc.tick)
            self.assertEqual(panel.note, note)
            panel.refresh(action=action, mac="one")
            panel.refresh(action="remove", mac="one")
            done = host.run_async.call_args.args[1]
            done(([dict(row, paired=True, connected=action == "connect")], ""))
            self.assertFalse(arc.tick)
            self.assertTrue(panel.cooldown)
            panel.refresh(action="remove", mac="one")
            host.run_async.assert_called_once()
        panel.refresh(action="connect", mac="one")
        work, done = host.run_async.call_args.args
        with patch("soopr_network.bluetooth_action", return_value=(-1, "", "BlueZ timed out")):
            done(work())
        self.assertIsNone(panel.arc)
        host.set_error.assert_called_with("BlueZ timed out")
        panel.refresh(action="pair", mac="one")
        arc = panel.arc
        timer = panel.cooldown
        panel.close()
        self.assertFalse(arc.tick)
        self.assertIsNone(GLib.MainContext.default().find_source_by_id(timer))

    def test_recorder_toggle(self):
        for name, script in {
            "wf-recorder": """#!/usr/bin/env python3
import json, signal, sys, time
from pathlib import Path
path = Path(sys.argv[sys.argv.index('-f')+1])
def stop(sig, frame):
    time.sleep(.1)
    path.write_bytes(b'moov')
    sys.exit(0)
signal.signal(signal.SIGINT, stop)
Path('args').write_text(json.dumps(sys.argv))
while True: signal.pause()
""",
            "pactl": '#!/bin/sh\nif [ "$1" = get-default-sink ]; then echo soopr_eq; else echo "0 soopr_eq.monitor"; fi',
            "pkill": '#!/bin/sh\necho "$@" >>signals',
            "notify-send": '#!/bin/sh\necho "$@" >>notifications',
            "sooprctl": "#!/bin/sh\necho '[]'",
            "ffmpeg": "#!/bin/sh\nexit 1",
        }.items():
            exe = self.root / name
            exe.write_text(script)
            exe.chmod(0o755)
        env = dict(os.environ, HOME=str(self.root), XDG_RUNTIME_DIR=str(self.root),
                   PATH=str(self.root) + ":/usr/bin")
        def run(action):
            return subprocess.check_output([RECORDER, action], env=env, cwd=self.root,
                                           text=True, timeout=5)
        state = self.root / "soopr-record.json"
        state.write_text(json.dumps({"pid": os.getpid(), "ticks": "stale", "path": "stale"}))
        run("toggle")
        data = json.loads(state.read_text())
        try:
            self.assertIn("●", run("status"))
            args = json.loads((self.root / "args").read_text())
            for flag in ["--audio=soopr_eq.monitor", "aac", "libx264", "yuv420p"]:
                self.assertIn(flag, args)
            self.assertEqual(Path(data["path"]).parent, self.root / "Videos/Recordings")
        finally:
            run("toggle")
        self.assertEqual(Path(data["path"]).read_bytes(), b"moov")
        self.assertFalse(state.exists())
        self.assertFalse(run("status"))
        self.assertEqual(len((self.root / "signals").read_text().splitlines()), 2)
        self.assertFalse(state.with_suffix(".lock").exists())

    def test_monitor_selection_and_missing_recorder(self):
        rec = runpy.run_path(str(RECORDER))
        cmd = Mock()
        with patch.dict(rec["main"].__globals__, STATE=self.root / "soopr-record.json", command=cmd):
            for sink in ("bluez_output.01", "alsa_output.pci", "soopr_eq"):
                cmd.side_effect = [sink, f"1 {sink}.monitor PipeWire"]
                self.assertEqual(rec["monitor"](), sink + ".monitor")
            cmd.side_effect = ["abc", "1 abc.other.monitor PipeWire"]
            self.assertIsNone(rec["monitor"]())
            cmd.side_effect = None
            with patch.object(shutil, "which", return_value=None), patch.object(os, "umask"):
                self.assertEqual(rec["main"]("toggle"), 0)
                self.assertIn("sudo pacman -S wf-recorder", cmd.call_args.args[-1])
                self.assertFalse(list(self.root.iterdir()))
