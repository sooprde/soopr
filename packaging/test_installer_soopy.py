"""Installer profiles, package verification and Soopy catalog operations."""
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tarfile
import tomllib
import tempfile
import unittest
import urllib.error
from unittest.mock import Mock, patch
import xml.etree.ElementTree as ET

sys.path.insert(0, str(Path(__file__).resolve().parent))
import soopr_ui as ui
from soopr_ui import Gdk, GLib, Gtk
import soopy_store as store
import release_fixture as release

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent
INSTALL_SH = REPO_ROOT / "install.sh"
BUNDLED_CATALOG = REPO_ROOT / "defaults/soopy/catalog.json"

soopy_mod = runpy.run_path(str(HERE / "soopy"), run_name="soopy_app")
with patch.object(sys, "path", sys.path.copy()):
    soopy_helper = runpy.run_path(str(HERE / "soopy-helper"))


SAMPLE_APPSTREAM_XML = """<?xml version="1.0" encoding="UTF-8"?>
<components version="0.16" origin="extra">
  <component type="desktop-application">
    <id>org.mozilla.firefox</id>
    <pkgname>firefox</pkgname>
    <name>Firefox</name>
    <name xml:lang="de">Firefox Webbrowser</name>
    <summary>Fast, Private &amp; Safe Web Browser</summary>
    <description>
      <p>Firefox is a free and open-source web browser developed by Mozilla.</p>
    </description>
    <categories>
      <category>Network</category>
      <category>WebBrowser</category>
    </categories>
    <icon type="cached">firefox.png</icon>
    <url type="homepage">https://www.mozilla.org/firefox/</url>
    <launchable type="desktop-id">org.mozilla.firefox.desktop</launchable>
  </component>
  <component type="desktop-application">
    <id>org.gimp.GIMP</id>
    <pkgname>gimp</pkgname>
    <name>GNU Image Manipulation Program</name>
    <summary>Create images and edit photographs</summary>
    <categories>
      <category>Graphics</category>
    </categories>
    <icon type="stock">gimp</icon>
  </component>
</components>
"""

SAMPLE_APPSTREAM_YAML = """---
File: DEP-11
Version: '0.14'
Origin: extra
---
Type: desktop-application
ID: org.videolan.VLC
Package: vlc
Name:
  C: VLC Media Player
Summary:
  C: Read, capture, broadcast your multimedia streams
Description:
  C: '<p>Multi-platform MPEG, VCD/DVD, and DivX player.</p>'
Categories:
  - AudioVideo
  - Player
Icon:
  cached:
    - name: vlc_vlc.png
      width: 64
      height: 64
Url:
  homepage: https://www.videolan.org/vlc/
Launchable:
  desktop-id:
    - vlc.desktop
"""

SAMPLE_PACMAN_SS = """extra/firefox 133.0.3-1 [installed]
    Standalone web browser from mozilla.org
extra/firefox-i18n-en-us 133.0.3-1
    English (US) language pack for Firefox
core/linux 6.12.6.arch1-1 [installed: 6.12.4.arch1-1]
    The Linux kernel and modules
extra/gimp 2.10.38-2 (pro-graphics)
    GNU Image Manipulation Program
extra/ripgrep 14.1.1-1 [installed]
    A fast line-oriented regex search tool
"""


class AppStreamAndPacmanTests(unittest.TestCase):
    def setUp(self):
        store.clear_appstream_cache()
        self.addCleanup(store.clear_appstream_cache)

    def test_appstream_xml_yaml_gz_and_missing_fallback(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            xml_dir = root / "xml"
            yaml_dir = root / "yaml"
            icons_dir = root / "icons/extra/128x128"
            xml_dir.mkdir(parents=True)
            yaml_dir.mkdir(parents=True)
            icons_dir.mkdir(parents=True)

            ff_icon = icons_dir / "firefox.png"
            ff_icon.write_bytes(b"\x89PNG\r\n\x1a\n")

            with gzip.open(xml_dir / "extra.xml.gz", "wb") as gz:
                gz.write(SAMPLE_APPSTREAM_XML.encode("utf-8"))
            with gzip.open(yaml_dir / "media.yml.gz", "wt", encoding="utf-8") as gz:
                gz.write(SAMPLE_APPSTREAM_YAML)
            (xml_dir / "corrupt.xml.gz").write_bytes(b"not-valid-gzip")

            catalog = store.load_appstream_catalog(
                search_dirs=[xml_dir, yaml_dir], icon_dirs=[root / "icons"]
            )
            self.assertIn("firefox", catalog)
            self.assertIn("gimp", catalog)
            self.assertIn("vlc", catalog)
            self.assertEqual(catalog["firefox"]["name"], "Firefox")
            self.assertEqual(catalog["firefox"]["icon_path"], str(ff_icon))
            self.assertEqual(catalog["firefox"]["homepage"], "https://www.mozilla.org/firefox/")
            self.assertEqual(catalog["vlc"]["name"], "VLC Media Player")
            self.assertIn("Multi-platform", catalog["vlc"]["description"])

            # Verify fast in-memory cache returns the exact cached dict on repeat calls.
            cached = store.load_appstream_catalog(
                search_dirs=[xml_dir, yaml_dir], icon_dirs=[root / "icons"]
            )
            self.assertIs(cached, catalog)

            # Missing AppStream directories gracefully return an empty dictionary.
            store.clear_appstream_cache()
            self.assertEqual(store.load_appstream_catalog(search_dirs=[root / "missing"]), {})

    def test_pacman_parsers_and_fallback_without_appstream(self):
        rows = store.parse_pacman_search(SAMPLE_PACMAN_SS)
        self.assertEqual(len(rows), 5)
        by_name = {r["pkg_name"]: r for r in rows}
        self.assertEqual(by_name["firefox"]["installed_version"], "133.0.3-1")
        self.assertEqual(by_name["linux"]["installed_version"], "6.12.4.arch1-1")
        self.assertEqual(by_name["gimp"]["installed_version"], "")

        q_map = store.parse_pacman_q("firefox 133.0.3-1\nlinux 6.12.4.arch1-1\nripgrep 14.1.1-1\n")
        qu_map = store.parse_pacman_qu(
            "linux 6.12.4.arch1-1 -> 6.12.6.arch1-1\npinned-pkg 1.0 -> 2.0 [ignored]\n"
        )
        self.assertEqual(qu_map, {"linux": "6.12.6.arch1-1"})

        qi_raw = (
            "Name            : ripgrep\n"
            "Version         : 14.1.1-1\n"
            "Description     : Fast regex search\n"
            "URL             : https://github.com/BurntSushi/ripgrep\n"
            "Licenses        : MIT  Unlicense\n"
            "Depends On      : glibc  pcre2\n"
            "                  gcc-libs\n"
            "Installed Size  : 5.12 MiB\n"
        )
        [info] = store.parse_pacman_info(qi_raw)
        self.assertEqual(info["Installed Size"], "5.12 MiB")
        self.assertEqual(info["Depends On"], "glibc  pcre2 gcc-libs")

        # Fallback without AppStream still categorizes & builds clean StoreApp items.
        fallback_apps = store.build_pacman_store_apps(rows, q_map, qu_map, appstream={})
        app_map = {a.pkg_name: a for a in fallback_apps}
        self.assertEqual(app_map["firefox"].category, "Internet")
        self.assertEqual(app_map["linux"].category, "System")
        self.assertTrue(app_map["linux"].has_update)
        self.assertEqual(app_map["gimp"].name, "GIMP")
        self.assertEqual(app_map["gimp"].category, "Media")

        # Enriched with AppStream uses human-readable title, summary, and category.
        enriched = store.build_pacman_store_apps(
            rows, q_map, qu_map, appstream=store.parse_appstream_xml(SAMPLE_APPSTREAM_XML)
        )
        enriched_map = {a.pkg_name: a for a in enriched}
        self.assertEqual(enriched_map["firefox"].name, "Firefox")
        self.assertEqual(enriched_map["firefox"].summary, "Fast, Private & Safe Web Browser")
        self.assertEqual(enriched_map["gimp"].name, "GNU Image Manipulation Program")

    def test_tabs_categories_and_search_ranking(self):
        soopr_app = store.StoreApp(
            pkg_name="soopr-files",
            name="Soopr Files",
            summary="Dual-pane glass file manager",
            source="soopr",
            category="System",
            version="0.2.0-preview",
            status="coming_soon",
        )
        soopr_installed = store.StoreApp(
            pkg_name="soopr-theme-nordic",
            name="Nordic Frost Theme",
            summary="Arctic glass palette",
            source="soopr",
            category="Utilities",
            version="0.1.0",
            installed_version="0.1.0",
        )
        pac_apps = store.build_pacman_store_apps(
            store.parse_pacman_search(SAMPLE_PACMAN_SS),
            {"firefox": "133.0.3-1", "linux": "6.12.4.arch1-1", "ripgrep": "14.1.1-1"},
            {"linux": "6.12.6.arch1-1"},
            appstream=store.parse_appstream_xml(SAMPLE_APPSTREAM_XML),
        )
        combined = [soopr_app, soopr_installed, *pac_apps]

        self.assertEqual(len(store.filter_and_rank_apps(combined, tab="all")), 5)
        self.assertEqual(
            {a.pkg_name for a in store.filter_and_rank_apps(combined, tab="soopr")},
            {a.pkg_name for a in pac_apps},
        )
        self.assertTrue(
            all(a.source == "pacman" for a in store.filter_and_rank_apps(combined, tab="pacman"))
        )
        self.assertEqual(
            {a.pkg_name for a in store.filter_and_rank_apps(combined, tab="installed")},
            {"soopr-theme-nordic", "firefox", "linux", "ripgrep"},
        )
        self.assertEqual(
            [a.pkg_name for a in store.filter_and_rank_apps(combined, tab="all", category="Internet")],
            ["firefox", "firefox-i18n-en-us"],
        )

        # Search ranking: exact package match 'firefox' must rank above 'firefox-i18n-en-us'.
        ranked = store.filter_and_rank_apps(combined, tab="all", query="firefox")
        self.assertEqual([a.pkg_name for a in ranked], ["firefox", "firefox-i18n-en-us"])


class SoopyHelperSecurityTests(unittest.TestCase):
    def test_valid_package_names_and_rejections(self):
        validate = soopy_helper["validate"]
        for valid in (
            "firefox", "lib32-mesa", "python-gobject", "ttf-jetbrains-mono-nerd",
            "gtk4", "c++", "pkg_name.1+2-3@arch",
        ):
            self.assertEqual(validate(["install", valid]), ("install", [valid]))

        self.assertEqual(validate(["upgrade"]), ("upgrade", []))
        self.assertEqual(
            soopy_helper["pacman_argv"]("install", ["firefox", "gimp"]),
            ["/usr/bin/pacman", "-S", "--needed", "--noconfirm", "--", "firefox", "gimp"],
        )
        self.assertEqual(
            soopy_helper["pacman_argv"]("remove", ["gimp"]),
            ["/usr/bin/pacman", "-Rs", "--noconfirm", "--", "gimp"],
        )
        self.assertEqual(
            soopy_helper["pacman_argv"]("upgrade", []),
            ["/usr/bin/pacman", "-Syu", "--noconfirm"],
        )

        with patch.object(subprocess, "run") as mock_run:
            invalid_cases = [
                [],
                ["sync", "firefox"],
                ["install"],
                ["remove"],
                ["install", ""],
                ["install", "--noconfirm"],
                ["install", "-Syu"],
                ["install", "--config=/tmp/evil"],
                ["install", "."],
                ["install", ".."],
                ["install", "../firefox"],
                ["install", "foo..bar"],
                ["install", "foo/bar"],
                ["install", "Firefox"],
                ["install", "firefox;id"],
                ["install", "firefox$(whoami)"],
                ["install", "firefox`id`"],
                ["install", "firefox | cat"],
                ["install", "firefox\nid"],
                ["install", "a" * 129],
                ["remove", "pacman"],
                ["remove", "systemd"],
                ["remove", "glibc"],
            ]
            for bad in invalid_cases:
                with self.assertRaises(ValueError, msg=f"failed to reject {bad!r}"):
                    soopy_helper["main"](bad)
            mock_run.assert_not_called()

    def test_pkexec_guard_and_mocked_execution(self):
        with patch.object(subprocess, "run") as mock_run, \
                patch.object(os, "geteuid", return_value=1000):
            with self.assertRaisesRegex(ValueError, "pkexec"):
                soopy_helper["main"](["install", "firefox"])
            mock_run.assert_not_called()

        with tempfile.TemporaryDirectory() as tmp:
            fake_pacman = Path(tmp) / "pacman"
            fake_pacman.write_text("#!/bin/sh\nexit 0\n")
            fake_lock = Path(tmp) / "db.lck"

            with patch.dict(
                soopy_helper["main"].__globals__,
                PACMAN_BIN=str(fake_pacman),
                LOCK_FILE=fake_lock,
            ), patch.dict(
                soopy_helper["pacman_argv"].__globals__,
                PACMAN_BIN=str(fake_pacman),
            ), patch.object(os, "geteuid", return_value=0), \
                    patch.dict(os.environ, {"PKEXEC_UID": "1000"}, clear=False), \
                    patch.object(subprocess, "run") as mock_run:
                mock_run.return_value = subprocess.CompletedProcess([], 0)
                self.assertEqual(soopy_helper["main"](["install", "firefox"]), 0)
                mock_run.assert_called_once_with(
                    [str(fake_pacman), "-S", "--needed", "--noconfirm", "--", "firefox"],
                    stdin=subprocess.DEVNULL,
                    check=False,
                )

                # Locked pacman DB fails cleanly before spawning pacman.
                mock_run.reset_mock()
                os.environ["PKEXEC_UID"] = "1000"
                fake_lock.write_text("")
                with self.assertRaisesRegex(ValueError, "locked"):
                    soopy_helper["main"](["install", "firefox"])
                mock_run.assert_not_called()

    def test_polkit_policy_xml_is_valid(self):
        policy_path = HERE / "org.soopr.soopy.policy"
        tree = ET.parse(policy_path)
        root = tree.getroot()
        self.assertEqual(root.tag, "policyconfig")
        exec_paths = [
            el.text for el in root.findall(".//annotate")
            if el.attrib.get("key") == "org.freedesktop.policykit.exec.path"
        ]
        self.assertEqual(exec_paths, ["/usr/lib/soopr/soopy-helper"])


class SooprCatalogAndSha256Tests(unittest.TestCase):
    def test_bundled_catalog_schema_and_offline_discovery(self):
        raw = BUNDLED_CATALOG.read_text(encoding="utf-8")
        entries = store.parse_soopr_catalog(raw)
        catalog = json.loads(raw)
        self.assertEqual(catalog["catalog_url"],
                         "https://raw.githubusercontent.com/sooprde/soopr/main/defaults/soopy/catalog.json")
        self.assertEqual([app["id"] for app in entries], ["soopr-files"])
        self.assertEqual(len(entries), len(catalog["apps"]))
        for app in entries:
            self.assertTrue(app["bundled"])
            self.assertEqual(app["homepage"], "https://github.com/sooprde/soopr")
            self.assertEqual((app["download_url"], app["sha256"]), ("", ""))
        required = {
            "id", "name", "summary", "category", "version", "icon",
            "download_url", "sha256", "install_type", "status", "homepage",
        }
        for entry in entries:
            self.assertTrue(required.issubset(entry.keys()))
            self.assertIn(entry["install_type"], {"binary", "tarball", "theme", "meta"})
            self.assertIn(entry["status"], {"available", "coming_soon"})

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            paths = store.SooprStorePaths(
                installed_state=root / "data/soopy-installed.json",
                bin_dir=root / "bin",
                data_dir=root / "data/soopr",
            )

            paths.bin_dir.mkdir()
            binary = paths.bin_dir / "soopr-files"
            binary.touch(mode=0o755)
            with patch("urllib.request.urlopen") as fetch:
                apps = store.installed_utilities(paths)
                self.assertEqual([a.pkg_name for a in apps], ["soopr-files"])
                apps[0].download_url = "https://example.invalid/test"
                with self.assertRaisesRegex(ValueError, "disabled"):
                    store.install_soopr_app(apps[0], paths)
                fetch.assert_not_called()

    def test_mandatory_sha256_verification_and_install_lifecycle(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifacts = root / "artifacts"
            artifacts.mkdir()
            paths = store.SooprStorePaths(
                installed_state=root / "data/soopy-installed.json",
                bin_dir=root / "local/bin",
                data_dir=root / "local/share/soopr",
            )

            # 1. Binary artifact: valid SHA256 succeeds; mismatched SHA256 strictly rejected.
            payload = b"#!/bin/sh\necho hello-soopr\n"
            bin_artifact = artifacts / "soopr-hello"
            bin_artifact.write_bytes(payload)
            good_sha = hashlib.sha256(payload).hexdigest()
            bad_sha = "0" * 64

            bad_app = store.StoreApp(
                pkg_name="soopr-hello",
                name="Soopr Hello",
                summary="Test utility",
                source="soopr",
                category="Utilities",
                version="0.1.0",
                install_type="binary",
                status="available",
                download_url=bin_artifact.as_uri(),
                sha256=bad_sha,
            )
            with self.assertRaises(store.ChecksumError):
                store.install_soopr_app(bad_app, paths, allow_file_url=True)
            self.assertFalse((paths.bin_dir / "soopr-hello").exists())
            self.assertFalse(paths.installed_state.exists())

            good_app = store.StoreApp(**{**bad_app.__dict__, "sha256": good_sha})
            record = store.install_soopr_app(good_app, paths, allow_file_url=True)
            installed_bin = paths.bin_dir / "soopr-hello"
            self.assertTrue(installed_bin.is_file())
            self.assertTrue(os.access(installed_bin, os.X_OK))
            self.assertEqual(record["sha256"], good_sha)
            self.assertEqual(paths.installed_state.stat().st_mode & 0o777, 0o600)

            # Installed item appears in Installed tab via installed_utilities.
            loaded = store.installed_utilities(paths)
            inst_filtered = store.filter_and_rank_apps(loaded, tab="installed")
            self.assertIn("soopr-hello", {a.pkg_name for a in inst_filtered})

            # Clean uninstall removes binary and clears state entry.
            removed = store.remove_soopr_app("soopr-hello", paths)
            self.assertIn(str(installed_bin), removed)
            self.assertFalse(installed_bin.exists())
            self.assertNotIn("soopr-hello", store.load_installed_soopr_state(paths.installed_state))

            # 2. Unsafe TarSlip archive is strictly rejected even when SHA256 matches!
            evil_tar = artifacts / "evil.tar.gz"
            with tarfile.open(evil_tar, "w:gz") as tf:
                info = tarfile.TarInfo(name="../escaped.sh")
                data = b"echo pwned\n"
                info.size = len(data)
                tf.addfile(info, io.BytesIO(data))
            evil_sha = hashlib.sha256(evil_tar.read_bytes()).hexdigest()
            evil_app = store.StoreApp(
                pkg_name="soopr-evil",
                name="Evil Tar",
                summary="Traversal attempt",
                source="soopr",
                install_type="tarball",
                status="available",
                download_url=evil_tar.as_uri(),
                sha256=evil_sha,
            )
            with self.assertRaisesRegex(ValueError, "Unsafe archive path"):
                store.install_soopr_app(evil_app, paths, allow_file_url=True)
            self.assertFalse((paths.data_dir / "packages/escaped.sh").exists())


class SoopyUiTests(unittest.TestCase):
    def test_bundled_opens_without_catalog_or_remove(self):
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            paths = store.SooprStorePaths(base / "state.json", base, base)
            launcher = base / "soopr-files"
            launcher.touch(mode=0o755)
            win = soopy_mod["SoopyWindow"](paths=paths, auto_load=False)
            self.addCleanup(win.destroy)
            self.addCleanup(win.shutdown)
            def submit(task, done, **_):
                done(task())
            with patch.object(win, "submit", submit), patch.object(store, "query_pacman_apps", return_value=[]), \
                    patch("shutil.which", return_value=None), patch("urllib.request.urlopen") as network:
                win.refresh_btn.emit("clicked")
                network.assert_not_called()
            self.assertEqual(win.filtered_apps, [])
            win.desktop_index.clear()
            win.set_tab("installed")
            win.set_category("System")
            app, = win.filtered_apps
            self.assertEqual(app.pkg_name, "soopr-files")
            for compact in (True, False):
                actions = win._build_action_buttons(app, compact=compact)
                self.assertEqual([btn.get_label() for btn in actions], ["Open"])
                with patch("subprocess.Popen") as launch:
                    actions.get_first_child().emit("clicked")
                    self.assertEqual(launch.call_args.args[0], [str(launcher)])

    def test_store_user_catalog_never_routes_to_pkexec(self):
        SoopyWindow = soopy_mod["SoopyWindow"]
        window = Mock(busy_action=False)
        for kind in ("theme", "tarball", "binary", "meta"):
            app = Mock(source="soopr", install_type=kind)
            SoopyWindow.trigger_install_or_update(window, app)
            SoopyWindow.trigger_install_or_update(window, app, update=True)
            SoopyWindow.trigger_remove(window, app)
        self.assertEqual(window._run_soopr_install.call_count, 0)
        self.assertEqual(window._run_soopr_remove.call_count, 0)
        SoopyWindow.trigger_remove(window, Mock(source="pacman", pkg_name="sooprwm"))
        window.run_pacman_action.assert_not_called()
        SoopyWindow.trigger_remove(window, Mock(source="pacman", pkg_name="gimp"))
        window.run_pacman_action.assert_called_once_with("remove", ["gimp"])

    def test_css_and_adaptive_presets_have_zero_errors(self):
        palettes = [
            ("#1e1e2e", "#f4f5ff", "#89b4fa", "#11111b", True),   # Dark / Mocha
            ("#eff1f5", "#4c4f69", "#1e66f5", "#ffffff", False),  # Light / Latte
        ]
        for bg, fg, accent, on_accent, light_ink in palettes:
            errors = []
            provider = Gtk.CssProvider()
            provider.connect("parsing-error", lambda _, _sec, err: errors.append(str(err)))
            theme = (
                f"@define-color window_bg_color {bg};\n"
                f"@define-color window_fg_color {fg};\n"
                f"@define-color accent_bg_color {accent};\n"
                f"@define-color accent_fg_color {on_accent};\n"
            )
            provider.load_from_string(
                ui.FALLBACK + soopy_mod["CSS_DEFAULTS"] + theme + ui.BASE + soopy_mod["CSS"]
            )
            self.assertEqual(errors, [])

            with tempfile.TemporaryDirectory() as tmp:
                tdir = Path(tmp)
                (tdir / "gtk4.css").write_text(theme, encoding="utf-8")
                with patch.dict(soopy_mod["SoopyWindow"].load_style.__globals__, THEME_DIR=tdir):
                    win = soopy_mod["SoopyWindow"](auto_load=False)
                    self.addCleanup(win.destroy)
                    self.addCleanup(win.shutdown)
                    self.assertEqual(win.status_label.get_color().red > 0.5, light_ink)

    def test_window_navigation_drawer_and_clean_shutdown(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            paths = store.SooprStorePaths(
                installed_state=root / "soopy-installed.json",
                bin_dir=root / "bin",
                data_dir=root / "data",
            )
            win = soopy_mod["SoopyWindow"](paths=paths, auto_load=False)
            self.addCleanup(win.destroy)

            win.soopr_apps = store.installed_utilities(paths)
            win.pacman_apps = store.build_pacman_store_apps(
                store.parse_pacman_search(SAMPLE_PACMAN_SS),
                {"firefox": "133.0.3-1"},
                {},
                appstream=store.parse_appstream_xml(SAMPLE_APPSTREAM_XML),
            )
            win.refresh_view()
            self.assertEqual(len(win.filtered_apps), 5)
            self.assertEqual(list(win.tab_buttons), ["pacman", "installed"])

            win.set_tab("soopr")
            self.assertEqual(win.active_tab, "pacman")

            win.set_tab("installed")
            self.assertEqual([a.pkg_name for a in win.filtered_apps], ["linux", "firefox", "ripgrep"])

            # Open inline detail drawer and verify Escape closes drawer first, then search, then window.
            with patch.object(win, "submit"):
                win.select_app(win.filtered_apps[0])
            self.assertTrue(win.drawer_revealer.get_reveal_child())

            self.assertTrue(win._on_key_pressed(None, Gdk.KEY_Escape, 0, Gdk.ModifierType(0)))
            self.assertFalse(win.drawer_revealer.get_reveal_child())

            win.set_tab("pacman")
            win.search_entry.set_text("gimp")
            win._apply_search_debounced()
            self.assertEqual([a.pkg_name for a in win.filtered_apps], ["gimp"])

            self.assertTrue(win._on_key_pressed(None, Gdk.KEY_Escape, 0, Gdk.ModifierType(0)))
            self.assertEqual(win.search_entry.get_text(), "")

            self.assertFalse(win.shutdown())
            self.assertTrue(win.closed)
            self.assertEqual(win.pulse_timer, 0)
            self.assertEqual(win.search_timer, 0)


class InstallerTests(unittest.TestCase):
    def test_bash_syntax_and_hardware_tier_matrix(self):
        subprocess.run(["bash", "-n", str(INSTALL_SH)], check=True)

        cases = [
            ("Intel(R) Celeron(R) N4020 CPU @ 1.10GHz", "Mesa Intel(R) UHD Graphics 600", "Power Saver (power_saver)"),
            ("AMD Ryzen 9 7950X", "llvmpipe (LLVM 19.1.0, 256 bits)", "Power Saver (power_saver)"),
            ("Intel(R) Core(TM) i5-8250U", "Mesa Intel(R) UHD Graphics 620", "Balanced (balanced)"),
            ("AMD Ryzen 5 5600H", "NVIDIA GeForce GTX 1650", "Performance (performance)"),
            ("AMD Ryzen 7 7840HS", "AMD Radeon 780M Graphics", "Ultra (ultra)"),
        ]
        for cpu, gpu, expected_tier in cases:
            env = dict(
                os.environ,
                NO_COLOR="1",
                SOOPR_NO_GUM="1",
                SOOPR_MOCK_CPU=cpu,
                SOOPR_MOCK_GPU=gpu,
                SOOPR_MOCK_RAM="16.0 GiB",
            )
            res = subprocess.run(
                ["bash", str(INSTALL_SH), "--detect-hardware"],
                capture_output=True,
                text=True,
                env=env,
                check=True,
                timeout=10,
            )
            self.assertIn(expected_tier, res.stdout, msg=f"{cpu} / {gpu}")

    def test_noninteractive_and_interactive_tui_dry_run(self):
        env = dict(os.environ, NO_COLOR="1", SOOPR_NO_GUM="1")
        res = subprocess.run(
            [
                "bash", str(INSTALL_SH),
                "--non-interactive", "--dry-run",
                "--profile", "minimal",
                "--prebuilt",
                "--preset", "latte",
            ],
            capture_output=True,
            text=True,
            env=env,
            check=True,
            timeout=10,
        )
        self.assertIn("Profile        : minimal (preset: catppuccin-latte)", res.stdout)
        self.assertIn("DRY RUN", res.stdout)
        self.assertIn(f"https://github.com/sooprde/soopr/releases/download/v{release.VERSION}", res.stdout)
        self.assertNotIn("Installing Soopy glass app shop", res.stdout)

        # Simulate interactive 3-step ANSI TUI over piped stdin:
        # Profile=1 (Recommended), Preset=3 (Mocha), Source=1 (Pre-built), Configs=1 (Seed), Confirm=y
        tui_res = subprocess.run(
            ["bash", str(INSTALL_SH), "--interactive", "--dry-run", "--skip-deps"],
            input="1\n3\n1\n1\ny\n",
            capture_output=True,
            text=True,
            env=env,
            check=True,
            timeout=10,
        )
        self.assertIn("[Step 1/3]", tui_res.stdout)
        self.assertIn("[Step 2/3]", tui_res.stdout)
        self.assertIn("[Step 3/3]", tui_res.stdout)
        self.assertIn("catppuccin-mocha", tui_res.stdout)
        self.assertIn("Installing Soopy glass app shop", tui_res.stdout)
        self.assertEqual(tui_res.stdout.count("Select [1-"), 4)
        self.assertIn("systemctl enable greetd.service", tui_res.stdout)
        for choice in ("Login Screen", "TTY1", "Keep existing Display Manager", "Launch soopr now?"):
            self.assertNotIn(choice, tui_res.stdout)

    def test_staged_prebuilt_sha256_pass_reject_and_soopy_layout(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rel_dir = root / "releases"
            build_dir = root / "pkgroot"
            dest_good = root / "dest_good"
            dest_bad = root / "dest_bad"
            rel_dir.mkdir()
            build_dir.mkdir()

            # Distinct native executables exercise the same ELF checks as releases.
            for bin_name in ("sooprwm", "sooprctl", "sooprtheme"):
                release.binary(build_dir / bin_name)

            tar_path = rel_dir / f"soopr-v{release.VERSION}-x86_64.tar.gz"
            with tarfile.open(tar_path, "w:gz") as tf:
                for bin_name in ("sooprwm", "sooprctl", "sooprtheme"):
                    tf.add(build_dir / bin_name, arcname=f"soopr-v{release.VERSION}/{bin_name}")

            digest = hashlib.sha256(tar_path.read_bytes()).hexdigest()
            sha_path = Path(f"{tar_path}.sha256")
            sha_path.write_text(f"{digest}  {tar_path.name}\n", encoding="utf-8")

            env = dict(os.environ, NO_COLOR="1", SOOPR_NO_GUM="1", SOOPR_TARGET_ARCH="x86_64")

            # 1. Valid SHA256 extracts & stages all binaries, Soopy, helper, policy, and catalog.
            subprocess.run(
                [
                    "bash", str(INSTALL_SH),
                    "--non-interactive",
                    "--skip-deps",
                    "--prebuilt",
                    "--release-url", rel_dir.as_uri(),
                    "--destdir", str(dest_good),
                    "--prefix", "/usr/local",
                ],
                capture_output=True,
                text=True,
                env=env,
                check=True,
                timeout=20,
            )
            expected_files = [
                dest_good / "usr/local/bin/sooprwm",
                dest_good / "usr/local/bin/sooprctl",
                dest_good / "usr/local/bin/sooprtheme",
                dest_good / "usr/local/bin/soopr-greeter",
                dest_good / "usr/local/bin/soopr-greeter-session",
                dest_good / "etc/greetd/config.toml",
                dest_good / "etc/soopr/greeter.toml",
                dest_good / "usr/local/bin/soopy",
                dest_good / "usr/local/bin/soopy_store.py",
                dest_good / "etc/pam.d/soopr-lock",
                dest_good / "etc/polkit-1/rules.d/50-soopr-soopy.rules",
                dest_good / "usr/lib/systemd/system/soopr-hotspot.service",
                dest_good / "usr/lib/soopr/soopy-helper",
                dest_good / "usr/share/polkit-1/actions/org.soopr.soopy.policy",
                dest_good / "usr/local/share/applications/soopy.desktop",
                dest_good / "usr/local/share/soopr/defaults/soopy/catalog.json",
                dest_good / "usr/share/wayland-sessions/soopr.desktop",
            ]
            for path in expected_files:
                self.assertTrue(path.is_file(), msg=f"missing staged file {path}")
            for notice in ("LICENSE-APACHE", "LICENSE-MIT", "THIRD-PARTY-NOTICES.md", "BRAND_POLICY.md", "ASSETS.md"):
                installed = dest_good / "usr/local/share/licenses/soopr" / notice
                self.assertEqual(installed.read_bytes(), (REPO_ROOT / notice).read_bytes())
            greeter = tomllib.loads((dest_good / "etc/soopr/greeter.toml").read_text())
            wall = dest_good / greeter["wallpaper"].lstrip("/")
            self.assertEqual(wall.read_bytes(), (REPO_ROOT / "assets/wallpaper/soopr-cyan-current-4k.png").read_bytes())
            for binary in build_dir.iterdir():
                self.assertEqual(binary.read_bytes(), (dest_good / "usr/local/bin" / binary.name).read_bytes())

            # 2. Mismatched SHA256 strictly aborts installation and stages nothing.
            sha_path.write_text(f"{'f' * 64}  {tar_path.name}\n", encoding="utf-8")
            bad_res = subprocess.run(
                [
                    "bash", str(INSTALL_SH),
                    "--non-interactive",
                    "--skip-deps",
                    "--prebuilt",
                    "--release-url", rel_dir.as_uri(),
                    "--destdir", str(dest_bad),
                ],
                capture_output=True,
                text=True,
                env=env,
                check=False,
                timeout=20,
            )
            self.assertNotEqual(bad_res.returncode, 0)
            self.assertIn("SHA256 CHECKSUM MISMATCH", bad_res.stderr)
            self.assertFalse((dest_bad / "usr/local/bin/sooprwm").exists())

    def test_tar_zst_install_and_update_configs_idempotency(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            # 1. Verify .tar.zst extraction & SHA256 verification when zstd is available.
            if shutil.which("zstd"):
                tar_raw = root / "bundle.tar"
                pkg_src = root / "src_bin"
                pkg_src.mkdir()
                (pkg_src / "soopr-demo").write_text("#!/bin/sh\necho ok\n", encoding="utf-8")
                (pkg_src / "soopr-demo").chmod(0o755)
                with tarfile.open(tar_raw, "w") as tf:
                    tf.add(pkg_src / "soopr-demo", arcname="bin/soopr-demo")
                zst_path = root / "bundle.tar.zst"
                subprocess.run(["zstd", "-q", "-f", str(tar_raw), "-o", str(zst_path)], check=True)
                zst_sha = hashlib.sha256(zst_path.read_bytes()).hexdigest()

                paths = store.SooprStorePaths(
                    installed_state=root / "data/soopy-installed.json",
                    bin_dir=root / "local/bin",
                    data_dir=root / "local/share/soopr",
                )
                zst_app = store.StoreApp(
                    pkg_name="soopr-demo-pack",
                    name="Demo Pack",
                    summary="Zstd tarball test",
                    source="soopr",
                    install_type="tarball",
                    status="available",
                    download_url=zst_path.as_uri(),
                    sha256=zst_sha,
                )
                store.install_soopr_app(zst_app, paths, allow_file_url=True)
                self.assertTrue((paths.bin_dir / "soopr-demo").is_file())
                demo, = store.installed_utilities(paths)
                self.assertEqual(demo.extra["executable"], "soopr-demo")
                store.remove_soopr_app("soopr-demo-pack", paths)
                self.assertFalse((paths.bin_dir / "soopr-demo").exists())

            # 2. Verify install.sh --update-configs creates .bak once and is idempotent on repeat run.
            sooprctl_bin = REPO_ROOT / "target/release/sooprctl"
            if sooprctl_bin.is_file():
                xdg_cfg = root / "xdg_config"
                xdg_cache = root / "xdg_cache"
                dest = root / "stage"
                (xdg_cfg / "soopr").mkdir(parents=True)
                (xdg_cfg / "soopr/soopr.toml").write_text(
                    "[swap]\nmode = 'zswap'\n[general]\ngaps_in = 8.0\n", encoding="utf-8"
                )
                env = dict(
                    os.environ,
                    NO_COLOR="1",
                    SOOPR_NO_GUM="1",
                    HOME=str(root),
                    XDG_CONFIG_HOME=str(xdg_cfg),
                    XDG_CACHE_HOME=str(xdg_cache),
                )
                cmd = [
                    "bash", str(INSTALL_SH),
                    "--non-interactive", "--skip-deps", "--skip-build",
                    "--destdir", str(dest), "--update-configs",
                ]
                subprocess.run(cmd, env=env, capture_output=True, text=True, check=True, timeout=30)
                baks_first = sorted((xdg_cfg / "soopr").glob("soopr.toml.bak.*"))
                self.assertEqual(len(baks_first), 1)
                self.assertIn("^soopy$", (xdg_cfg / "soopr/soopr.toml").read_text(encoding="utf-8"))

                subprocess.run(cmd, env=env, capture_output=True, text=True, check=True, timeout=30)
                baks_second = sorted((xdg_cfg / "soopr").glob("soopr.toml.bak.*"))
                self.assertEqual(baks_second, baks_first)
                self.assertIn("sooprwm --greeter", (dest / "usr/local/bin/soopr-greeter-session").read_text())
                self.assertIn('user = "greeter"', (dest / "etc/greetd/config.toml").read_text())
                self.assertIn("surface_opacity = 0.55", (dest / "etc/soopr/greeter.toml").read_text())
                self.assertFalse(list((dest / "etc").rglob("*.bak.*")))


if __name__ == "__main__":
    unittest.main()
