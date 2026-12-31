"""Readability checks for the composited launcher on a white desktop."""
from pathlib import Path
import re
import runpy
import unittest

import soopr_ui as ui


class LauncherContrast(unittest.TestCase):
    def test_scrim_and_text(self):
        root = Path(__file__).resolve().parent
        css = runpy.run_path(str(root / "soopr-launcher"))["CSS"]
        self.assertEqual(css.count("background: @soopr_launcher_scrim;"), 1)
        for selector in ("entry.search", ".caption", ".search placeholder"):
            self.assertIn("color: white;", css.split(selector + " {")[1].split("}")[0])
        self.assertIn("text-shadow:", css.split(".caption {")[1].split("}")[0])
        theme = (root.parent / "assets/templates/gtk4.css.j2").read_text()
        token = "@define-color soopr_launcher_scrim "
        rule = theme.split(token)[1].split(";")[0]
        self.assertIn("if is_dark", rule)
        tints = re.findall(r"rgba\((.*?)\)", rule)
        self.assertEqual(len(set(tints)), 2)
        self.assertIn(token + "rgba(" + tints[0] + ");", ui.FALLBACK)
        hover = float(re.search(r"\.plus:hover\s*\{\s*background: rgba\(255,255,255,([.\d]+)\)", css)[1])
        for tint in tints:
            r, g, b, alpha = map(float, tint.split(","))
            self.assertLess(alpha, 1)
            # White is the brightest possible backdrop. Include the hover wash.
            def linear(channel):
                value = (1 - alpha + alpha * channel / 255) * (1 - hover) + hover
                return ((value + .055) / 1.055) ** 2.4
            y = .2126 * linear(r) + .7152 * linear(g) + .0722 * linear(b)
            self.assertGreaterEqual(1.05 / (.05 + y), 4.5)
