"""Batch 3 tests. Never start pkexec, change global swap or read a real clipboard."""
import math
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

import soopr_popup as popup
import soopr_swap as swap
import soopr_ui as ui

HERE = Path(__file__).parent.resolve()
spot = runpy.run_path(str(HERE / "soopr-spotlight"))
clip = runpy.run_path(str(HERE / "soopr-clipboard"))
with patch.object(sys, "path", sys.path.copy()):
    helper = runpy.run_path(str(HERE / "soopr-swap-helper"))

SAFE = dict(MemTotal=4096000, MemAvailable=1000000, SwapTotal=2000000, SwapFree=1500000)


class SwapTests(unittest.TestCase):
    def test_headroom_and_boundary(self):
        self.assertEqual(swap.usage(SAFE), (4096000, 3096000, 2000000, 500000))
        swap.guard(SAFE)
        swap.guard(dict(SAFE, MemAvailable=909601))
        for free in [909600, 909599, 0]:
            with self.assertRaisesRegex(ValueError, "Free at least"):
                swap.guard(dict(SAFE, MemAvailable=free))
        with self.assertRaises(ValueError):
            swap.guard(dict(SAFE, MemTotal=1024000, MemAvailable=700000))
        for fields in [{}, dict(SAFE, SwapFree=3000000), dict(SAFE, MemAvailable=-1)]:
            with self.assertRaises(ValueError):
                swap.guard(fields)

    def test_mode(self):
        for paths, cached, expected in [
            ([], True, "None"), ([swap.ZRAM], False, "ZRAM"),
            ([swap.DISK], False, "Swapfile"), ([swap.DISK], True, "Zswap + Swapfile"),
            ([swap.ZRAM], True, "Conflicting swap devices"),
        ]:
            self.assertEqual(swap.mode(paths, cached), expected)

    def test_helper_validation_precedes_privilege_and_system_calls(self):
        values = ["zswap", "4096", "20", "8192"]
        self.assertEqual(swap.validate(values), ("zswap", 4096, 20, 8192))
        with patch.object(subprocess, "run") as run, patch.object(Path, "mkdir") as mkdir:
            for args in [[], values + ["other"], ["both", *values[1:]],
                         ["zram", "0", "0", "0"], ["zswap", "512", "91", "512"],
                         ["zram", "4096", "1", "8192;id"], ["zram", "4096", "1", "999999"]]:
                with self.assertRaises(ValueError):
                    helper["main"](args)
            run.assert_not_called()
            mkdir.assert_not_called()

    def test_boot_profiles_are_exclusive(self):
        ram = helper["artifacts"]("zram", 2048)
        disk = helper["artifacts"]("zswap", 4096)
        self.assertIsNone(ram[helper["DISK_UNIT"]])
        self.assertIn("zram-size = 2048", ram[helper["GENERATOR"]])
        self.assertIn("echo N", ram[helper["PARAMS"]])
        self.assertIn("zram-size = 0", disk[helper["GENERATOR"]])
        # Pool limits now belong to tmpfiles, never a competing boot service.
        self.assertNotIn("max_pool_percent", disk[helper["PARAMS"]])
        self.assertNotIn("/sh ", disk[helper["PARAMS"]])
        self.assertIn("echo Y", disk[helper["PARAMS"]])
        self.assertIn(swap.DISK, disk[helper["DISK_UNIT"]])

    def test_unsafe_or_unmanaged_never_stops_swap(self):
        with patch.object(subprocess, "run") as run, patch.object(swap, "memory") as memory, \
                patch.object(swap, "devices") as devices:
            for fields, active in [(dict(SAFE, MemAvailable=100), [swap.ZRAM]),
                                   (SAFE, ["/other"]), (SAFE, [swap.ZRAM, swap.DISK])]:
                memory.return_value = fields
                devices.return_value = active
                with self.assertRaises(ValueError):
                    helper["apply"]("zswap", 4096, 20, 8192)
            run.assert_not_called()

    def test_guard_rechecked_after_staging(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "enabled").write_text("N")
            (root / "max_pool_percent").write_text("20")
            with patch.dict(helper["apply"].__globals__, FILE=root / "swapfile",
                            artifacts=lambda *_: {root / "test": None}, prepare=Mock()), \
                    patch.object(swap, "STATE", root / "profile"), \
                    patch.object(swap, "ZSWAP", root), patch.object(Path, "is_file", return_value=True), \
                    patch.object(swap, "memory", side_effect=[SAFE, dict(SAFE, MemAvailable=1)]), \
                    patch.object(swap, "devices", return_value=[]), patch.object(subprocess, "run") as run:
                with self.assertRaisesRegex(ValueError, "Free at least"):
                    helper["apply"]("zswap", 4096, 20, 8192)
                run.assert_not_called()


class SpotlightTests(unittest.TestCase):
    def test_calculator(self):
        for expr, value in [("2^3 + (6-1)*2", 18), ("-3**2", -9), ("7 // 3", 2),
                            ("17%5", 2), ("20%", .2), ("20% of 80", 16), ("200 * 10%", 20),
                            ("cos(pi)+sin(pi/2)", 0), ("log(100) + ln(e)", 3),
                            ("abs(-2)+sqrt(9)", 5), ("round(tan(pi/4), 3)", 1)]:
            self.assertAlmostEqual(spot["calculate"](expr), value, msg=expr)

    def test_reject_syntax_injection_and_overflow(self):
        for bad in ("(", "1/0", "1e999", "2**9999999999", "sqrt(-1)", "math.pi", "2j",
                    "__import__('os').system('id')", "(1).__class__", "abs.__call__(1)",
                    "True", "sum([1,2])", "lambda:0", "round(2, x=1)", "1+" * 200 + "1"):
            self.assertIsNone(spot["calculate"](bad), bad)

    def test_conversions(self):
        for expr, expected in [("1 mi to ft", 5280), ("1 km in m", 1000), ("1 in to mm", 25.4),
                               ("2 lb to oz", 32), ("1 kg to mg", 1e6), ("1 kg to lb", 2.20462262),
                               ("-40 C to F", -40), ("32 °F to K", 273.15), ("1 GB to MB", 1000),
                               ("1 TiB to MiB", 1048576), ("1 KiB to B", 1024)]:
            self.assertTrue(math.isclose(float(spot["convert"](expr).split()[0]), expected, rel_tol=1e-7))
        self.assertIsNone(spot["convert"]("1 km to kg"))

    def test_hex(self):
        self.assertEqual(spot["color_values"]("#f00"),
                         ("#FF0000", "rgb(255, 0, 0)", "hsl(0, 100%, 50%)"))
        self.assertEqual(spot["color_values"]("#0000ff")[2], "hsl(240, 100%, 50%)")
        self.assertIsNone(spot["color_values"]("#1234"))

    def test_actions(self):
        for name in ("wifi", "bluetooth", "hotspot"):
            self.assertEqual(spot["ACTIONS"][name], ("soopr-quick-settings", "--expand", name))
        self.assertEqual(spot["actions"]("Wi-Fi"), ["wifi"])
        for name in ("night light", "caffeine", "settings", "lock", "wallpaper", "balanced",
                     "power saver", "performance", "ultra", "suspend", "hibernate", "reboot", "shutdown"):
            self.assertEqual(spot["actions"](name.upper()), [name])
        self.assertFalse(spot["actions"]("reboot; id"))

    def test_app_matching_and_home(self):
        rank = spot["rank"]
        self.assertLess(rank("fir", "Firefox"), rank("fir", "Fabulous Intro Reader"))
        self.assertEqual(rank("ffx", "Firefox"), 2)
        self.assertEqual(rank("xyz", "Firefox"), 3)
        app = Mock()
        app.get_string.side_effect = {"Exec": "example %f", "Path": None}.get
        with patch.object(subprocess, "Popen") as spawn:
            ui.launch_terminal(app, Path("/nonexistent/soopr.toml"))
            spawn.assert_called_once_with(["kitty", "-e", "example"], cwd=str(Path.home()),
                                          start_new_session=True)

    def test_copy_and_feedback(self):
        with patch.object(subprocess, "run") as run, patch.object(subprocess, "Popen") as spawn:
            popup.copy(b"42")
            self.assertEqual(run.call_args.kwargs["input"], b"42")
            self.assertEqual(spawn.call_args.args[0][:4], ["sooprctl", "osd", "show", "custom"])


class ClipboardTests(unittest.TestCase):
    def test_parse(self):
        self.assertIsNone(clip["parse"]("no id"))
        self.assertEqual(clip["parse"]("12\tHi\tthere").text, "Hi\tthere")
        self.assertEqual(clip["parse"]("12\t[[ binary data 4 KiB png 640x480 ]]").kind, "image")
        self.assertEqual(clip["parse"]("13\t[[ binary data 12 KiB pdf ]]").kind, "binary")

    def test_persistence_filter_unpin(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "dir/pins.json"
            entries = [clip["parse"](s) for s in ("42\tWorld", "1\tHello")]
            clip["save_pins"](path, ["Hello", "line\n2"])
            pins = clip["load_pins"](path)
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertEqual([i.text for i in clip["filtered"](entries, pins, "")],
                             ["Hello", "line\n2", "World"])
            self.assertEqual(clip["filtered"]([], pins, "HEL")[0].text, "Hello")
            clip["save_pins"](path, [])
            self.assertEqual(clip["load_pins"](path), [])
            path.write_text("{")
            self.assertEqual(clip["load_pins"](path), [])

    def test_missing_or_empty(self):
        with patch("shutil.which", return_value=None):
            self.assertEqual(clip["history"](), ([], clip["MISSING"]))
        with patch("shutil.which", return_value="cliphist"), patch.object(subprocess, "run") as run:
            run.return_value.stdout = b""
            self.assertEqual(clip["history"](), ([], clip["EMPTY"]))

    def test_thumbnail_limit(self):
        import io
        from PIL import Image
        raw = io.BytesIO()
        Image.new("RGB", (800, 600), "blue").save(raw, "PNG")
        result = subprocess.run([sys.executable, "-I", str(HERE / "soopr-clipboard"), "--thumbnail"],
                                input=raw.getvalue(), capture_output=True, check=True, timeout=5)
        with Image.open(io.BytesIO(result.stdout)) as thumbnail:
            self.assertLessEqual(max(thumbnail.size), 96)

    def test_delete_and_clear_preserve_pins(self):
        cls = clip["Clipboard"]
        view = cls.__new__(cls)
        view.entries = [clip["parse"]("4\tfoo"), clip["parse"]("8\tbar")]
        view.clear, view.refresh, view.pins = Mock(), Mock(), ["saved"]
        with patch.object(subprocess, "run") as run:
            view.edit("delete", view.entries[0])
            self.assertEqual(run.call_args.kwargs["input"], b"4\t")
            view.edit("wipe")
            self.assertEqual(view.entries, [])
            self.assertEqual(view.pins, ["saved"])


class SettingsTests(unittest.TestCase):
    def test_appearance_watermark_and_kelvin(self):
        settings = runpy.run_path(str(HERE / "soopr-settings"), run_name="appearance_test")
        cls = settings["Settings"]
        with patch.object(cls, "switch") as switch, patch.object(cls, "slider", autospec=True,
                side_effect=cls.slider) as slider:
            window = cls(None)
            self.addCleanup(window.shutdown)
            switch.assert_any_call("Night Light", "night_light.enabled", False)
            slider.assert_any_call(window, "Color Temperature", "night_light.temperature_k",
                                   2500, 6500, 4500, " K")
            key = "appearance.activate_linux_watermark"
            self.assertIn(("Activate Linux Watermark", key, False),
                          [c.args[:3] for c in switch.call_args_list])
        persist = settings["persist"]
        run = Mock()
        with patch.dict(persist.__globals__, run=run):
            for enabled in (True, False):
                persist(key, enabled)
                self.assertEqual([c.args for c in run.call_args_list], [
                    ("sooprctl", "set-config", key, str(enabled).lower(), "--persist"),
                    ("sooprctl", "reload")])
                run.reset_mock()

    def test_apply_only_after_safe_precheck_and_persist_only_after_success(self):
        settings = runpy.run_path(str(HERE / "soopr-settings"), run_name="swap_page_test")
        cls = settings["Settings"]
        window = cls(None, "swap")
        self.addCleanup(window.shutdown)

        def widgets(parent):
            for child in parent:
                yield child
                yield from widgets(child)

        buttons = {w.get_label(): w for w in widgets(window.page) if isinstance(w, ui.Gtk.Button)}
        spins = [w for w in widgets(window.page) if isinstance(w, ui.Gtk.SpinButton)]
        self.assertEqual(len(spins), 3)
        run = Mock(side_effect=["resume=test resume_offset=42", ""])
        with patch.dict(cls.swap_page.__globals__, run=run), patch.object(window, "submit") as submit, \
                patch.object(swap, "memory", return_value=dict(SAFE, MemAvailable=1)) as memory:
            buttons["Zswap + Disk Swapfile"].emit("clicked")
            self.assertEqual([w.get_sensitive() for w in spins], [False, True, True])
            buttons["Apply"].emit("clicked")
            self.assertIn("Free at least", window.notice.get_text())
            submit.assert_not_called()
            memory.return_value = SAFE
            buttons["Apply"].emit("clicked")
            job = submit.call_args.args[0]
            run.assert_not_called()
            self.assertIn("resume_offset=42", job())
            first, second = run.call_args_list
            self.assertEqual(first.args[:3], ("/usr/bin/pkexec", "/usr/lib/soopr/soopr-swap-helper", "zswap"))
            self.assertEqual(second.args, ("sooprctl", "config", "swap", *first.args[2:]))
            run.reset_mock()
            run.side_effect = RuntimeError("Denied")
            with self.assertRaisesRegex(RuntimeError, "Denied"):
                job()
            self.assertEqual(run.call_count, 1)

    def test_mocked_disk_activation_and_rollback(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "enabled").write_text("N")
            (root / "max_pool_percent").write_text("20")
            paths = {name: root / helper[name].name for name in
                     ("FILE", "PARAMS", "ORDER", "DISK_UNIT", "GENERATOR", "SYSCTL", "TMPFILES")}
            for key in ("swappiness", "page-cluster", "watermark_boost_factor"):
                (root / key).write_text("0")
            active = []
            calls = []

            def run(*args):
                calls.append(args)
                if args[1] == "start":
                    if fail:
                        raise ValueError("mock activation failure")
                    (root / "enabled").write_text("Y")
                    active.append(swap.DISK)

            with patch.dict(helper["apply"].__globals__, **paths, run=run, guidance=lambda: "resume",
                            prepare=lambda file, _: file.write_bytes(b"mock")), \
                    patch.object(swap, "VM", root), patch.object(swap, "STATE", root / "profile"), \
                    patch.object(swap, "ZSWAP", root), patch.object(Path, "is_file", return_value=True), \
                    patch.object(swap, "memory", return_value=SAFE), \
                    patch.object(swap, "devices", side_effect=lambda: active.copy()), \
                    patch.object(subprocess, "run", side_effect=AssertionError("unexpected subprocess")):
                fail = True
                with self.assertRaisesRegex(ValueError, "mock activation failure"):
                    helper["apply"]("zswap", 4096, 20, 8192)
                self.assertFalse(any(p.exists() for p in paths.values()))
                fail = False
                self.assertEqual(helper["apply"]("zswap", 4096, 20, 8192), "resume")
                self.assertEqual(paths["FILE"].read_bytes(), b"mock")
                self.assertIn("zram-size = 0", paths["GENERATOR"].read_text())
                self.assertEqual(calls[-1], ("systemctl", "start", paths["DISK_UNIT"].name))
