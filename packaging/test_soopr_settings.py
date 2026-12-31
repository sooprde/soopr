"""Settings frontend regressions. Never write to the session or run a probe."""
from pathlib import Path
import runpy
import tempfile
import time
import unittest
from unittest.mock import patch

import soopr_ui as ui
from soopr_ui import GLib, Gtk
from gi.repository import Graphene, Gsk

app = runpy.run_path(str(Path(__file__).with_name("soopr-settings")), run_name="settings_glaze")
Settings = app["Settings"]


class MaterialTests(unittest.TestCase):
    def test_single_source_over_fill(self):
        for base, expected in ((.25, .43), (.42, .60), (.55, .73), (.65, .83),
                               (.80, .91), (1., 1.)):
            self.assertAlmostEqual(base + (1 - base) * app["material_overlay"](base), expected)

    def test_seam_shoulders_and_exposed_corners(self):
        path = app["connected_path"](208, 832, 506, (100, 40))
        for scale in (1., 1.25, 1.5, 1.75, 2.):
            def inside(x, y):
                point = Graphene.Point().init(round(x * scale) / scale, round(y * scale) / scale)
                return path.in_fill(point, Gsk.FillRule.WINDING)

            for y, direction in ((100, -1), (140, 1)):
                self.assertTrue(inside(206, y + 2 * direction))
                self.assertFalse(inside(200, y + 8 * direction))
                self.assertFalse(inside(10, y - direction))
            self.assertTrue(all(inside(x, 120) for x in range(10, 831)))
            for x in (209, 831):
                self.assertFalse(inside(x, 1))
                self.assertFalse(inside(x, 505))

    def test_clipped_tab_retracts_at_both_edges(self):
        for y, sample in ((-20, 10), (280, 290)):
            path = app["connected_path"](208, 600, 300, (y, 40))
            for x, inside in ((20, False), (180, True), (209, True)):
                self.assertEqual(path.in_fill(Graphene.Point().init(x, sample),
                                              Gsk.FillRule.WINDING), inside)
        for row in (None, (-40, 40), (300, 40)):
            path = app["connected_path"](208, 600, 300, row)
            self.assertFalse(path.in_fill(Graphene.Point().init(150, 150), Gsk.FillRule.WINDING))


class NavigationTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.cfg = root / "soopr/soopr.toml"
        self.cfg.parent.mkdir()
        self.cfg.write_text("[theme]\nsurface_style='glass'\n")
        self.enterContext(patch.object(GLib, "get_user_config_dir", return_value=str(root)))
        self.enterContext(patch.object(Path, "home", return_value=root))
        self.enterContext(patch.dict(Settings.__init__.__globals__, THEME=root, CONFIG=self.cfg))
        self.enterContext(patch.object(Settings, "submit"))
        self.window = w = Settings(None)
        self.addCleanup(Gtk.StyleContext.remove_provider_for_display, w.get_display(), w.provider)
        self.addCleanup(w.destroy)
        self.addCleanup(w.shutdown)

    def wait_for(self, condition):
        deadline = time.monotonic() + 3
        while not condition():
            self.assertLess(time.monotonic(), deadline)
            GLib.MainContext.default().iteration(False)
            time.sleep(.001)

    def test_every_destination_and_repeated_activation(self):
        w = self.window
        self.assertEqual(len(w.nav), 11)
        for i, item in enumerate(w.nav):
            item.emit("clicked")
            self.assertEqual(w.index, i)
            self.assertIs(w.split.selected, item)
            self.assertEqual([b for b in w.nav if b.has_css_class("current")], [item])
            self.assertTrue(w.page.get_first_child())
            page = w.page
            item.emit("clicked")
            self.assertIs(w.page, page)
            self.assertIs(w.scroll.get_child().get_child(), page)

    def test_refresh_retains_live_controls_and_position(self):
        w = self.window
        w.present()
        adj = w.scroll.get_vadjustment()
        self.wait_for(lambda: adj.get_upper() > adj.get_page_size() + 125)
        adj.set_value(125)
        page, presets = w.page, w.presets
        w.config["theme"]["surface_style"] = "solid"
        w.sync_surface()
        self.assertIs(w.page, page)
        self.assertIs(w.presets, presets)
        self.assertTrue(w.styles.get_last_child().has_css_class("selected"))
        self.assertEqual(adj.get_value(), 125)
        self.assertFalse(w.pending)
        w.nav[0].emit("clicked")
        self.assertEqual(adj.get_value(), 125)

    def test_focus_scroll_and_interruption(self):
        w = self.window
        w.set_default_size(690, 370)
        w.present()
        split = w.split
        self.wait_for(lambda: split.current is not None)
        self.assertEqual(w.sidebar_scroll.get_policy()[1], Gtk.PolicyType.EXTERNAL)
        split.motion.scale = 8.
        w.nav[-1].grab_focus()
        w.nav[-1].emit("clicked")
        self.wait_for(lambda: w.sidebar_scroll.get_vadjustment().get_value() > 0
                      and split.current != split.origin)
        position, frame, tick = split.current, split.content, split.tick
        self.assertTrue(tick)
        w.nav[5].emit("clicked")
        self.assertEqual(split.origin, position)
        self.assertIs(split.previous, frame)
        self.assertEqual(split.tick, tick)
        split.started -= 2 * GLib.USEC_PER_SEC
        self.wait_for(lambda: not split.tick)
        self.assertIsNone(split.previous)
        self.assertIsNone(split.origin)
        w.nav[1].emit("clicked")
        w.set_visible(False)
        self.assertFalse(split.tick)

    def test_motion_policy_and_manual_disclosures(self):
        w = self.window
        panel = w.update_panel
        for scale in (*ui.MOTION_SCALES, 0):
            policy = f"duration_scale={scale}" if scale else "enabled=false"
            self.cfg.write_text(f"[animations]\n{policy}\n")
            w.soopr_motion.refresh()
            self.assertEqual(w.split.motion.scale, scale)
            for reveal in (panel.package_reveal, panel.log_reveal):
                self.assertEqual(reveal.get_transition_duration(), round(130 * scale))
            self.assertFalse(panel.output.get_expanded())
            panel.output.set_expanded(True)
            self.assertTrue(panel.log_reveal.get_reveal_child())
            panel.output.set_expanded(False)
            self.assertFalse(panel.log_reveal.get_reveal_child())
