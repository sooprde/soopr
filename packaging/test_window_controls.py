"""Tiled-state changes must only affect the window controls."""
import unittest
from unittest.mock import Mock

import soopr_ui as ui
from soopr_ui import Gdk, Gtk


class ChromeTests(unittest.TestCase):
    def test_tiled_edges_and_replacement_surface(self):
        window = Mock(spec=Gtk.Window)
        window.get_realized.return_value = False
        buttons = [Gtk.Button(), Gtk.Button()]
        ui.watch_window_controls(window, *buttons)
        signals = {args[0]: args[1] for args, _ in window.connect.call_args_list}
        state = Gdk.ToplevelState
        for flag in (state.TILED, state.TOP_TILED, state.BOTTOM_TILED,
                     state.LEFT_TILED, state.RIGHT_TILED):
            with self.subTest(flag=flag):
                surface = Mock(spec=ui.GdkWayland.WaylandToplevel)
                surface.get_state.return_value = flag | state.FOCUSED
                window.get_surface.return_value = surface
                signals["realize"](window)
                name, update = surface.connect.call_args.args
                self.assertEqual(name, "notify::state")
                self.assertFalse(any(b.get_visible() for b in buttons))
                surface.get_state.return_value = state.FOCUSED | state.TOP_RESIZABLE
                update(surface, None)
                self.assertTrue(all(b.get_visible() for b in buttons))
                surface.get_state.return_value = flag
                update(surface, None)
                self.assertFalse(any(b.get_visible() for b in buttons))
                signals["unrealize"](window)
                surface.disconnect.assert_called_once_with(surface.connect.return_value)

    def test_already_realized_window_binds_once_without_redundant_updates(self):
        window = Mock(spec=Gtk.Window)
        window.get_realized.return_value = True
        surface = Mock(spec=ui.GdkWayland.WaylandToplevel)
        window.get_surface.return_value = surface
        surface.get_state.return_value = Gdk.ToplevelState.FOCUSED
        controls = Mock(spec=Gtk.Box)
        controls.get_visible.return_value = True
        ui.watch_window_controls(window, controls)
        surface.connect.assert_called_once()
        controls.set_visible.assert_not_called()
        surface.get_state.return_value = Gdk.ToplevelState.TILED
        surface.connect.call_args.args[1](surface, None)
        controls.set_visible.assert_called_once_with(False)
