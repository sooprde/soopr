"""Panel handoff and audio routing in private runtimes with no host device changes."""
import json
import os
from pathlib import Path
import runpy
import select
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, call, patch

import soopr_equalizer as audio
import soopr_ui as ui
import soopr_wifi as wifi

HERE = Path(__file__).resolve().parent
quick = runpy.run_path(str(HERE / "soopr-quick-settings"))
MAC = "AA:BB:CC:DD:EE:FF"
CARD = "bluez_card.AA_BB_CC_DD_EE_FF"
TWS = "bluez_output.AA_BB_CC_DD_EE_FF.1"


class PanelTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.env = dict(os.environ, XDG_RUNTIME_DIR=str(self.root), XDG_CONFIG_HOME=str(self.root),
                        PYTHONPATH=str(HERE), PATH=str(self.root) + ":" + os.environ["PATH"])
        self.center = self.root / "swaync"
        self.command("busctl", '''
center="$XDG_RUNTIME_DIR/swaync"
test "$2" = --auto-start=no || exit 1
if [ "$8" = SetVisibility ] || [ -f "$center" ]; then rm -f "$center"; else touch "$center"; fi
''')

    def command(self, name, script):
        path = self.root / name
        path.write_text("#!/bin/sh\n" + script)
        path.chmod(0o700)

    def popup(self, name, position, *, opens=True):
        # Use the real GLib SIGTERM path without mapping windows on the user's display.
        child = subprocess.Popen([sys.executable, "-c", """
import sys, soopr_panel, soopr_ui
from gi.repository import GLib
class App:
    def get_windows(self):
        return []
    def run(self, args):
        self.loop = GLib.MainLoop()
        print(soopr_ui.bar_position(), flush=True)
        self.loop.run()
        return 0
    def quit(self):
        self.loop.quit()
sys.exit(soopr_panel.run(App(), sys.argv[1], []))
""", name], env=self.env, stdout=subprocess.PIPE, text=True)

        def cleanup():
            if child.poll() is None:
                child.kill()
            child.wait()
            child.stdout.close()

        self.addCleanup(cleanup)
        if opens:
            self.assertTrue(select.select([child.stdout], [], [], 4)[0])
            self.assertEqual(child.stdout.readline().strip(), position)
            self.assertFalse(self.center.exists())
        else:
            self.assertEqual(child.wait(timeout=4), 0)
        return child

    def toggle_center(self):
        subprocess.run([HERE / "soopr-panel", "swaync"], env=self.env, check=True, timeout=4)

    def test_monitor_opens_when_notification_service_times_out(self):
        import soopr_panel
        timeout = subprocess.TimeoutExpired("busctl", 3)
        with patch.dict(os.environ, XDG_RUNTIME_DIR=str(self.root)), \
                patch.object(subprocess, "run", side_effect=timeout):
            with soopr_panel.claim("soopr-monitor") as present:
                self.assertTrue(present)
            with self.assertRaises(subprocess.TimeoutExpired), soopr_panel.claim("swaync"):
                self.fail("The notification center should report its own failure")

    def test_panel_replacement_and_repeat_exit(self):
        config = self.root / "soopr/soopr.toml"
        config.parent.mkdir()
        for position in ("top", "left"):
            config.write_text(f"[appearance]\nbar_position='{position}'")
            self.toggle_center()
            self.assertTrue(self.center.exists())
            previous = None
            for name in ("soopr-clock", "soopr-monitor", "soopr-quick-settings-sound",
                         "soopr-quick-settings-connectivity", "soopr-clipboard", "soopr-power"):
                child = self.popup(name, position)
                if previous:
                    self.assertEqual(previous.wait(timeout=1), 0)
                previous = child
            self.toggle_center()
            self.assertEqual(previous.wait(timeout=1), 0)
            self.assertTrue(self.center.exists())
            self.toggle_center()
            self.assertFalse(self.center.exists())
            child = self.popup("soopr-clock", position)
            self.popup("soopr-clock", position, opens=False)
            self.assertEqual(child.wait(timeout=1), 0)

    def test_session_activation_order_and_policy(self):
        script = self.root / "start-soopr"
        script.write_bytes((HERE / "start-soopr").read_bytes())
        env = dict(self.env, DBUS_SESSION_BUS_ADDRESS="unix:path=/unused", WAYLAND_DISPLAY="wayland-test",
                   SOOPR_SOCKET=str(self.root / "soopr.socket"), HOME=str(self.root))
        for command in ("sooprwm", "sooprtheme", "python3"):
            self.command(command, "exit 0")
        for command in ("systemctl", "dbus-update-activation-environment"):
            self.command(command, f'echo "{command} $*" >> "$HOME/log"')
        subprocess.run(["sh", script], env=env, check=True)
        policy = self.root / "wireplumber/wireplumber.conf.d/51-soopr-bluetooth-autoswitch.conf"
        self.assertIn("priority.session", policy.read_text())
        policy.write_text("custom")
        subprocess.run(["sh", script], env=env, check=True)
        self.assertEqual(policy.read_text(), "custom")
        subprocess.run(["sh", script, "--session-ready"], env=env, check=True)
        dbus, systemd, start = (self.root / "log").read_text().splitlines()
        self.assertIn("dbus-update-activation-environment --systemd WAYLAND_DISPLAY", dbus)
        self.assertIn("systemctl --user import-environment WAYLAND_DISPLAY", systemd)
        self.assertIn("SOOPR_SOCKET", dbus)
        self.assertIn("SOOPR_SOCKET", systemd)
        self.assertIn("--no-block", start)
        self.assertIn("pipewire.service pipewire-pulse.service wireplumber.service", start)


def node(ident, name, kind="Audio/Sink", label=None):
    return {"id": ident, "info": {"props": {"media.class": kind, "node.name": name,
                                            "node.description": label, "object.serial": ident + 100}}}


class AudioTest(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.multiple(audio, RUNTIME=root, TARGET=root / "target", CONFIG=root / "eq.json"))
        self.run = self.enterContext(patch.object(audio, "run"))
        self.sleep = self.enterContext(patch.object(audio.time, "sleep"))
        self.graph = [node(10, "alsa_output.speakers", label="Internal Speakers"),
                      node(11, TWS, label="Earbuds"),
                      node(12, "Music", "Stream/Output/Audio"),
                      node(13, "Video", "Stream/Output/Audio"),
                      node(14, "Mic", "Stream/Input/Audio"),
                      {"id": 21, "metadata": [{"key": "default.audio.sink",
                                               "value": {"name": "alsa_output.speakers"}}]}]
        self.card = dict(name=CARD, active_profile="off", profiles={
            "off": {}, "a2dp-sink": {"priority": 99, "available": False},
            "a2dp-sink-aac": {"priority": 20}, "a2dp-sink-sbc": {"priority": 10}})

    def test_delayed_card_profile_then_sink_and_active_playback(self):
        cards = iter([[], [self.card]] + [[dict(self.card, active_profile="a2dp-sink-aac")]] * 2)
        graphs = iter([self.graph[:1], self.graph, self.graph])

        def run(*args):
            if args[0] == "pw-dump":
                return json.dumps(next(graphs))
            if args[:2] == ("pactl", "--format=json"):
                return json.dumps(next(cards))

        self.run.side_effect = run
        self.assertTrue(audio.bluetooth_output(MAC))
        self.assertEqual(self.sleep.call_count, 3)
        self.run.assert_any_call("pactl", "set-card-profile", CARD, "a2dp-sink-aac")
        self.run.assert_any_call("wpctl", "set-default", "11")
        self.assertEqual([c for c in self.run.call_args_list if c.args[0] == "pw-metadata"],
                         [call("pw-metadata", "-n", "default", str(i), "target.object", "111", "Spa:Id")
                          for i in (12, 13)])

    def test_eq_retargets_only_playback_and_reports_real_device(self):
        self.graph[-1]["metadata"][0]["value"]["name"] = audio.SINK
        self.graph += [node(15, audio.SINK), node(16, audio.OUTPUT, "Stream/Output/Audio"),
                       {"id": 31, "info": {"input-node-id": 11, "output-node-id": 16}}]
        self.assertNotIn("node.dont-move", audio.filter_config(audio.load(), TWS))
        audio.save({"enabled": True})
        with patch.object(audio, "graph_dump", return_value=self.graph):
            audio.select_output(TWS)
        self.assertEqual(audio.TARGET.read_text(), TWS)
        self.run.assert_any_call("wpctl", "set-default", "15")
        self.run.assert_any_call("pw-metadata", "-n", "default", "16", "target.object", "111", "Spa:Id")
        self.assertNotIn(call("pw-metadata", "-n", "default", "16", "target.object", "115", "Spa:Id"),
                         self.run.call_args_list)
        self.assertEqual(audio.output_devices(self.graph), [
            ("alsa_output.speakers", "Internal Speakers", False), (TWS, "Earbuds", True)])

    def test_one_click_switch_and_indicator(self):
        window = ui.Gtk.Window()
        self.addCleanup(window.destroy)
        panel = quick["QuickSettings"](window, mode="sound")
        self.addCleanup(panel.closed)
        panel.run_async = lambda work, callback: callback(work())
        panel.show_outputs(audio.output_devices(self.graph))
        self.assertTrue(panel.outputs.get_first_child().has_css_class("selected"))
        self.graph[-1]["metadata"][0]["value"]["name"] = TWS
        with patch.object(audio, "select_output") as switch, patch.object(audio, "graph_dump", return_value=self.graph):
            panel.outputs.get_last_child().emit("clicked")
        switch.assert_called_once_with(TWS)
        self.assertTrue(panel.outputs.get_last_child().has_css_class("selected"))
        self.assertFalse(panel.outputs.get_first_child().has_css_class("selected"))

    def test_connect_and_non_audio_device(self):
        host = Mock(conn_state={"bt_powered": True})
        host.run_async = lambda work, done: done(work())
        panel = wifi.BluetoothPanel(host)
        panel.render = Mock()
        with patch.object(wifi.network, "bluetooth_action", return_value=(0, "", "")), \
                patch.object(wifi.network, "bluetooth_devices", return_value=([], "")), \
                patch.object(audio, "bluetooth_output") as route:
            panel.refresh(action="connect", mac=MAC)
            panel.refresh(action="disconnect", mac=MAC)
            route.assert_called_once_with(MAC)
        with patch.object(audio, "bluetooth_cards", return_value=[self.card]):
            self.assertFalse(audio.bluetooth_output("00:11:22:33:44:55"))
        self.run.assert_not_called()
