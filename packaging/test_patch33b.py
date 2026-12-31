"""Network discovery and installer checks in isolated homes."""
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import soopr_network as network

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
INSTALL = ROOT / "install.sh"


class TemporaryHome(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)


class WifiTest(TemporaryHome):
    def test_real_ssid_and_carrier_only(self):
        dev = self.root / "net/wlan0"
        dev.mkdir(parents=True)
        (dev / "carrier").write_text("1")
        for backend in ("nmcli", "iwctl", "iw", None):
            calls = []

            def runner(argv, timeout):
                calls.append(argv)
                if argv == ["nmcli", "radio", "wifi"]:
                    return 0, "enabled", ""
                if argv[-1] == "--active":
                    return 0, "Renamed profile:wifi:wlan0", ""
                if argv[-1] == "Renamed profile" and backend == "nmcli":
                    return 0, "802-11-wireless.ssid:Example_4G_", ""
                if argv == ["iwctl", "station", "wlan0", "show"] and backend == "iwctl":
                    return 0, "\x1b[1;32m Connected network   Example_4G_\x1b[0m", ""
                if argv == ["iw", "dev", "wlan0", "link"] and backend == "iw":
                    return 0, "  SSID: Example_4G_\n", ""
                if argv[:-1] == network.NM_LIST:
                    return 0, ":Example_5G_:90:WPA2:wlan0\n:Example_4G_:55:WPA2:wlan0", ""
                if argv[0] == "sooprctl":
                    return 0, '{"state":"wifi","name":"wlan0"}', ""
                return 0, "", ""

            state = network.query_connectivity_snapshot(runner, lambda name: name != "bluetoothctl",
                                                        sysfs=self.root)
            nets, error = network.scan_networks(state, False, runner)
            self.assertFalse(error)
            self.assertEqual(len(nets), 2)
            self.assertEqual(state["wifi_ssid"], "Example_4G_" if backend else None)
            self.assertEqual([n["ssid"] for n in nets if n["in_use"]], ["Example_4G_"] if backend else [])
            if backend:
                self.assertEqual((nets[0]["signal"], nets[0]["secured"]), (55, True))
            if backend in ("nmcli", "iwctl"):
                self.assertFalse(any(c[0] == "iw" for c in calls))


class InstallerTest(TemporaryHome):
    def setUp(self):
        super().setUp()
        self.env = dict(HOME=str(self.root), PATH="/usr/bin", SOOPR_NO_GUM="1", NO_COLOR="1")

    def test_fastfetch_and_fish(self):
        preset = ROOT / "defaults/fastfetch/config.jsonc"
        data = json.loads(preset.read_text())
        self.assertEqual(data["logo"]["source"], "arch")
        for section in ("Hardware", "Software", "Desktop", "Session"):
            self.assertTrue(any(section in m.get("key", "") for m in data["modules"] if isinstance(m, dict)))
        if shutil.which("fastfetch"):
            subprocess.run(["fastfetch", "-c", preset, "--pipe", "true"], capture_output=True, check=True)
        if shutil.which("fish"):
            subprocess.run(["fish", "-n", ROOT / "defaults/fish/conf.d/soopr.fish"], check=True)
        self.assertIn("shell /usr/bin/fish", (ROOT / "defaults/kitty/kitty.conf").read_text())

    def test_dry_run_never_writes(self):
        result = subprocess.run([INSTALL, "--non-interactive", "--dry-run", "--update-configs", "--skip-build"],
                                env=self.env, capture_output=True, text=True, check=True)
        self.assertIn("systemctl enable greetd.service", result.stdout)
        self.assertFalse(list(self.root.iterdir()))

    def test_legacy_login_cleanup_preserves_user_content(self):
        script = INSTALL.read_text().split("\ndetect_hardware\n", 1)[0]
        profile = self.root / ".bash_profile"
        fish = self.root / ".config/fish/conf.d/soopr-autostart.fish"
        fish.parent.mkdir(parents=True)
        hook = "\n# >>> soopr tty1 >>>\n    exec start-soopr\n# <<< soopr tty1 <<<\n"
        profile.write_text("export EXISTING=yes" + hook + "\n# end\n")
        fish.write_text(hook)
        (self.root / "Cargo.toml").write_bytes((INSTALL.parent / "Cargo.toml").read_bytes())
        script_path = self.root / "test-install.sh"
        script_path.write_text(script + "\nremove_legacy_login_hooks\nremove_legacy_login_hooks\n")
        subprocess.run(["bash", script_path], env=self.env, check=True)
        self.assertFalse(fish.exists())
        self.assertEqual(profile.read_text(), "export EXISTING=yes\n# end\n")
