"""Comprehensive unit, security, and GTK4 integration tests for soopr-files (Sesi 3)."""
from __future__ import annotations

import hashlib
import io
import json
import os
import re
from pathlib import Path
import runpy
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import unittest
from unittest.mock import Mock, patch
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
import soopr_files_core as core
import soopr_ui as ui
from soopr_ui import Gdk, GLib, Gtk
import soopy_store as store
import release_fixture as release

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent
SOOPR_FILES_BIN = HERE / "soopr-files"
DESKTOP_FILE = HERE / "soopr-files.desktop"
SOOPR_TOML = REPO_ROOT / "defaults/soopr.toml"
CATALOG_JSON = REPO_ROOT / "defaults/soopy/catalog.json"
INSTALL_SH = REPO_ROOT / "install.sh"

files_app = runpy.run_path(str(SOOPR_FILES_BIN), run_name="soopr_files_test_mod")


class DirectoryNavigationAndListingTests(unittest.TestCase):
    def test_start_directory_resolution_paths_and_uris(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sub = root / "Folder With Spaces"
            sub.mkdir()
            note = sub / "hello world.txt"
            note.write_text("hi", encoding="utf-8")
            trash = root / "trash"

            # Omitted defaults to home
            d0, s0 = core.resolve_start_directory(None, home=root, trash_root=trash)
            self.assertEqual((d0, s0), (root, None))

            # file:// URI with URL-encoded spaces pointing to a file selects file in parent dir
            d1, s1 = core.resolve_start_directory(note.as_uri(), home=root, trash_root=trash)
            self.assertEqual((d1, s1), (sub, note))

            # trash:/// URI opens and initializes trash files dir
            d2, s2 = core.resolve_start_directory("trash:///", home=root, trash_root=trash)
            self.assertEqual((d2, s2), (trash / "files", None))
            self.assertTrue((trash / "info").is_dir())

    def test_listing_hidden_sorting_and_search_filtering(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Beta").mkdir()
            (root / "alpha").mkdir()
            (root / ".secret").write_text("hidden", encoding="utf-8")
            f2 = root / "photo2.png"
            f10 = root / "photo10.png"
            big = root / "bundle.tar.zst"
            f2.write_bytes(b"12")
            f10.write_bytes(b"12345")
            big.write_bytes(b"x" * 128)

            os.utime(f2, (1_700_000_100, 1_700_000_100))
            os.utime(f10, (1_700_000_300, 1_700_000_300))
            os.utime(big, (1_700_000_200, 1_700_000_200))

            # Hidden omitted by default
            visible, omitted = core.list_directory(root, show_hidden=False)
            self.assertEqual(omitted, 1)
            self.assertEqual(
                [e.name for e in visible],
                ["alpha", "Beta", "bundle.tar.zst", "photo2.png", "photo10.png"],
            )

            # Natural sort puts photo2.png before photo10.png; hidden shown when enabled
            with_hidden, omitted2 = core.list_directory(root, show_hidden=True)
            self.assertEqual(omitted2, 0)
            self.assertIn(".secret", [e.name for e in with_hidden])

            # Sort by size descending (directories still first when directories_first=True)
            by_size_desc, _ = core.list_directory(
                root, sort_by="size", ascending=False, directories_first=True
            )
            self.assertEqual(
                [e.name for e in by_size_desc],
                ["Beta", "alpha", "bundle.tar.zst", "photo10.png", "photo2.png"],
            )

            # Sort by modified ascending without directories_first
            os.utime(root / "alpha", (1_700_000_050, 1_700_000_050))
            os.utime(root / "Beta", (1_700_000_400, 1_700_000_400))
            by_mtime, _ = core.list_directory(
                root, sort_by="modified", ascending=True, directories_first=False
            )
            self.assertEqual(
                [e.name for e in by_mtime],
                ["alpha", "photo2.png", "bundle.tar.zst", "photo10.png", "Beta"],
            )

            # Sort by type
            by_type, _ = core.list_directory(root, sort_by="type", ascending=True)
            self.assertEqual([e.kind for e in by_type[:2]], ["folder", "folder"])
            self.assertIn("archive", [e.kind for e in by_type])

            # Live multi-token search filtering
            filtered, _ = core.list_directory(root, search_query="PHOTO 10")
            self.assertEqual([e.name for e in filtered], ["photo10.png"])

    def test_navigation_history_back_forward_up(self):
        nav = core.NavigationHistory(Path("/home/user"))
        self.assertFalse(nav.can_go_back)
        self.assertFalse(nav.can_go_forward)
        self.assertTrue(nav.can_go_up)

        nav.navigate_to(Path("/home/user/Documents"))
        nav.navigate_to(Path("/home/user/Documents/Work"))
        self.assertTrue(nav.can_go_back)

        self.assertEqual(nav.go_back(), Path("/home/user/Documents"))
        self.assertTrue(nav.can_go_forward)
        self.assertEqual(nav.go_back(), Path("/home/user"))
        self.assertIsNone(nav.go_back())

        self.assertEqual(nav.go_forward(), Path("/home/user/Documents"))
        # Navigating to a new folder clears forward history
        nav.navigate_to(Path("/home/user/Downloads"))
        self.assertFalse(nav.can_go_forward)
        self.assertEqual(nav.go_up(), Path("/home/user"))


class FileOperationsAndTrashTests(unittest.TestCase):
    def test_crud_duplicate_paste_conflicts_and_properties(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            trash = root / "Trash"
            work = core.create_folder(root, "Workspace")
            self.assertTrue(work.is_dir())

            # Invalid names rejected cleanly
            for invalid in ("", "   ", ".", "..", "a/b", "bad\x00name"):
                with self.assertRaises(ValueError):
                    core.create_folder(work, invalid)

            note = core.create_empty_file(work, "draft.md")
            note.write_text("# Soopr Files\nHello glass world!\n", encoding="utf-8")

            renamed = core.rename_item(note, "readme.md")
            self.assertFalse(note.exists())
            self.assertTrue(renamed.is_file())

            # Duplicate preserves compound extensions & increments copy counter
            tar_dummy = work / "pack.tar.zst"
            tar_dummy.write_bytes(b"zst-bytes")
            dup1 = core.duplicate_item(tar_dummy)
            dup2 = core.duplicate_item(tar_dummy)
            self.assertEqual(dup1.name, "pack (copy).tar.zst")
            self.assertEqual(dup2.name, "pack (copy 2).tar.zst")

            # Copy / Cut / Paste across folders with conflict handling
            dest = core.create_folder(root, "Destination")
            (dest / "readme.md").write_text("old-content", encoding="utf-8")
            conflicts = core.find_paste_conflicts([renamed], dest, mode="copy")
            self.assertEqual(conflicts, [dest / "readme.md"])

            # Policy 1: Auto-rename keeps old file untouched
            pasted_renamed = core.paste_items([renamed], dest, mode="copy", conflict_policy="rename")
            self.assertEqual(pasted_renamed, [dest / "readme (2).md"])
            self.assertEqual((dest / "readme.md").read_text(encoding="utf-8"), "old-content")

            # Policy 2: Overwrite replaces target content
            core.paste_items([renamed], dest, mode="copy", conflict_policy="overwrite")
            self.assertIn("Hello glass world!", (dest / "readme.md").read_text(encoding="utf-8"))

            # Moving a directory into itself/descendant is strictly blocked
            nested = core.create_folder(work, "Nested")
            with self.assertRaisesRegex(ValueError, "into itself"):
                core.paste_items([work], nested, mode="cut")

            # Cut-paste moves file
            moved = core.paste_items([dup2], dest, mode="cut")
            self.assertEqual(moved, [dest / "pack (copy 2).tar.zst"])
            self.assertFalse(dup2.exists())

            # Properties calculation (file & recursive directory)
            f_props = core.compute_properties(dest / "readme.md")
            self.assertEqual(f_props.name, "readme.md")
            self.assertGreater(f_props.size_bytes, 10)
            self.assertEqual(len(f_props.permissions_octal), 4)

            d_props = core.compute_properties(dest)
            self.assertTrue(d_props.is_dir)
            self.assertEqual(d_props.item_count, 3)
            self.assertGreater(d_props.size_bytes, f_props.size_bytes)

            # FreeDesktop Trash move, inspect, restore, and empty
            orig_file = work / "important.txt"
            orig_file.write_text("restore-me", encoding="utf-8")
            [trashed_path] = core.move_to_trash([orig_file], trash_root=trash)
            self.assertFalse(orig_file.exists())
            self.assertTrue(trashed_path.is_file())

            trash_entries, _ = core.list_directory(trash / "files", trash_root=trash)
            self.assertEqual(len(trash_entries), 1)
            self.assertEqual(trash_entries[0].trash_orig_path, str(orig_file))

            [restored_path] = core.restore_from_trash([trashed_path], trash_root=trash)
            self.assertEqual(restored_path, orig_file)
            self.assertEqual(orig_file.read_text(encoding="utf-8"), "restore-me")

            core.move_to_trash([dup1], trash_root=trash)
            self.assertEqual(core.empty_trash(trash_root=trash), 1)
            self.assertEqual(list((trash / "files").iterdir()), [])
            self.assertEqual(list((trash / "info").iterdir()), [])

    def test_shell_free_open_and_kitty_launch(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            doc = root / "report.pdf"
            doc.write_bytes(b"%PDF-1.7")

            popen_mock = Mock()
            argv_open = core.open_with_default_app(
                doc,
                which_fn=lambda cmd: "/usr/bin/gio" if cmd == "gio" else None,
                popen_fn=popen_mock,
            )
            self.assertEqual(argv_open, ["gio", "open", str(doc)])
            popen_mock.assert_called_once()

            popen_mock.reset_mock()
            argv_term = core.open_terminal_here(
                root,
                terminal_argv=["kitty"],
                which_fn=lambda _cmd: "/usr/bin/kitty",
                popen_fn=popen_mock,
            )
            self.assertEqual(argv_term, ["kitty", "--directory", str(root)])
            popen_mock.assert_called_once()


class ArchiveAndSlipSecurityTests(unittest.TestCase):
    def test_archive_format_detection_and_suffix_stripping(self):
        cases = [
            ("release.zip", ".zip", "release"),
            ("src.tar", ".tar", "src"),
            ("src.tar.gz", ".tar.gz", "src"),
            ("src.tgz", ".tar.gz", "src"),
            ("src.tar.xz", ".tar.xz", "src"),
            ("src.txz", ".tar.xz", "src"),
            ("src.tar.bz2", ".tar.bz2", "src"),
            ("pkg.tar.zst", ".tar.zst", "pkg"),
            ("backup.7z", ".7z", "backup"),
            ("photos.rar", ".rar", "photos"),
        ]
        for filename, expected_fmt, expected_stem in cases:
            self.assertEqual(core.detect_archive_format(filename), expected_fmt, msg=filename)
            self.assertEqual(core.strip_archive_suffix(filename), expected_stem, msg=filename)
        self.assertIsNone(core.detect_archive_format("notes.txt"))

    def test_zip_tar_gz_and_tar_zst_roundtrip_extract_here_and_subfolder(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src_dir = root / "project"
            (src_dir / "nested").mkdir(parents=True)
            (src_dir / "hello.txt").write_text("hello archive!", encoding="utf-8")
            (src_dir / "nested/data.json").write_text('{"ok": true}\n', encoding="utf-8")

            # 1. Compress to .zip & extract into subfolder (plus deduplicated second extract)
            zip_out = core.compress_to_zip([src_dir])
            self.assertEqual(zip_out.name, "project.zip")
            self.assertTrue(zip_out.is_file())

            ext_root = root / "extracted_zip"
            ext_root.mkdir()
            sub1 = core.extract_archive(zip_out, ext_root, into_subfolder=True)
            self.assertEqual(sub1, ext_root / "project")
            self.assertEqual(
                (sub1 / "project/hello.txt").read_text(encoding="utf-8"),
                "hello archive!",
            )

            # Second Extract to "project/" auto-deduplicates to "project (2)/"
            sub2 = core.extract_archive(zip_out, ext_root, into_subfolder=True)
            self.assertEqual(sub2, ext_root / "project (2)")
            self.assertTrue((sub2 / "project/nested/data.json").is_file())

            # 2. Compress to .tar.zst (when zstd available) & Extract Here
            if shutil.which("zstd"):
                zst_out = core.compress_to_tar_zst([src_dir])
                self.assertEqual(zst_out.name, "project.tar.zst")
                here_dir = root / "here_zst"
                here_dir.mkdir()
                res_dir = core.extract_archive(zst_out, here_dir, into_subfolder=False)
                self.assertEqual(res_dir, here_dir)
                self.assertEqual(
                    (here_dir / "project/hello.txt").read_text(encoding="utf-8"),
                    "hello archive!",
                )

            # 3. Fallback to .tar.gz when zstd is unavailable, then extract .tar.gz
            tgz_out = core.compress_to_tar_zst([src_dir], which_fn=lambda _cmd: None)
            self.assertEqual(tgz_out.name, "project.tar.gz")
            here_tgz = root / "here_tgz"
            here_tgz.mkdir()
            core.extract_archive(tgz_out, here_tgz, into_subfolder=False)
            self.assertEqual(
                (here_tgz / "project/nested/data.json").read_text(encoding="utf-8"),
                '{"ok": true}\n',
            )

    def test_strict_zipslip_rejection_leaves_zero_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dest = root / "safe_box"
            dest.mkdir()

            malicious_entries = [
                "../escaped_zip.txt",
                "nested/../../escaped_zip2.txt",
                "/tmp/soopr_zipslip_abs_must_never_exist.txt",
                "..\\windows_traversal.txt",
            ]
            for idx, bad_name in enumerate(malicious_entries):
                evil_zip = root / f"evil_{idx}.zip"
                with zipfile.ZipFile(evil_zip, "w") as zf:
                    zf.writestr("innocent.txt", "bait")
                    zf.writestr(bad_name, "pwned")

                with self.assertRaises(core.UnsafeArchiveError, msg=f"failed on {bad_name!r}"):
                    core.extract_archive(evil_zip, dest, into_subfolder=False)

                # Atomic staging ensures even 'innocent.txt' was NOT leaked into dest!
                self.assertEqual(list(dest.iterdir()), [])
                self.assertFalse((root / "escaped_zip.txt").exists())
                self.assertFalse((root / "escaped_zip2.txt").exists())
                self.assertFalse(Path("/tmp/soopr_zipslip_abs_must_never_exist.txt").exists())

            # Zip symlink member must also be rejected
            sym_zip = root / "symlink_evil.zip"
            with zipfile.ZipFile(sym_zip, "w") as zf:
                zi = zipfile.ZipInfo("link_out")
                zi.create_system = 3
                zi.external_attr = (stat.S_IFLNK | 0o777) << 16
                zf.writestr(zi, "/etc/passwd")
            with self.assertRaises(core.UnsafeArchiveError):
                core.extract_archive(sym_zip, dest, into_subfolder=False)
            self.assertEqual(list(dest.iterdir()), [])

    def test_strict_tarslip_and_symlink_rejection_leaves_zero_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dest = root / "safe_tar_box"
            dest.mkdir()

            for idx, bad_name in enumerate(
                ("../escaped_tar.sh", "a/b/../../../escaped_tar2.sh", "/etc/evil_abs")
            ):
                evil_tar = root / f"evil_{idx}.tar.gz"
                with tarfile.open(evil_tar, "w:gz") as tf:
                    good = tarfile.TarInfo("innocent.txt")
                    good_bytes = b"clean"
                    good.size = len(good_bytes)
                    tf.addfile(good, io.BytesIO(good_bytes))

                    bad = tarfile.TarInfo(bad_name)
                    payload = b"echo pwned\n"
                    bad.size = len(payload)
                    tf.addfile(bad, io.BytesIO(payload))

                with self.assertRaises(core.UnsafeArchiveError, msg=f"failed on {bad_name!r}"):
                    core.extract_archive(evil_tar, dest, into_subfolder=False)
                self.assertEqual(list(dest.iterdir()), [])
                self.assertFalse((root / "escaped_tar.sh").exists())
                self.assertFalse((root / "escaped_tar2.sh").exists())

            # Tar symlink escape attempt (entry 1: symlink 'sub -> ..', entry 2: 'sub/pwn.txt')
            sym_tar = root / "evil_symlink.tar.gz"
            with tarfile.open(sym_tar, "w:gz") as tf:
                lnk = tarfile.TarInfo("sub")
                lnk.type = tarfile.SYMTYPE
                lnk.linkname = ".."
                tf.addfile(lnk)

                follow = tarfile.TarInfo("sub/pwn.txt")
                follow.size = 5
                tf.addfile(follow, io.BytesIO(b"pwned"))

            with self.assertRaises(core.UnsafeArchiveError):
                core.extract_archive(sym_tar, dest, into_subfolder=True)
            self.assertEqual(list(dest.iterdir()), [])
            self.assertFalse((root / "pwn.txt").exists())

            # Also verify .tar.zst TarSlip rejection when zstd is available
            if shutil.which("zstd"):
                raw_evil_tar = root / "evil_zst.tar"
                with tarfile.open(raw_evil_tar, "w") as tf:
                    bad = tarfile.TarInfo("../zst_escaped.sh")
                    bad.size = 6
                    tf.addfile(bad, io.BytesIO(b"pwned\n"))
                evil_zst = root / "evil_zst.tar.zst"
                subprocess.run(
                    ["zstd", "-q", "-f", "-o", str(evil_zst), "--", str(raw_evil_tar)],
                    check=True,
                )
                with self.assertRaises(core.UnsafeArchiveError):
                    core.extract_archive(evil_zst, dest, into_subfolder=False)
                self.assertEqual(list(dest.iterdir()), [])
                self.assertFalse((root / "zst_escaped.sh").exists())

    def test_graceful_missing_7z_and_unrar_errors(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            a7z = root / "sample.7z"
            arar = root / "sample.rar"
            a7z.write_bytes(b"7z-mock")
            arar.write_bytes(b"Rar!-mock")

            with self.assertRaises(core.ArchiveToolMissingError):
                core.extract_archive(a7z, root, which_fn=lambda _cmd: None)
            with self.assertRaises(core.ArchiveToolMissingError):
                core.extract_archive(arar, root, which_fn=lambda _cmd: None)


class MountedDevicesAndPlacesTests(unittest.TestCase):
    def test_xdg_places_and_mounted_device_parsers(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            cfg = home / ".config"
            cfg.mkdir()
            (cfg / "user-dirs.dirs").write_text(
                'XDG_DOWNLOAD_DIR="$HOME/MyDownloads"\nXDG_PICTURES_DIR="$HOME/Shots"\n',
                encoding="utf-8",
            )
            places = core.list_xdg_places(home=home, config_home=cfg, data_home=home / ".local/share")
            by_key = {p.key: p for p in places}
            self.assertEqual(
                list(by_key.keys()),
                ["home", "desktop", "documents", "downloads", "pictures", "music", "videos", "trash"],
            )
            self.assertEqual(by_key["downloads"].path, home / "MyDownloads")
            self.assertEqual(by_key["pictures"].path, home / "Shots")
            self.assertTrue(by_key["trash"].is_trash)

        sample_lsblk = json.dumps(
            {
                "blockdevices": [
                    {
                        "name": "zram0",
                        "path": "/dev/zram0",
                        "fstype": "swap",
                        "size": 4294967296,
                        "mountpoints": ["[SWAP]"],
                        "rm": False,
                        "type": "disk",
                    },
                    {
                        "name": "nvme0n1",
                        "path": "/dev/nvme0n1",
                        "model": "Samsung 990 PRO",
                        "rm": False,
                        "type": "disk",
                        "children": [
                            {
                                "name": "nvme0n1p1",
                                "path": "/dev/nvme0n1p1",
                                "fstype": "vfat",
                                "size": 536870912,
                                "mountpoints": ["/boot/efi"],
                                "rm": False,
                                "type": "part",
                            },
                            {
                                "name": "nvme0n1p2",
                                "path": "/dev/nvme0n1p2",
                                "label": "ArchRoot",
                                "fstype": "btrfs",
                                "size": 512110190592,
                                "mountpoints": ["/"],
                                "rm": False,
                                "type": "part",
                            },
                        ],
                    },
                    {
                        "name": "sda",
                        "path": "/dev/sda",
                        "model": "SanDisk Extreme",
                        "rm": True,
                        "type": "disk",
                        "children": [
                            {
                                "name": "sda1",
                                "path": "/dev/sda1",
                                "label": "SOOPR_USB",
                                "fstype": "exfat",
                                "size": 64000000000,
                                "mountpoints": ["/run/media/user/SOOPR_USB"],
                                "rm": True,
                                "type": "part",
                            },
                            {
                                "name": "sda2",
                                "path": "/dev/sda2",
                                "label": "BACKUP_VOL",
                                "fstype": "ext4",
                                "size": 32000000000,
                                "mountpoints": [None],
                                "rm": True,
                                "type": "part",
                            },
                        ],
                    },
                ]
            }
        )
        devs = core.parse_lsblk_json(sample_lsblk)
        by_dev = {d.device: d for d in devs}
        self.assertNotIn("/dev/zram0", by_dev)
        self.assertNotIn("/dev/nvme0n1p1", by_dev)
        self.assertEqual(by_dev["/dev/nvme0n1p2"].label, "ArchRoot (/)")
        self.assertFalse(by_dev["/dev/nvme0n1p2"].can_unmount)
        self.assertEqual(by_dev["/dev/sda1"].label, "SOOPR_USB")
        self.assertTrue(by_dev["/dev/sda1"].can_unmount)
        self.assertEqual(by_dev["/dev/sda1"].icon_key, "usb")
        self.assertTrue(by_dev["/dev/sda2"].can_mount)
        self.assertEqual(by_dev["/dev/sda2"].mount_point, "")

        # Fallback /proc/mounts parser with octal space escape
        proc_sample = (
            "proc /proc proc rw 0 0\n"
            "/dev/nvme0n1p2 / btrfs rw 0 0\n"
            "/dev/sdb1 /run/media/user/My\\040Drive vfat rw 0 0\n"
        )
        fallback = core.parse_proc_mounts(proc_sample, usage_fn=lambda _p: (16 * 1024**3, 0, 8 * 1024**3))
        self.assertEqual(len(fallback), 2)
        self.assertEqual(fallback[1].mount_point, "/run/media/user/My Drive")
        self.assertEqual(fallback[1].label, "My Drive")
        self.assertTrue(fallback[1].can_unmount)

        # Safe mount / unmount shell-free argv & guardrails
        calls = []

        def fake_runner(argv, timeout=10.0):
            calls.append(argv)
            return 0, "Mounted /dev/sda2 at /run/media/user/BACKUP_VOL.\n", ""

        mounted_at = core.mount_device("/dev/sda2", runner=fake_runner)
        self.assertEqual(mounted_at, "/run/media/user/BACKUP_VOL")
        self.assertEqual(calls[-1], ["udisksctl", "mount", "-b", "/dev/sda2"])

        core.unmount_device("/dev/sda1", "/run/media/user/SOOPR_USB", runner=fake_runner)
        self.assertEqual(calls[-1], ["udisksctl", "unmount", "-b", "/dev/sda1"])

        with self.assertRaises(ValueError):
            core.unmount_device("/dev/nvme0n1p2", "/", runner=fake_runner)
        with self.assertRaises(ValueError):
            core.mount_device("--evil-flag", runner=fake_runner)


class FilesWindowTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def window(self):
        window = files_app["SooprFilesWindow"](
            start_arg=str(self.root), home_dir=self.root, trash_root=self.root / "trash",
            auto_load_devices=False,
        )
        self.addCleanup(window.destroy)
        self.addCleanup(window.shutdown)
        return window

    def test_connected_material_and_quarter_circle_junctions(self):
        from gi.repository import Gsk
        overlay = files_app["material_overlay"]
        for alpha in (.25, .37, .55, .65, .8, .95):
            combined = alpha + (1 - alpha) * overlay(alpha)
            self.assertGreater(combined, alpha)
            self.assertLess(combined, 1)
            if alpha <= .65:
                self.assertAlmostEqual(combined, alpha + .18)
        for scale in (1, 1.25, 1.5, 1.75):
            def inside(row, x, y):
                path = files_app["connected_path"](220, 840, 400, row)
                from gi.repository import Graphene
                return path.in_fill(Graphene.Point().init(round(x*scale)/scale, round(y*scale)/scale),
                                    Gsk.FillRule.WINDING)
            for y, sign in [(100, -1), (140, 1)]:
                self.assertTrue(inside((100, 40), 218, y + 2 * sign))
                self.assertFalse(inside((100, 40), 212, y + 8 * sign))
            for x in range(15, 230):
                self.assertTrue(inside((100, 40), x, 120))
            for row in (None, (-60, 40), (410, 40)):
                self.assertFalse(inside(row, 100, 120))
                self.assertTrue(inside(row, 224, 120))

    def test_deepest_sidebar_location_history_and_cleanup(self):
        w = self.window()
        docs = self.root / "Documents"
        sub = docs / "Notes"
        sub.mkdir(parents=True)
        w.navigate_to(sub)
        self.assertEqual(w.split.selected, dict(w.place_rows)[docs])
        w.go_up()
        self.assertEqual(w.split.selected, dict(w.place_rows)[docs])
        w.go_up()
        self.assertEqual(w.split.selected, dict(w.place_rows)[self.root])
        w.go_back()
        self.assertEqual(w.split.selected, dict(w.place_rows)[docs])
        w.go_forward()
        self.assertEqual(w.split.selected, dict(w.place_rows)[self.root])
        w._activate_place(next(p for p in w.places if p.is_trash))
        self.assertEqual(w.split.selected, dict(w.place_rows)[w.trash_root / "files"])
        w.present()
        ctx = GLib.MainContext.default()
        deadline = time.monotonic() + 1
        while not w.split.current and time.monotonic() < deadline:
            ctx.iteration(False)
        self.assertTrue(w.split.current)
        w.navigate_to(docs)
        self.assertTrue(w.split.tick)
        w.navigate_to(self.root)
        self.assertEqual(w.split.origin, w.split.current)
        w.shutdown()
        self.assertFalse(w.split.tick)

    def test_symlink_location_and_interrupted_view_switch(self):
        w = self.window()
        docs = self.root / "Documents"
        docs.mkdir()
        (docs / "example").touch()
        alias = self.root / "alias"
        alias.symlink_to(docs, target_is_directory=True)
        w.navigate_to(alias)
        self.assertEqual(w.split.selected, dict(w.place_rows)[docs])
        w.set_view_mode("list")
        w.set_view_mode("grid")
        w.go_back()
        self.assertFalse(w.list_rows_box.get_first_child())
        self.assertEqual(set(w.item_widgets), {alias, docs})

    def test_mounted_subdirectory_and_failure_do_not_leave_stale_selection(self):
        w = self.window()
        mount = self.root / "volume"
        sub = mount / "Data"
        sub.mkdir(parents=True)
        w.devices = [core.MountedDevice("/dev/test", "Data", mount_point=str(mount))]
        w._refresh_devices_ui()
        w.navigate_to(sub)
        self.assertEqual(w.split.selected, dict(w.device_rows)[mount])
        w.reload_directory()
        self.assertEqual(w.split.selected, dict(w.device_rows)[mount])
        w.go_back()
        self.assertTrue(w.entries)
        with patch.object(core, "list_directory", side_effect=OSError("disconnected")):
            w.go_forward()
        self.assertFalse(w.entries)
        self.assertFalse(w.item_widgets)
        self.assertEqual(w.empty_title_lbl.get_text(), "Cannot read folder")

    def test_sidebar_hidden_scrollbar_keeps_native_scroll_and_focus(self):
        win = self.window()
        win.devices = [core.MountedDevice(f"/dev/mock{i}", str(i), mount_point=f"/mnt/mock{i}")
                       for i in range(32)]
        win._refresh_devices_ui()
        sidebar = win.sidebar_scroll
        self.assertEqual(sidebar.get_policy(), (Gtk.PolicyType.NEVER, Gtk.PolicyType.EXTERNAL))
        win.present()

        def wait_for(predicate):
            end = time.monotonic() + 1.5
            while not predicate() and time.monotonic() < end:
                GLib.MainContext.default().iteration(False)
                time.sleep(.002)
            self.assertTrue(predicate())

        adj = sidebar.get_vadjustment()
        wait_for(lambda: adj.get_page_size() > 0 and adj.get_upper() > adj.get_page_size())
        self.assertFalse(sidebar.get_vscrollbar().get_mapped())
        width = sidebar.get_width()
        scroll = [c for c in sidebar.observe_controllers() if isinstance(c, Gtk.EventControllerScroll)]
        for delta in (.42, 1.):
            before = adj.get_value()
            self.assertTrue(any(c.emit("scroll", 0., delta) for c in scroll))
            wait_for(lambda: adj.get_value() > before)
            self.assertFalse(sidebar.get_vscrollbar().get_mapped())
        dest, button = win.device_rows[-1]
        win.history.navigate_to(dest)
        win._select_location()
        wait_for(lambda: adj.get_value() + adj.get_page_size() >= adj.get_upper() - 4)
        self.assertEqual(win.split.selected, button)
        self.assertEqual(sidebar.get_width(), width)
        win.place_rows[0][1].grab_focus()
        wait_for(lambda: adj.get_value() < 50)
        self.assertFalse(sidebar.get_vscrollbar().get_mapped())
        self.assertEqual(win.split.selected, button)

    def test_other_partitions_and_sidebar_allocation(self):
        children = [
            dict(name="nvme0n1p1", type="part", mountpoint="/", fstype="ext4"),
            dict(name="nvme0n1p2", type="part", mountpoint="/boot", fstype="vfat"),
            dict(name="nvme0n1p3", type="part", partlabel="Windows", fstype="ntfs",
                 size=177_000_000_000, mountpoint=None),
            dict(name="nvme0n1p4", type="part", fstype="swap"),
            dict(name="nvme0n1p5", type="part", fstype="crypto_LUKS"),
            dict(name="loop0", type="loop", fstype="ext4", mountpoint="/mnt"),
            dict(name="zram0", type="disk", fstype="ext4", rm=True),
        ]
        data = {"blockdevices": [dict(name="nvme0n1", type="disk", children=children)]}
        devs = core.parse_lsblk_json(json.dumps(data))
        self.assertEqual([d.mount_point for d in devs], ["/", "/boot", ""])
        dev = devs[-1]
        self.assertTrue(dev.can_mount)
        self.assertEqual((dev.label, dev.size_label, dev.fstype), ("Windows", "177 GB", "ntfs"))
        self.assertFalse(any(d.can_unmount for d in devs))
        win = self.window()
        win.devices = devs
        win._refresh_devices_ui()
        self.assertEqual(win.partitions_heading.get_text(), "Other Partitions")
        self.assertTrue(win.partitions_heading.get_visible())
        self.assertFalse(win.sidebar_scroll.get_hexpand())
        win.sidebar_scroll.get_parent().allocate(1400, 700, -1, None)
        self.assertEqual(win.sidebar_scroll.get_size_request()[0], 220)
        self.assertEqual(win.canvas_host.get_width(), 1180)
        runner = Mock(return_value=(0, f"Mounted {dev.device} at {self.root}.", ""))
        mount_device = core.mount_device
        with patch.object(core, "mount_device", side_effect=lambda dev: mount_device(dev, runner=runner)), \
             patch.object(win, "run_background_job", side_effect=lambda _, work, done: done(work(None))), \
             patch.object(win, "reload_devices"), patch.object(win, "navigate_to") as navigate:
            win.partitions_box.get_first_child().get_first_child().emit("clicked")
            self.assertEqual(runner.call_args.args[0], ["udisksctl", "mount", "-b", dev.device])
            navigate.assert_called_once_with(self.root)

    def test_type_column_tooltip_and_selection(self):
        (self.root / "dir").mkdir()
        for name in ("a.zip", "b.png", "c.html", "d.so.1", "run"):
            (self.root / name).touch()
        (self.root / "run").chmod(0o755)
        win = self.window()
        self.assertEqual([e.type_label for e in win.entries],
                         ["Folder", "ZIP Archive", "PNG Image", "HTML Document", "Shared Library", "Executable"])
        self.assertEqual(win.col_type_btn.get_label(), "Type")
        win.handle_item_click_selection(2)
        self.assertIn("PNG Image", win.selection_label.get_text())
        self.assertIn("PNG Image", win._entry_tooltip(win.entries[2]))
        win.col_type_btn.emit("clicked")
        self.assertEqual(win.sort_by, "type")

    def test_script_permissions_and_spawn_error(self):
        script = self.root / "test ; script.sh"
        script.write_text("#!/bin/sh\nexit 0\n")
        win = self.window()
        win.handle_item_click_selection(0)
        with patch.object(win, "_popup_context_menu") as menu:
            win.open_item_context_menu(0, 0)
            make = next(row for row in menu.call_args.args[0] if row and row[0] == "Make Executable")
            make[1]()
            self.assertTrue(os.access(script, os.X_OK))
            win.handle_item_click_selection(0)
            win.open_item_context_menu(0, 0)
            action = next(row for row in menu.call_args.args[0] if row and row[0] == "Run")
            with patch.object(subprocess, "Popen", side_effect=OSError("spawn failed")) as spawn:
                action[1]()
                self.assertEqual(spawn.call_args.args[0], [str(script)])
                self.assertIn("spawn failed", win.toast_label.get_text())

    def test_direct_elf_and_appimage(self):
        spawn = Mock()
        for name, data in (("binary", b"\x7fELF"), ("Demo.AppImage", b"")):
            path = self.root / name
            path.write_bytes(data)
            with self.assertRaisesRegex(PermissionError, "Make Executable"):
                core.open_with_default_app(path, popen_fn=spawn)
            core.make_executable(path)
            self.assertEqual(core.open_with_default_app(path, popen_fn=spawn), [str(path)])
            self.assertTrue(spawn.call_args.kwargs["start_new_session"])
            self.assertEqual(spawn.call_args.kwargs["cwd"], str(self.root))
            self.assertFalse(spawn.call_args.kwargs.get("shell"))
        with patch.object(Path, "stat", return_value=Mock(st_mode=0o104755, st_uid=0)):
            self.assertEqual(core.executable_argv(path), [str(path)])


class PickerTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def window(self, picker, **kwargs):
        window = files_app["SooprFilesWindow"](picker=picker, start_arg=str(self.root),
                                               auto_load_devices=False, **kwargs)
        self.addCleanup(window.destroy)
        self.addCleanup(window.shutdown)
        return window

    def test_multiple_filters_and_save(self):
        for name in ["a.png", "b.jpg", "c.txt"]:
            (self.root / name).touch()
        (self.root / "folder").mkdir()
        images = ["Images", [[1, "image/*"]]]
        window = self.window("file", multiple=True, filters=[["Text", [[0, "*.txt"]]], images],
                             current_filter=images)
        self.assertEqual([e.name for e in window.entries], ["folder", "a.png", "b.jpg"])
        self.assertIn(files_app["ALL_FILES"], window.filters)
        window.handle_item_click_selection(1)
        window.handle_item_click_selection(2, ctrl=True)
        window.accept_picker()
        self.assertEqual(window.paths, [self.root / "a.png", self.root / "b.jpg"])
        save = self.window("save", current_name="c.txt")
        self.assertEqual(save.name_entry.get_text(), "c.txt")
        save.name_entry.set_text("../escape")
        self.assertFalse(save.select_btn.get_sensitive())
        save.name_entry.set_text("c.txt")
        save.accept_picker()
        self.assertTrue(save.modal_scrim.get_visible())
        self.assertFalse(save.paths)
        save.modal_card.get_last_child().get_last_child().emit("clicked")
        self.assertEqual(save.paths, [self.root / "c.txt"])
        save = self.window("save", current_name="new")
        save.name_entry.emit("activate")
        self.assertEqual(save.paths, [self.root / "new"])
        self.assertFalse(save.picked.exists())

    def test_modes_selection_stdout_and_cancel(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "folder").mkdir()
            (root / "note.txt").write_text("text")
            for suffix in ("png", "jpg", "jpeg", "webp", "SVG", "ico"):
                (root / ("image." + suffix)).write_bytes(b"test")
            for mode, target in (("file", "note.txt"), ("image", "image.SVG"), ("folder", "folder")):
                argv = ["--pick-" + mode, "--start-dir", tmp, "--title", "Pick here"]
                args = files_app["parse_args"](argv)
                self.assertEqual((args.picker, args.start_dir, args.title), (mode, tmp, "Pick here"))

                def select(window):
                    self.assertTrue(window.get_modal())
                    self.assertEqual(window.get_title(), "Pick here")
                    if mode == "image":
                        self.assertEqual(len(window.entries), 7)
                        self.assertTrue(all(e.is_dir or e.supports_thumbnail for e in window.entries))
                    if mode == "folder":
                        self.assertEqual(window.picker_path(), root)
                        self.assertTrue(all(e.is_dir for e in window.entries))
                    window.handle_item_click_selection(next(i for i, e in enumerate(window.entries)
                                                            if e.name == target))
                    self.assertTrue(window.select_btn.get_sensitive())
                    window.select_btn.emit("clicked")

                win = files_app["SooprFilesWindow"](start_arg=tmp, picker=mode, title="Pick here",
                                                     auto_load_devices=False)
                select(win)
                self.assertEqual(win.picked, root / target)
                win.shutdown()
                win.destroy()
            with self.assertRaises(SystemExit), patch("sys.stderr"):
                files_app["parse_args"](["--pick-folder", "--pick-file"])
            result = subprocess.run([SOOPR_FILES_BIN, "--pick-file", "--start-dir", tmp,
                                     "--smoke-close-ms", "75"], capture_output=True, timeout=6)
            self.assertEqual((result.returncode, result.stdout), (1, b""))

    def test_accept_real_application(self):
        code = """
import runpy, sys
app = runpy.run_path(sys.argv[1], run_name="pick_test")
win = app["SooprFilesWindow"]
present = win.present
def select(window):
    present(window)
    app["GLib"].idle_add(window.accept_picker)
win.present = select
sys.exit(app["main"](["--pick-folder", "--start-dir", sys.argv[2]]))
"""
        with tempfile.TemporaryDirectory(prefix="Pick folder ") as tmp:
            result = subprocess.run([sys.executable, "-c", code, SOOPR_FILES_BIN, tmp],
                                    capture_output=True, timeout=6, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, tmp + "\n")


class SooprFilesGtkAndIntegrationTests(unittest.TestCase):
    def test_css_and_contrast_across_all_four_presets(self):
        presets = [
            ("dark", "#1e1e2e", "#f4f5ff", "#89b4fa", "#11111b", True),
            ("light", "#f5f7fb", "#282c3a", "#2563eb", "#ffffff", False),
            ("catppuccin-mocha", "#1e1e2e", "#cdd6f4", "#89b4fa", "#11111b", True),
            ("catppuccin-latte", "#eff1f5", "#4c4f69", "#1e66f5", "#ffffff", False),
        ]
        for preset_name, bg, fg, accent, on_accent, light_ink in presets:
            errors = []
            provider = Gtk.CssProvider()
            provider.connect("parsing-error", lambda _, _sec, err: errors.append(str(err)))
            theme_snippet = (
                f"@define-color window_bg_color {bg};\n"
                f"@define-color window_fg_color {fg};\n"
                f"@define-color accent_bg_color {accent};\n"
                f"@define-color accent_fg_color {on_accent};\n"
            )
            provider.load_from_string(
                ui.FALLBACK + files_app["CSS_DEFAULTS"] + theme_snippet + ui.BASE + files_app["CSS"]
            )
            self.assertEqual(errors, [], msg=f"CSS error in {preset_name}: {errors}")

            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                tdir = root / "theme"
                tdir.mkdir()
                (tdir / "gtk4.css").write_text(theme_snippet, encoding="utf-8")
                with patch.dict(files_app["SooprFilesWindow"].load_style.__globals__, THEME_DIR=tdir):
                    win = files_app["SooprFilesWindow"](
                        start_arg=str(root),
                        home_dir=root,
                        trash_root=root / "trash",
                        auto_load_devices=False,
                    )
                    self.addCleanup(win.destroy)
                    self.addCleanup(win.shutdown)
                    self.assertEqual(
                        win.count_label.get_color().red > 0.5,
                        light_ink,
                        msg=preset_name,
                    )

    def test_window_views_selection_shortcuts_and_clean_shutdown(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Docs").mkdir()
            (root / ".hiddenrc").write_text("x=1", encoding="utf-8")
            (root / "alpha.txt").write_text("alpha", encoding="utf-8")
            arch = core.compress_to_zip([root / "alpha.txt"], root / "bundle.zip")

            # Valid tiny PNG for async thumbnailer verification
            png_path = root / "preview.png"
            surf = ui.cairo.ImageSurface(ui.cairo.FORMAT_ARGB32, 32, 32)
            cr = ui.cairo.Context(surf)
            cr.set_source_rgb(0.2, 0.6, 0.95)
            cr.paint()
            surf.write_to_png(str(png_path))

            win = files_app["SooprFilesWindow"](
                start_arg=str(root),
                home_dir=root,
                trash_root=root / "trash",
                auto_load_devices=False,
            )
            self.addCleanup(win.destroy)

            # Drain pending GLib main context events so async thumbnail callback completes
            ctx = GLib.MainContext.default()
            deadline = time.monotonic() + 1.0
            while not win.thumb_cache and time.monotonic() < deadline:
                ctx.iteration(False)
                time.sleep(0.01)
            self.assertGreaterEqual(len(win.thumb_cache), 1)

            self.assertEqual([e.name for e in win.entries], ["Docs", "alpha.txt", "bundle.zip", "preview.png"])

            # Multi-selection: Click, Shift+Click, Ctrl+Click, Ctrl+A
            win.handle_item_click_selection(0)
            self.assertEqual(win.selected_paths, {root / "Docs"})
            win.handle_item_click_selection(2, shift=True)
            self.assertEqual(len(win.selected_paths), 3)
            win.handle_item_click_selection(1, ctrl=True)
            self.assertEqual(win.selected_paths, {root / "Docs", arch})

            self.assertTrue(
                win._on_key_pressed(None, Gdk.KEY_a, 0, Gdk.ModifierType.CONTROL_MASK)
            )
            self.assertEqual(len(win.selected_paths), 4)

            # Switch between Grid and List view
            win.set_view_mode("list")
            self.assertEqual(win.view_stack.get_visible_child_name(), "list")
            win.set_view_mode("grid")
            self.assertEqual(win.view_stack.get_visible_child_name(), "grid")

            # Archive right-click context menu exposes Extract Here & Extract to "bundle/"
            win.selected_paths = {arch}
            win._sync_selection_styles()
            win.open_item_context_menu(12, 12)
            menu_box = win.context_popover.get_child()
            labels = []
            child = menu_box.get_first_child()
            while child is not None:
                if isinstance(child, Gtk.Button):
                    labels.append(child.get_label())
                child = child.get_next_sibling()
            self.assertIn("Extract Here", labels)
            self.assertIn('Extract to "bundle/"', labels)
            self.assertIn("Compress to .zip", labels)
            self.assertIn("Compress to .tar.zst", labels)
            win.context_popover.popdown()

            # Ctrl+H reveals hidden files; Ctrl+L enters location bar; Escape exits location bar
            self.assertTrue(
                win._on_key_pressed(None, Gdk.KEY_h, 0, Gdk.ModifierType.CONTROL_MASK)
            )
            self.assertIn(".hiddenrc", [e.name for e in win.entries])

            self.assertTrue(
                win._on_key_pressed(None, Gdk.KEY_l, 0, Gdk.ModifierType.CONTROL_MASK)
            )
            self.assertEqual(win.path_stack.get_visible_child_name(), "entry")
            self.assertTrue(
                win._on_key_pressed(None, Gdk.KEY_Escape, 0, Gdk.ModifierType(0))
            )
            self.assertEqual(win.path_stack.get_visible_child_name(), "breadcrumbs")

            # Clean shutdown leaves 0 timers
            self.assertFalse(win.shutdown())
            self.assertTrue(win.closed)
            for timer_attr in ("search_timer", "dir_reload_timer", "toast_timer", "pulse_timer"):
                self.assertEqual(getattr(win, timer_attr), 0)

    def test_smoke_launch_and_zero_idle_process_exit(self):
        with tempfile.TemporaryDirectory() as tmp:
            proc = subprocess.Popen(
                [sys.executable, str(SOOPR_FILES_BIN), tmp, "--smoke-close-ms", "120"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            pid = proc.pid
            _out, err = proc.communicate(timeout=15)
            self.assertEqual(proc.returncode, 0, msg=err)

            # Confirm process has completely exited (0 MB idle RAM, 0 lingering daemon/worker PID)
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)

    def test_desktop_soopr_toml_soopy_catalog_and_installer_staging(self):
        # 1. Desktop entry contract
        desktop_txt = DESKTOP_FILE.read_text(encoding="utf-8")
        self.assertIn("Name=Soopr Files", desktop_txt)
        self.assertIn("Exec=soopr-files %U", desktop_txt)
        self.assertIn("MimeType=inode/directory;", desktop_txt)
        self.assertIn("Categories=System;FileManager;", desktop_txt)

        # 2. defaults/soopr.toml Super+E keybind, Dock pin, and adaptive glass rule
        cfg = tomllib.loads(SOOPR_TOML.read_text(encoding="utf-8"))
        self.assertIn("soopr-files", cfg["dock"]["pinned_apps"])
        self.assertEqual(
            [b["action"] for b in cfg["bind"] if b["mods"] == ["SUPER"] and b["key"] == "e"],
            [{"spawn": ["soopr-files"]}],
        )
        files_rules = [
            r for r in cfg["window_rule"] if re.search(r.get("match_app_id") or "(?!)", "soopr-files")
        ]
        self.assertEqual(len(files_rules), 1)
        self.assertTrue(files_rules[0]["blur"])
        self.assertNotIn("float", files_rules[0])
        self.assertNotEqual(files_rules[0].get("tier"), "popup")

        # 3. Soopy catalog status reflects bundled/available v0.1.0
        entries = store.parse_soopr_catalog(CATALOG_JSON.read_text(encoding="utf-8").replace("@VERSION@", release.VERSION))
        sf_entry = next(e for e in entries if e["id"] == "soopr-files")
        self.assertEqual(sf_entry["status"], "available")
        self.assertEqual(sf_entry["version"], release.VERSION)
        self.assertTrue(sf_entry["bundled"])

        # 4. install.sh stages soopr-files, soopr_files_core.py, and soopr-files.desktop cleanly
        subprocess.run(["bash", "-n", str(INSTALL_SH)], check=True)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rel_dir = root / "releases"
            build_dir = root / "bins"
            stage_dir = root / "stage"
            rel_dir.mkdir()
            build_dir.mkdir()
            for bname in ("sooprwm", "sooprctl", "sooprtheme"):
                release.binary(build_dir / bname)
            tar_path = rel_dir / f"soopr-v{release.VERSION}-x86_64.tar.gz"
            with tarfile.open(tar_path, "w:gz") as tf:
                for bname in ("sooprwm", "sooprctl", "sooprtheme"):
                    tf.add(build_dir / bname, arcname=f"soopr-v{release.VERSION}/{bname}")
            digest = hashlib.sha256(tar_path.read_bytes()).hexdigest()
            Path(f"{tar_path}.sha256").write_text(f"{digest}  {tar_path.name}\n", encoding="utf-8")

            env = dict(os.environ, NO_COLOR="1", SOOPR_NO_GUM="1", SOOPR_TARGET_ARCH="x86_64")
            subprocess.run(
                [
                    "bash",
                    str(INSTALL_SH),
                    "--non-interactive",
                    "--skip-deps",
                    "--prebuilt",
                    "--release-url",
                    rel_dir.as_uri(),
                    "--destdir",
                    str(stage_dir),
                    "--prefix",
                    "/usr/local",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=True,
                timeout=20,
            )
            for helper in ("xdg-desktop-portal-soopr", "soopr-record"):
                self.assertTrue(os.access(stage_dir / "usr/local/bin" / helper, os.X_OK))
            for path in ("usr/share/xdg-desktop-portal/portals/soopr.portal",
                         "usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.soopr.service",
                         "etc/xdg/xdg-desktop-portal/soopr-portals.conf"):
                self.assertEqual((stage_dir / path).read_bytes(), (HERE / Path(path).name).read_bytes())
            self.assertTrue((stage_dir / "usr/local/bin/soopr-files").is_file())
            self.assertTrue(os.access(stage_dir / "usr/local/bin/soopr-files", os.X_OK))
            self.assertTrue((stage_dir / "usr/local/bin/soopr_files_core.py").is_file())
            self.assertTrue((stage_dir / "usr/local/share/applications/soopr-files.desktop").is_file())


if __name__ == "__main__":
    unittest.main()
