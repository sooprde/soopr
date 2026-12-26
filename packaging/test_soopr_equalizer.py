"""PipeWire command tests use a private runtime and never touch the desktop's sinks."""
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch, call

import cairo
import soopr_equalizer as eq
import soopr_sound as sound
import soopr_ui as ui
from soopr_ui import Gtk

HERE = Path(__file__).resolve().parent
settings = runpy.run_path(str(HERE / "soopr-settings"), run_name="settings36")
quick = runpy.run_path(str(HERE / "soopr-quick-settings"), run_name="quick36")


def node(ident, name, kind="Audio/Sink"):
    return {"id": ident, "info": {"props": {"media.class": kind, "node.name": name,
                                            "object.serial": 100 + ident}}}


class EqualizerTest(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.multiple(
            eq, CONFIG=root / "config/equalizer.json", RUNTIME=root, CONF=root / "soopr-eq.conf",
            PID=root / "soopr-eq.pid", TARGET=root / "soopr-eq.target", _child=None))
        self.flat = eq.load()
        self.bass = eq.preset(self.flat, "Bass Boost")
        self.hw = node(10, "speakers")
        self.sink = node(11, eq.SINK)
        for sink in (self.hw, self.sink):
            sink["info"]["params"] = {"Props": [{"channelVolumes": [.012167, .012167], "mute": True}]}

    def test_missing_native_levels_leaves_routing_untouched(self):
        del self.hw["info"]["params"]
        with patch.object(eq, "graph_dump", return_value=[self.hw, self.sink]) as dump, \
                patch.object(eq, "run") as run, patch.object(subprocess, "Popen") as spawn, \
                patch.object(eq, "stop") as stop:
            eq.TARGET.write_text("speakers")
            with self.assertRaisesRegex(RuntimeError, "exact channel volumes"):
                eq.disable()
            stop.assert_not_called()
            dump.return_value = [self.hw]
            with self.assertRaisesRegex(RuntimeError, "exact channel volumes"):
                eq.enable(self.flat)
            spawn.assert_not_called()
            run.assert_not_called()

    def test_graph_and_preamp(self):
        self.assertEqual(eq.preamp_db(self.flat), 0)
        self.assertEqual(eq.preamp_db(self.bass), -6)
        self.assertEqual(eq.preamp_db(dict(self.bass, auto_preamp=False)), 0)
        self.assertEqual(eq.preamp_db(dict(self.bass, bands=[-4.] * 10)), 0)
        config = eq.filter_config(self.bass, "speakers")
        self.assertIn("libpipewire-module-filter-chain", config)
        self.assertIn('inputs = [ "preamp:In 1" ]', config)
        self.assertIn('"Gain 1" = 0.50118723', config)
        self.assertIn('target.object = "speakers"', config)
        self.assertIn('node.name = "effect_input.soopr_eq"', config)
        self.assertEqual(config.count("label = bq_peaking"), 8)
        self.assertEqual(config.count("label = bq_lowshelf"), 1)
        self.assertEqual(config.count("label = bq_highshelf"), 1)
        self.assertEqual(config.count("output = "), 10)
        for hz in eq.FREQUENCIES:
            self.assertIn(f'"Freq" = {hz}.0 ', config)

    def test_presets_custom_and_atomic_json(self):
        self.assertTrue(self.flat["auto_preamp"])
        self.assertFalse(self.flat["enabled"])
        for name in eq.PRESETS:
            selected = eq.preset(self.bass, name)
            self.assertEqual(selected["preset"], name)
            eq.save(selected)
            self.assertEqual(eq.load(), selected)
        state = dict(self.bass, bands=[99, -13, .61, -.74] + [0] * 6, enabled=True)
        eq.save(state)
        self.assertEqual(eq.load()["preset"], "Custom")
        self.assertEqual(eq.load()["bands"][:4], [12, -12, .5, -.5])
        self.assertTrue(eq.load()["enabled"])
        self.assertEqual(eq.preset(self.bass, "Missing")["preset"], "Custom")
        eq.CONFIG.write_text('{"enabled":"true", "preset": []}')
        self.assertFalse(eq.load()["enabled"])
        eq.CONFIG.write_text("{")
        self.assertEqual(eq.load(), self.flat)

    def test_live_updates_use_sink_props_and_keep_helper(self):
        graph = [node(5, eq.SINK, "Stream/Output/Audio"), self.sink, self.hw]
        with patch.object(eq, "run", return_value=json.dumps(graph)) as run, \
                patch.object(eq, "helper_fd", return_value=os.open(os.devnull, os.O_RDONLY)), \
                patch.object(subprocess, "Popen") as spawn:
            eq.apply(dict(self.bass, enabled=True))
            spawn.assert_not_called()
            self.assertEqual(run.call_args_list[0], call("pw-dump"))
            self.assertEqual(run.call_args.args[:4], ("pw-cli", "set-param", "11", "Props"))
            params = run.call_args.args[-1]
            self.assertTrue(params.startswith('{ params = [ "preamp:Gain 1" 0.50118723 '))
            self.assertIn('"band0:Gain" 6.0', params)
            self.assertTrue(params.endswith('"band9:Gain" 0.0 ] }'))
            self.assertEqual(params.count(":Gain\""), 10)

    def test_route_moves_only_attached_playback_and_preserves_boost(self):
        graph = [self.hw, self.sink, node(20, "Music", "Stream/Output/Audio"),
                 node(21, eq.OUTPUT, "Stream/Output/Audio"),
                 node(22, "Elsewhere", "Stream/Output/Audio")]
        for stream in [20, 21]:
            graph.append({"id": stream + 10, "info": {"input-node-id": 10, "output-node-id": stream}})
        moved = graph[:5] + [{"info": {"input-node-id": 11, "output-node-id": 20}}]
        for sink in (self.hw, self.sink):
            sink["info"]["params"]["Props"][0]["channelVolumes"] = [1.25 ** 3] * 2
        unity = node(10, "speakers")
        unity["info"]["params"] = {"Props": [{"channelVolumes": [1., 1.], "mute": False}]}
        with patch.object(eq, "graph_dump", side_effect=[graph, moved, [unity]]), \
                patch.object(eq, "run") as run:
            eq.route(graph, self.hw, self.sink)
            run.assert_any_call("pw-cli", "set-param", "11", "Props",
                                "{ mute = true channelVolumes = [ 1.953125 1.953125 ] }")
            run.assert_any_call("wpctl", "set-default", "11")
            self.assertEqual([c for c in run.call_args_list if c.args[0] == "pw-metadata"],
                             [call("pw-metadata", "-n", "default", "20", "target.object", "111", "Spa:Id")])

    def test_enable_seeds_exact_muted_balance_before_registering(self):
        self.hw["info"]["params"] = {"Props": [{"channelVolumes": [.021379, .051772], "mute": True}]}
        self.sink["info"]["params"] = self.hw["info"]["params"]
        unity = node(10, "speakers")
        unity["info"]["params"] = {"Props": [{"channelVolumes": [1., 1.], "mute": False}]}
        graphs = [[self.hw], [self.hw, self.sink], [self.sink], [self.sink, self.hw], [unity]]
        with patch.object(eq, "graph_dump", side_effect=graphs), patch.object(eq, "run") as run, \
                patch.object(subprocess, "Popen") as spawn:
            spawn.return_value.pid = 0
            spawn.return_value.poll.return_value = None
            eq.enable(self.flat)
            levels = "{ mute = true channelVolumes = [ 0.021379 0.051772 ] }"
            self.assertIn("node.param.Props = " + levels, eq.CONF.read_text())
            self.assertEqual(run.call_args_list[:2], [
                call("pw-cli", "set-param", "11", "Props", levels),
                call("wpctl", "set-default", "11")])

    def test_disable_waits_for_all_streams_and_keeps_helper_on_timeout(self):
        eq.TARGET.write_text("speakers")
        eq.save(dict(self.flat, enabled=True))
        nodes = [self.hw, self.sink] + [node(i, "player", "Stream/Output/Audio") for i in (20, 21)]

        def link(stream, dest):
            return {"info": {"input-node-id": dest, "output-node-id": stream, "state": "active"}}

        before = nodes + [link(20, 11), link(21, 11)]
        gap = nodes + [link(20, 10)]
        after = gap + [link(21, 10)]
        with patch.object(eq, "graph_dump", return_value=before) as dump, \
                patch.object(eq, "run") as run, \
                patch.object(eq.time, "sleep"), patch.object(eq, "stop") as stop:
            with self.assertRaisesRegex(RuntimeError, "not moved"):
                eq.apply(self.flat)
            stop.assert_not_called()
            self.assertTrue(eq.load()["enabled"])
            run.reset_mock()
            dump.reset_mock()
            dump.side_effect = [before, before, gap, after]
            eq.apply(self.flat)
            self.assertEqual(dump.call_count, 4)
            self.assertEqual(run.call_args_list[:2], [
                call("pw-cli", "set-param", "10", "Props",
                     "{ mute = true channelVolumes = [ 0.012167 0.012167 ] }"),
                call("wpctl", "set-default", "10")])
            self.assertEqual([c.args[3] for c in run.call_args_list[2:]], ["20", "21"])
            stop.assert_called_once()
            self.assertFalse(eq.load()["enabled"])

    def test_restore_opt_in_and_stale_pid(self):
        with patch.object(eq, "apply") as apply:
            eq.restore()
            apply.assert_not_called()
            eq.save(dict(self.bass, enabled=True))
            eq.restore()
            apply.assert_called_once_with(eq.load())
        eq.PID.write_text(str(os.getpid()))
        with patch.object(eq.signal, "pidfd_send_signal") as send:
            eq.apply(self.flat)
            send.assert_not_called()
        self.assertFalse(eq.PID.exists())

    def test_failed_registration_rolls_back_without_persisting_enabled(self):
        with patch.object(eq, "graph_dump", return_value=[self.hw]), \
                patch.object(eq, "run") as run, patch.object(subprocess, "Popen") as spawn:
            spawn.return_value.poll.return_value = 1
            spawn.return_value.pid = 0
            with self.assertRaisesRegex(RuntimeError, "register"):
                eq.apply(dict(self.flat, enabled=True))
            self.assertEqual(spawn.call_args.args[0], ["pipewire", "-c", str(eq.CONF)])
            self.assertTrue(spawn.call_args.kwargs["start_new_session"])
            self.assertEqual(run.call_args_list, [call("wpctl", "set-default", "10")])
            self.assertFalse(eq.load()["enabled"])
            self.assertFalse(any(p.exists() for p in (eq.PID, eq.CONF, eq.TARGET)))

    def test_off_restores_target_terminates_and_reaps(self):
        # A real disposable child exercises pidfd signalling and bounded waits.
        with subprocess.Popen(["sleep", "15"]) as proc:
            try:
                eq._child = proc
                eq.PID.write_text(str(proc.pid))
                eq.TARGET.write_text("speakers")
                eq.CONF.touch()
                cmd = b"/usr/bin/pipewire\0-c\0" + os.fsencode(eq.CONF) + b"\0"
                with patch.object(Path, "read_bytes", return_value=cmd), \
                        patch.object(eq, "graph_dump", return_value=[self.hw, self.sink]), \
                        patch.object(eq, "run") as run:
                    eq.apply(self.flat)
                    run.assert_any_call("wpctl", "set-default", "10")
                self.assertIsNotNone(proc.poll())
                self.assertFalse(any(p.exists() for p in (eq.PID, eq.CONF, eq.TARGET)))
                self.assertFalse(eq.load()["enabled"])
            finally:
                if proc.poll() is None:
                    proc.terminate()


class SoundTest(unittest.TestCase):
    def test_cli_page_aliases(self):
        main = settings["main"]
        for name in ("sound", "equalizer"):
            with patch.object(sys, "argv", ["soopr-settings", "--page", name]), \
                    patch.dict(main.__globals__, run=lambda *a, **kw: None), \
                    patch.object(Gtk, "Application") as application:
                main()
                application.return_value.run.assert_called_once()

    def test_full_page_waits_for_popup_edits_and_closes(self):
        window = Gtk.Window(css_classes=["shell"])
        self.addCleanup(window.destroy)
        with patch.object(eq, "load", return_value=eq.normalize({})), \
                patch.object(eq, "apply") as apply, patch.object(subprocess, "Popen") as launch, \
                patch.object(window, "close") as close:
            popup = quick["QuickSettings"](window, mode="sound")
            self.addCleanup(popup.closed)
            popup.equalizer.buttons["Acoustic"].emit("clicked")
            popup.drawer.get_last_child().emit("clicked")
            popup.equalizer.worker.shutdown(wait=True)
            ctx = ui.GLib.MainContext.default()
            for _ in range(100):
                if close.called:
                    break
                ctx.iteration(False)
            self.assertEqual(apply.call_args.args[0]["preset"], "Acoustic")
            launch.assert_called_once_with(["soopr-settings", "--page", "sound"], start_new_session=True)
            close.assert_called_once()

    def test_drawer_and_bands_in_each_glass_preset(self):
        for name, ink, accent in [
                ("dark", "#f5f6fa", "#89b4fa"), ("light", "#20212a", "#2852a3"),
                ("catppuccin-mocha", "#cdd6f4", "#cba6f7"),
                ("catppuccin-latte", "#4c4f69", "#dc8a78")]:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as root, \
                    patch.object(eq, "load", return_value=eq.normalize({})), \
                    patch.object(eq, "apply") as apply, patch.object(ui, "THEME", Path(root) / "gtk4.css"), \
                    patch.dict(settings["Settings"].load_style.__globals__, THEME=Path(root)):
                ui.THEME.write_text(f"@define-color window_fg_color {ink};\n"
                                    f"@define-color accent_bg_color {accent};\n")
                win = Gtk.Window(css_classes=["shell"])
                popup = quick["QuickSettings"](win, mode="sound")
                full = settings["Settings"](None, "sound")
                editor = full.equalizer
                try:
                    self.assertEqual(popup.eq_summary.get_text(), "EQ · Off")
                    popup.eq_button.emit("clicked")
                    self.assertTrue(popup.drawer.get_visible())
                    self.assertLessEqual(win.get_child().measure(Gtk.Orientation.HORIZONTAL, -1).minimum,
                                         quick["WIDTH"])
                    popup.equalizer.master.set_active(True)
                    popup.equalizer.buttons["Rock"].emit("clicked")
                    self.assertEqual(popup.eq_summary.get_text(), "EQ · Rock")
                    popup.eq_button.emit("clicked")
                    self.assertFalse(popup.drawer.get_visible())
                    self.assertEqual(len(editor.scales), 10)
                    for scale in editor.scales:
                        adj = scale.get_adjustment()
                        self.assertEqual((adj.get_lower(), adj.get_upper(), adj.get_step_increment()),
                                         (-12, 12, .5))
                        self.assertTrue(scale.get_inverted())
                    editor.buttons["Vocal"].emit("clicked")
                    editor.scales[0].set_value(4.5)
                    self.assertEqual(editor.values[0].get_text(), "+4.5 dB")
                    self.assertTrue(editor.buttons["Custom"].has_css_class("selected"))
                    self.assertTrue(editor.pending)
                    for view in (editor, popup.equalizer):
                        surface = cairo.ImageSurface(cairo.FORMAT_ARGB32, 320, 60)
                        sound.draw_curve(view.curve, cairo.Context(surface), 320, 60, view.state["bands"])
                        self.assertTrue(any(surface.get_data()))
                        self.assertAlmostEqual(view.curve.get_color().red, int(accent[1:3], 16)/255, places=2)
                finally:
                    popup.closed()
                    full.shutdown()
                    for view in (editor, popup.equalizer):
                        view.worker.shutdown(wait=True)
                    win.destroy()
                    full.destroy()
                self.assertTrue(any(c.args[0]["preset"] == "Custom" for c in apply.call_args_list))
