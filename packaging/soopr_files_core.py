"""Pure filesystem, archive, trash, and device engine for soopr-files (GTK-independent)."""
from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime
import grp
import io
import json
import mimetypes
import os
from pathlib import Path
import pwd
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile
import urllib.parse
import urllib.request
import zipfile

ARCHIVE_SUFFIXES: tuple[tuple[str, str], ...] = (
    (".tar.zst", ".tar.zst"),
    (".tzst", ".tar.zst"),
    (".tar.gz", ".tar.gz"),
    (".tgz", ".tar.gz"),
    (".tar.xz", ".tar.xz"),
    (".txz", ".tar.xz"),
    (".tar.bz2", ".tar.bz2"),
    (".tbz2", ".tar.bz2"),
    (".tbz", ".tar.bz2"),
    (".tar", ".tar"),
    (".zip", ".zip"),
    (".7z", ".7z"),
    (".rar", ".rar"),
)

COMPOUND_SUFFIXES: tuple[str, ...] = tuple(ext for ext, _ in ARCHIVE_SUFFIXES if ext.count(".") > 1)

THUMBNAIL_EXTENSIONS: frozenset[str] = frozenset({".png", ".jpg", ".jpeg", ".webp", ".svg", ".ico"})
IMAGE_EXTENSIONS: frozenset[str] = frozenset({
    ".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp", ".svg", ".avif", ".ico", ".tif", ".tiff",
})
AUDIO_EXTENSIONS: frozenset[str] = frozenset({
    ".mp3", ".flac", ".ogg", ".opus", ".wav", ".m4a", ".aac", ".weba",
})
VIDEO_EXTENSIONS: frozenset[str] = frozenset({
    ".mp4", ".mkv", ".webm", ".mov", ".avi", ".m4v", ".ogv",
})
CODE_EXTENSIONS: frozenset[str] = frozenset({
    ".py", ".rs", ".toml", ".json", ".jsonc", ".yaml", ".yml", ".sh", ".bash", ".zsh", ".fish",
    ".c", ".h", ".cpp", ".hpp", ".js", ".ts", ".tsx", ".jsx", ".css", ".html", ".xml", ".sql",
    ".go", ".java", ".kt", ".lua", ".zig", ".ini", ".conf", ".j2",
})
DOCUMENT_EXTENSIONS: frozenset[str] = frozenset({
    ".md", ".rst", ".doc", ".docx", ".odt", ".ods", ".odp", ".xls", ".xlsx", ".ppt", ".pptx",
    ".epub", ".rtf", ".csv",
})
TEXT_EXTENSIONS: frozenset[str] = frozenset({".txt", ".log", ".desktop", ".service"})

SORT_KEYS: tuple[str, ...] = ("name", "modified", "size", "type")

VIRTUAL_FSTYPES: frozenset[str] = frozenset({
    "autofs", "binfmt_misc", "bpf", "cgroup", "cgroup2", "configfs", "debugfs", "devpts",
    "devtmpfs", "efivarfs", "fuse.gvfsd-fuse", "fuse.portal", "fusectl", "hugetlbfs",
    "mqueue", "nsfs", "overlay", "proc", "pstore", "ramfs", "rpc_pipefs", "securityfs",
    " squashfs", "squashfs", "sysfs", " tmpfs", "tmpfs", "tracefs", "zram",
})

EXCLUDED_MOUNT_PREFIXES: tuple[str, ...] = (
    "/proc", "/sys", "/dev", "/run/user", "/run/credentials", "/boot/efi", "/efi", "/snap",
)

MOUNTABLE_FILESYSTEMS = frozenset({
    "ext2", "ext3", "ext4", "ntfs", "ntfs3", "btrfs", "vfat", "exfat", "xfs", "f2fs", "udf",
})
SAFE_DEV_RE = re.compile(r"^/dev/[A-Za-z0-9._/-]+$")
WINDOWS_DRIVE_RE = re.compile(r"^[A-Za-z]:")
NATURAL_SPLIT_RE = re.compile(r"(\d+)")


class UnsafeArchiveError(ValueError):
    """Raised when an archive contains path traversal, absolute paths, or unsafe links."""


class ArchiveToolMissingError(RuntimeError):
    """Raised when an external CLI tool required for a third-party archive format is missing."""


@dataclass(frozen=True)
class PlaceItem:
    key: str
    label: str
    path: Path
    icon_key: str
    is_trash: bool = False


@dataclass(frozen=True)
class MountedDevice:
    device: str
    label: str
    fstype: str = ""
    size_bytes: int = 0
    size_label: str = ""
    mount_point: str = ""
    removable: bool = False
    can_mount: bool = False
    can_unmount: bool = False
    icon_key: str = "drive"


@dataclass
class FileEntry:
    name: str
    path: Path
    is_dir: bool
    is_symlink: bool = False
    is_broken_symlink: bool = False
    is_hidden: bool = False
    size: int = 0
    mtime: float = 0.0
    mode: int = 0
    mime_type: str = "application/octet-stream"
    kind: str = "file"
    archive_format: str | None = None
    trash_orig_path: str = ""
    trash_deleted_at: str = ""

    @property
    def type_label(self) -> str:
        ext = self.path.suffix.lstrip(".").upper()
        if self.is_dir:
            return "Folder"
        if self.is_broken_symlink:
            return "Broken Link"
        if is_shared_library(self.path):
            return "Shared Library"
        if self.is_archive:
            return f"{self.archive_format.lstrip('.').upper()} Archive"
        if self.kind == "executable" or ext == "APPIMAGE" or (self.kind == "code" and self.mode & 0o111):
            return "Executable"
        if ext in ("HTML", "HTM"):
            return "HTML Document"
        if self.kind in ("image", "audio", "video", "document", "pdf", "code", "text"):
            label = {"pdf": "Document", "code": "Source", "text": "Text"}.get(self.kind, self.kind.title())
            return f"{ext} {label}".strip()
        return self.kind.title()

    @property
    def is_archive(self) -> bool:
        return self.archive_format is not None and not self.is_dir

    @property
    def supports_thumbnail(self) -> bool:
        return (
            not self.is_dir
            and not self.is_broken_symlink
            and self.path.suffix.casefold() in THUMBNAIL_EXTENSIONS
            and 0 < self.size <= 32 * 1024 * 1024
        )


@dataclass(frozen=True)
class FileProperties:
    name: str
    path: Path
    is_dir: bool
    is_symlink: bool
    symlink_target: str
    mime_type: str
    kind: str
    size_bytes: int
    size_human: str
    item_count: int | None
    permissions_symbolic: str
    permissions_octal: str
    owner: str
    modified_timestamp: float
    modified_iso: str
    free_space_bytes: int
    total_space_bytes: int
    trash_orig_path: str = ""
    trash_deleted_at: str = ""


def human_size(num_bytes: int) -> str:
    value = float(max(0, int(num_bytes)))
    if value < 1024.0:
        return f"{int(value)} B"
    for unit in ("KiB", "MiB", "GiB", "TiB", "PiB"):
        value /= 1024.0
        if value < 10.0:
            return f"{value:.2f} {unit}".replace(".00 ", " ")
        if value < 1024.0 or unit == "PiB":
            return f"{value:.1f} {unit}".replace(".0 ", " ")
    return f"{value:.1f} PiB"


def format_mtime(timestamp: float) -> str:
    if timestamp <= 0:
        return "—"
    try:
        dt = datetime.fromtimestamp(timestamp)
    except (OSError, OverflowError, ValueError):
        return "—"
    now = datetime.now()
    if dt.date() == now.date():
        return dt.strftime("Today %H:%M")
    if dt.year == now.year:
        return dt.strftime("%b %d, %H:%M")
    return dt.strftime("%Y-%m-%d %H:%M")


def natural_sort_key(text: str) -> tuple:
    parts = NATURAL_SPLIT_RE.split(text.casefold())
    key: list[object] = []
    for idx, part in enumerate(parts):
        if idx % 2 == 1 and part.isdecimal():
            key.append(int(part))
        else:
            key.append(part)
    return tuple(key)


def detect_archive_format(path: Path | str) -> str | None:
    lower = (path.name if isinstance(path, Path) else Path(path).name).casefold()
    for suffix, canonical in ARCHIVE_SUFFIXES:
        if lower.endswith(suffix) and len(lower) > len(suffix):
            return canonical
    return None


def strip_archive_suffix(filename: str) -> str:
    lower = filename.casefold()
    for suffix, _canonical in ARCHIVE_SUFFIXES:
        if lower.endswith(suffix) and len(filename) > len(suffix):
            return filename[: -len(suffix)]
    stem = Path(filename).stem
    return stem or filename


def split_name_and_ext(filename: str) -> tuple[str, str]:
    """Split filename into `(base, ext)` preserving compound extensions like `.tar.zst`."""
    if filename.startswith(".") and "." not in filename[1:]:
        return filename, ""
    lower = filename.casefold()
    for compound in COMPOUND_SUFFIXES:
        if lower.endswith(compound) and len(filename) > len(compound):
            return filename[: -len(compound)], filename[-len(compound) :]
    p = Path(filename)
    if p.suffix and p.stem:
        return p.stem, p.suffix
    return filename, ""


def classify_file(path: Path, *, is_dir: bool, is_symlink: bool, is_broken: bool, mode: int) -> tuple[str, str, str | None]:
    """Return `(mime_type, semantic_kind, archive_format)`."""
    if is_broken:
        return "inode/symlink", "symlink", None
    if is_dir:
        return "inode/directory", "folder", None

    archive_fmt = detect_archive_format(path)
    guessed, encoding = mimetypes.guess_type(path.name, strict=False)
    ext = path.suffix.casefold()

    if archive_fmt:
        mime_map = {
            ".zip": "application/zip",
            ".tar": "application/x-tar",
            ".tar.gz": "application/gzip",
            ".tar.xz": "application/x-xz",
            ".tar.bz2": "application/x-bzip2",
            ".tar.zst": "application/zstd",
            ".7z": "application/x-7z-compressed",
            ".rar": "application/vnd.rar",
        }
        return mime_map.get(archive_fmt, guessed or "application/octet-stream"), "archive", archive_fmt

    if ext == ".pdf" or guessed == "application/pdf":
        return "application/pdf", "pdf", None
    if ext in IMAGE_EXTENSIONS or (guessed and guessed.startswith("image/")):
        return guessed or f"image/{ext.lstrip('.') or 'png'}", "image", None
    if ext in AUDIO_EXTENSIONS or (guessed and guessed.startswith("audio/")):
        return guessed or "audio/mpeg", "audio", None
    if ext in VIDEO_EXTENSIONS or (guessed and guessed.startswith("video/")):
        return guessed or "video/mp4", "video", None
    if ext in CODE_EXTENSIONS:
        return guessed or "text/plain", "code", None
    if ext in DOCUMENT_EXTENSIONS or (guessed and "officedocument" in guessed):
        return guessed or "application/octet-stream", "document", None
    if ext in TEXT_EXTENSIONS or (guessed and guessed.startswith("text/")):
        return guessed or "text/plain", "text", None
    if mode & 0o111:
        return guessed or "application/x-executable", "executable", None
    if encoding == "gzip":
        return "application/gzip", "archive", None
    if is_symlink:
        return guessed or "inode/symlink", "symlink", None
    return guessed or "application/octet-stream", "file", None


def default_trash_root(data_home: Path | None = None) -> Path:
    if data_home is not None:
        return Path(data_home) / "Trash"
    xdg_data = os.environ.get("XDG_DATA_HOME", "").strip()
    if xdg_data:
        return Path(xdg_data) / "Trash"
    return Path.home() / ".local/share/Trash"


def ensure_trash_dirs(trash_root: Path | None = None) -> tuple[Path, Path]:
    root = Path(trash_root) if trash_root is not None else default_trash_root()
    files_dir = root / "files"
    info_dir = root / "info"
    root.mkdir(parents=True, exist_ok=True)
    files_dir.mkdir(parents=True, exist_ok=True)
    info_dir.mkdir(parents=True, exist_ok=True)
    try:
        root.chmod(0o700)
    except OSError:
        pass
    return files_dir, info_dir


def is_trash_files_dir(directory: Path, trash_root: Path | None = None) -> bool:
    root = Path(trash_root) if trash_root is not None else default_trash_root()
    try:
        return directory.resolve() == (root / "files").resolve()
    except OSError:
        return directory == (root / "files")


def resolve_start_directory(
    raw_arg: str | None = None,
    *,
    home: Path | None = None,
    trash_root: Path | None = None,
) -> tuple[Path, Path | None]:
    """Resolve CLI path or URI into `(directory_to_open, optional_file_to_select)`."""
    fallback_home = Path(home) if home is not None else Path.home()
    if not raw_arg or not str(raw_arg).strip():
        return (fallback_home if fallback_home.is_dir() else Path("/")), None

    text = str(raw_arg).strip()
    if text.startswith("trash:"):
        files_dir, _ = ensure_trash_dirs(trash_root)
        return files_dir, None
    if text.startswith("file://"):
        parsed = urllib.parse.urlparse(text)
        candidate = Path(urllib.request.url2pathname(parsed.path))
    else:
        candidate = Path(text).expanduser()

    if not candidate.is_absolute():
        try:
            candidate = (Path.cwd() / candidate).resolve()
        except OSError:
            candidate = fallback_home / candidate

    if candidate.is_dir():
        return candidate, None
    if candidate.exists() or candidate.is_symlink():
        parent = candidate.parent
        if parent.is_dir():
            return parent, candidate
    if fallback_home.is_dir():
        return fallback_home, None
    return Path("/"), None


def _parse_user_dirs_config(user_dirs_file: Path, home: Path) -> dict[str, Path]:
    resolved: dict[str, Path] = {}
    try:
        raw = user_dirs_file.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return resolved

    for line in raw.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#") or "=" not in stripped:
            continue
        key, val = stripped.split("=", 1)
        key = key.strip()
        val = val.strip()
        if len(val) >= 2 and val[0] == val[-1] and val[0] in ('"', "'"):
            val = val[1:-1]
        if not key.startswith("XDG_") or not key.endswith("_DIR") or not val:
            continue
        expanded = val.replace("$HOME", str(home)).replace("${HOME}", str(home))
        p = Path(expanded)
        if p.is_absolute():
            resolved[key] = p
    return resolved


def list_xdg_places(
    *,
    home: Path | None = None,
    config_home: Path | None = None,
    data_home: Path | None = None,
) -> list[PlaceItem]:
    """Return standard XDG sidebar places (Home, Desktop, Documents, Downloads, Pictures, Music, Videos, Trash)."""
    home_dir = Path(home) if home is not None else Path.home()
    cfg_dir = (
        Path(config_home)
        if config_home is not None
        else Path(os.environ.get("XDG_CONFIG_HOME") or (home_dir / ".config"))
    )
    trash_files = default_trash_root(data_home) / "files"
    xdg_map = _parse_user_dirs_config(cfg_dir / "user-dirs.dirs", home_dir)

    specs = (
        ("home", "Home", home_dir, "home", False),
        ("desktop", "Desktop", xdg_map.get("XDG_DESKTOP_DIR", home_dir / "Desktop"), "desktop", False),
        ("documents", "Documents", xdg_map.get("XDG_DOCUMENTS_DIR", home_dir / "Documents"), "documents", False),
        ("downloads", "Downloads", xdg_map.get("XDG_DOWNLOAD_DIR", home_dir / "Downloads"), "downloads", False),
        ("pictures", "Pictures", xdg_map.get("XDG_PICTURES_DIR", home_dir / "Pictures"), "pictures", False),
        ("music", "Music", xdg_map.get("XDG_MUSIC_DIR", home_dir / "Music"), "music", False),
        ("videos", "Videos", xdg_map.get("XDG_VIDEOS_DIR", home_dir / "Videos"), "videos", False),
        ("trash", "Trash", trash_files, "trash", True),
    )
    return [
        PlaceItem(key=k, label=label, path=p, icon_key=icon, is_trash=is_trash)
        for k, label, p, icon, is_trash in specs
    ]


class NavigationHistory:
    """Back / Forward / Up directory navigation stack."""

    def __init__(self, initial: Path | None = None, *, max_depth: int = 128):
        start = Path(initial) if initial is not None else Path.home()
        self.current: Path = start
        self.back_stack: list[Path] = []
        self.forward_stack: list[Path] = []
        self.max_depth = max(8, int(max_depth))

    @property
    def can_go_back(self) -> bool:
        return bool(self.back_stack)

    @property
    def can_go_forward(self) -> bool:
        return bool(self.forward_stack)

    @property
    def can_go_up(self) -> bool:
        return self.current != self.current.parent

    def navigate_to(self, target: Path) -> Path:
        dest = Path(target)
        if dest == self.current:
            return self.current
        self.back_stack.append(self.current)
        if len(self.back_stack) > self.max_depth:
            del self.back_stack[: len(self.back_stack) - self.max_depth]
        self.forward_stack.clear()
        self.current = dest
        return self.current

    def go_back(self) -> Path | None:
        if not self.back_stack:
            return None
        self.forward_stack.append(self.current)
        self.current = self.back_stack.pop()
        return self.current

    def go_forward(self) -> Path | None:
        if not self.forward_stack:
            return None
        self.back_stack.append(self.current)
        self.current = self.forward_stack.pop()
        return self.current

    def go_up(self) -> Path | None:
        parent = self.current.parent
        if parent == self.current:
            return None
        return self.navigate_to(parent)


def _read_trashinfo(info_file: Path) -> tuple[str, str]:
    try:
        raw = info_file.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return "", ""
    orig_path = ""
    deleted_at = ""
    in_section = False
    for line in raw.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        if stripped.startswith("["):
            in_section = stripped == "[Trash Info]"
            continue
        if in_section and "=" in stripped:
            key, val = stripped.split("=", 1)
            key = key.strip()
            val = val.strip()
            if key == "Path" and not orig_path:
                orig_path = urllib.parse.unquote(val)
            elif key == "DeletionDate" and not deleted_at:
                deleted_at = val.replace("T", " ")
    return orig_path, deleted_at


def sort_entries(
    entries: list[FileEntry],
    *,
    sort_by: str = "name",
    ascending: bool = True,
    directories_first: bool = True,
) -> list[FileEntry]:
    key_name = sort_by if sort_by in SORT_KEYS else "name"

    def item_key(entry: FileEntry):
        nat = natural_sort_key(entry.name)
        if key_name == "modified":
            return (entry.mtime, nat)
        if key_name == "size":
            return (entry.size, nat)
        if key_name == "type":
            return (entry.type_label.casefold(), nat)
        return nat

    if not directories_first:
        return sorted(entries, key=item_key, reverse=not ascending)

    dirs = [e for e in entries if e.is_dir]
    files = [e for e in entries if not e.is_dir]
    dirs.sort(key=item_key, reverse=not ascending)
    files.sort(key=item_key, reverse=not ascending)
    return dirs + files


def list_directory(
    directory: Path,
    *,
    show_hidden: bool = False,
    search_query: str = "",
    sort_by: str = "name",
    ascending: bool = True,
    directories_first: bool = True,
    trash_root: Path | None = None,
) -> tuple[list[FileEntry], int]:
    """Scan `directory`, returning `(filtered_sorted_entries, hidden_omitted_count)`."""
    target = Path(directory)
    in_trash = is_trash_files_dir(target, trash_root=trash_root)
    if in_trash and not target.exists():
        ensure_trash_dirs(trash_root)

    info_dir = target.parent / "info" if in_trash else None
    tokens = [tok for tok in search_query.strip().casefold().split() if tok]

    entries: list[FileEntry] = []
    hidden_omitted = 0

    with os.scandir(target) as it:
        for dentry in it:
            name = dentry.name
            is_hidden = name.startswith(".")
            if is_hidden and not show_hidden:
                hidden_omitted += 1
                continue
            if tokens:
                lower_name = name.casefold()
                if not all(tok in lower_name for tok in tokens):
                    continue

            entry_path = target / name
            try:
                lstat_res = dentry.stat(follow_symlinks=False)
            except OSError:
                continue

            is_symlink = stat.S_ISLNK(lstat_res.st_mode)
            is_broken = False
            stat_res = lstat_res
            if is_symlink:
                try:
                    stat_res = dentry.stat(follow_symlinks=True)
                except OSError:
                    is_broken = True

            is_dir = not is_broken and stat.S_ISDIR(stat_res.st_mode)
            size = 0 if (is_dir or is_broken) else int(stat_res.st_size)
            mtime = float(stat_res.st_mtime)
            mode = int(stat_res.st_mode)
            mime_type, kind, archive_fmt = classify_file(
                entry_path,
                is_dir=is_dir,
                is_symlink=is_symlink,
                is_broken=is_broken,
                mode=mode,
            )
            orig_path = ""
            deleted_at = ""
            if info_dir is not None:
                orig_path, deleted_at = _read_trashinfo(info_dir / f"{name}.trashinfo")

            entries.append(
                FileEntry(
                    name=name,
                    path=entry_path,
                    is_dir=is_dir,
                    is_symlink=is_symlink,
                    is_broken_symlink=is_broken,
                    is_hidden=is_hidden,
                    size=size,
                    mtime=mtime,
                    mode=mode,
                    mime_type=mime_type,
                    kind=kind,
                    archive_format=archive_fmt,
                    trash_orig_path=orig_path,
                    trash_deleted_at=deleted_at,
                )
            )

    return (
        sort_entries(
            entries,
            sort_by=sort_by,
            ascending=ascending,
            directories_first=directories_first,
        ),
        hidden_omitted,
    )


def filesystem_usage(path: Path) -> tuple[int, int, int]:
    """Return `(total_bytes, used_bytes, free_bytes)` for `path` without raising on missing leaf."""
    probe = Path(path)
    while not probe.exists() and probe != probe.parent:
        probe = probe.parent
    try:
        usage = shutil.disk_usage(probe)
        return int(usage.total), int(usage.used), int(usage.free)
    except OSError:
        return 0, 0, 0


def validate_single_name(name: str) -> str:
    if not isinstance(name, str):
        raise ValueError("Item name must be a string.")
    cleaned = name.strip()
    if not cleaned:
        raise ValueError("Name cannot be empty.")
    if cleaned in (".", ".."):
        raise ValueError(f"Reserved directory name is not allowed: {cleaned!r}")
    if "/" in cleaned or "\0" in cleaned:
        raise ValueError("Name must not contain '/' or NUL characters.")
    if len(cleaned.encode("utf-8")) > 255:
        raise ValueError("Name exceeds the 255-byte filesystem limit.")
    return cleaned


def deduplicate_path(target: Path, *, copy_style: bool = False) -> Path:
    """Return a non-conflicting sibling path (`name (2).ext` or `name (copy).ext`)."""
    if not target.exists() and not target.is_symlink():
        return target
    parent = target.parent
    base, ext = split_name_and_ext(target.name)
    if copy_style:
        first = parent / f"{base} (copy){ext}"
        if not first.exists() and not first.is_symlink():
            return first
        idx = 2
        while True:
            cand = parent / f"{base} (copy {idx}){ext}"
            if not cand.exists() and not cand.is_symlink():
                return cand
            idx += 1
    idx = 2
    while True:
        cand = parent / f"{base} ({idx}){ext}"
        if not cand.exists() and not cand.is_symlink():
            return cand
        idx += 1


def create_folder(parent: Path, name: str) -> Path:
    valid = validate_single_name(name)
    target = Path(parent) / valid
    if target.exists() or target.is_symlink():
        raise FileExistsError(f"'{valid}' already exists.")
    target.mkdir(parents=False, exist_ok=False)
    return target


def create_empty_file(parent: Path, name: str) -> Path:
    valid = validate_single_name(name)
    target = Path(parent) / valid
    if target.exists() or target.is_symlink():
        raise FileExistsError(f"'{valid}' already exists.")
    with target.open("xb"):
        pass
    return target


def rename_item(src: Path, new_name: str) -> Path:
    source = Path(src)
    if not source.exists() and not source.is_symlink():
        raise FileNotFoundError(f"Source does not exist: {source}")
    valid = validate_single_name(new_name)
    dest = source.parent / valid
    if dest == source:
        return source
    if dest.exists() or dest.is_symlink():
        raise FileExistsError(f"'{valid}' already exists in this folder.")
    source.rename(dest)
    return dest


def _remove_single_path(target: Path) -> None:
    if target.is_symlink() or not target.is_dir():
        target.unlink(missing_ok=True)
    else:
        shutil.rmtree(target)


def _copy_any(src: Path, dst: Path) -> None:
    if src.is_symlink():
        link_target = os.readlink(src)
        os.symlink(link_target, dst)
    elif src.is_dir():
        shutil.copytree(src, dst, symlinks=True)
    else:
        shutil.copy2(src, dst, follow_symlinks=False)


def duplicate_item(src: Path) -> Path:
    source = Path(src)
    if not source.exists() and not source.is_symlink():
        raise FileNotFoundError(f"Source does not exist: {source}")
    dest = deduplicate_path(source, copy_style=True)
    _copy_any(source, dest)
    return dest


def find_paste_conflicts(sources: list[Path], dest_dir: Path, *, mode: str = "copy") -> list[Path]:
    target_dir = Path(dest_dir)
    conflicts: list[Path] = []
    for raw_src in sources:
        src = Path(raw_src)
        cand = target_dir / src.name
        if cand == src:
            # Same-folder copy auto-duplicates; same-folder cut is a no-op.
            continue
        if cand.exists() or cand.is_symlink():
            conflicts.append(cand)
    return conflicts


def _guard_not_self_or_descendant(src: Path, dest_dir: Path) -> None:
    if src.is_dir() and not src.is_symlink():
        src_res = src.resolve()
        dst_res = dest_dir.resolve()
        if dst_res == src_res or src_res in dst_res.parents:
            raise ValueError(f"Cannot copy or move '{src.name}' into itself.")


def paste_items(
    sources: list[Path],
    dest_dir: Path,
    *,
    mode: str = "copy",
    conflict_policy: str = "rename",
    progress_cb=None,
) -> list[Path]:
    """Copy or move (`mode='copy'|'cut'`) `sources` into `dest_dir` with conflict handling."""
    if mode not in ("copy", "cut"):
        raise ValueError(f"Unsupported paste mode: {mode!r}")
    if conflict_policy not in ("rename", "overwrite", "skip"):
        raise ValueError(f"Unsupported conflict policy: {conflict_policy!r}")

    target_dir = Path(dest_dir)
    if not target_dir.is_dir():
        raise NotADirectoryError(f"Destination is not a directory: {target_dir}")

    created: list[Path] = []
    total = len(sources)
    for idx, raw_src in enumerate(sources, start=1):
        src = Path(raw_src)
        if not src.exists() and not src.is_symlink():
            raise FileNotFoundError(f"Source no longer exists: {src}")
        _guard_not_self_or_descendant(src, target_dir)

        if progress_cb:
            progress_cb(idx, total, src.name)

        dest = target_dir / src.name
        if dest == src:
            if mode == "copy":
                dest = deduplicate_path(dest, copy_style=True)
                _copy_any(src, dest)
                created.append(dest)
            else:
                created.append(src)
            continue

        if dest.exists() or dest.is_symlink():
            if conflict_policy == "skip":
                continue
            if conflict_policy == "rename":
                dest = deduplicate_path(dest, copy_style=False)
            elif conflict_policy == "overwrite":
                _guard_not_self_or_descendant(src, dest)
                _remove_single_path(dest)

        if mode == "copy":
            _copy_any(src, dest)
        else:
            shutil.move(str(src), str(dest))
        created.append(dest)

    return created


def _claim_trash_slot(name: str, files_dir: Path, info_dir: Path, orig_path: Path) -> tuple[Path, Path]:
    base, ext = split_name_and_ext(name)
    escaped_path = urllib.parse.quote(os.path.abspath(orig_path), safe="/")
    stamp = datetime.now().strftime("%Y-%m-%dT%H:%M:%S")
    payload = f"[Trash Info]\nPath={escaped_path}\nDeletionDate={stamp}\n".encode("utf-8")

    attempt = 1
    while True:
        candidate_name = name if attempt == 1 else f"{base}.{attempt}{ext}"
        info_path = info_dir / f"{candidate_name}.trashinfo"
        file_path = files_dir / candidate_name
        if file_path.exists() or file_path.is_symlink():
            attempt += 1
            continue
        try:
            fd = os.open(info_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        except FileExistsError:
            attempt += 1
            continue
        try:
            os.write(fd, payload)
        finally:
            os.close(fd)
        return file_path, info_path


def move_to_trash(paths: list[Path], *, trash_root: Path | None = None) -> list[Path]:
    """Move items to FreeDesktop.org XDG Trash (`files/` + `info/*.trashinfo`)."""
    files_dir, info_dir = ensure_trash_dirs(trash_root)
    trashed: list[Path] = []
    for raw in paths:
        src = Path(raw)
        if not src.exists() and not src.is_symlink():
            raise FileNotFoundError(f"Item not found: {src}")
        if is_trash_files_dir(src.parent, trash_root=trash_root):
            raise ValueError(f"'{src.name}' is already in Trash.")
        dest_file, info_file = _claim_trash_slot(src.name, files_dir, info_dir, src)
        try:
            shutil.move(str(src), str(dest_file))
        except Exception:
            info_file.unlink(missing_ok=True)
            raise
        trashed.append(dest_file)
    return trashed


def restore_from_trash(trashed_paths: list[Path], *, trash_root: Path | None = None) -> list[Path]:
    """Restore items from FreeDesktop Trash back to their original path (deduplicating on collision)."""
    files_dir, info_dir = ensure_trash_dirs(trash_root)
    restored: list[Path] = []
    for raw in trashed_paths:
        src = Path(raw)
        if not src.exists() and not src.is_symlink():
            raise FileNotFoundError(f"Trashed item not found: {src}")
        info_file = info_dir / f"{src.name}.trashinfo"
        orig_str, _deleted = _read_trashinfo(info_file)
        if orig_str and os.path.isabs(orig_str):
            target = Path(orig_str)
        else:
            target = Path.home() / src.name
        target.parent.mkdir(parents=True, exist_ok=True)
        dest = deduplicate_path(target, copy_style=False)
        shutil.move(str(src), str(dest))
        info_file.unlink(missing_ok=True)
        restored.append(dest)
    return restored


def empty_trash(*, trash_root: Path | None = None) -> int:
    """Permanently remove all trashed files and `.trashinfo` records."""
    files_dir, info_dir = ensure_trash_dirs(trash_root)
    removed = 0
    for item in list(files_dir.iterdir()):
        _remove_single_path(item)
        removed += 1
    for meta in list(info_dir.iterdir()):
        if meta.name.endswith(".trashinfo") or meta.is_file() or meta.is_symlink():
            _remove_single_path(meta)
    return removed


def delete_permanently(paths: list[Path], *, trash_root: Path | None = None) -> int:
    """Permanently delete files/directories (also cleaning `.trashinfo` if deleting inside Trash)."""
    count = 0
    for raw in paths:
        target = Path(raw)
        if not target.exists() and not target.is_symlink():
            continue
        in_trash = is_trash_files_dir(target.parent, trash_root=trash_root)
        _remove_single_path(target)
        if in_trash:
            info_file = target.parent.parent / "info" / f"{target.name}.trashinfo"
            info_file.unlink(missing_ok=True)
        count += 1
    return count


def _owner_label(uid: int, gid: int) -> str:
    try:
        user = pwd.getpwuid(uid).pw_name
    except KeyError:
        user = str(uid)
    try:
        group = grp.getgrgid(gid).gr_name
    except KeyError:
        group = str(gid)
    return f"{user}:{group}"


def compute_properties(path: Path, *, trash_root: Path | None = None) -> FileProperties:
    target = Path(path)
    if not target.exists() and not target.is_symlink():
        raise FileNotFoundError(f"Path does not exist: {target}")

    lstat_res = target.lstat()
    is_symlink = stat.S_ISLNK(lstat_res.st_mode)
    symlink_target = ""
    is_broken = False
    stat_res = lstat_res
    if is_symlink:
        try:
            symlink_target = os.readlink(target)
        except OSError:
            symlink_target = ""
        try:
            stat_res = target.stat()
        except OSError:
            is_broken = True

    is_dir = not is_broken and stat.S_ISDIR(stat_res.st_mode)
    mime_type, kind, _arch = classify_file(
        target,
        is_dir=is_dir,
        is_symlink=is_symlink,
        is_broken=is_broken,
        mode=int(stat_res.st_mode),
    )

    size_bytes = 0
    item_count: int | None = None
    if is_dir and not is_symlink:
        total_bytes = 0
        count = 0
        for root, dirs, files in os.walk(target, followlinks=False):
            count += len(dirs) + len(files)
            root_path = Path(root)
            for fname in files:
                fpath = root_path / fname
                try:
                    fst = fpath.lstat()
                    if not stat.S_ISLNK(fst.st_mode):
                        total_bytes += int(fst.st_size)
                except OSError:
                    continue
        size_bytes = total_bytes
        item_count = count
    elif not is_broken:
        size_bytes = int(stat_res.st_size)

    perms_sym = stat.filemode(lstat_res.st_mode)
    perms_oct = f"{stat.S_IMODE(lstat_res.st_mode):04o}"
    mtime = float(stat_res.st_mtime)
    try:
        modified_iso = datetime.fromtimestamp(mtime).strftime("%Y-%m-%d %H:%M:%S")
    except (OSError, OverflowError, ValueError):
        modified_iso = "—"

    total_fs, _used_fs, free_fs = filesystem_usage(target)
    orig_path = ""
    deleted_at = ""
    if is_trash_files_dir(target.parent, trash_root=trash_root):
        orig_path, deleted_at = _read_trashinfo(target.parent.parent / "info" / f"{target.name}.trashinfo")

    return FileProperties(
        name=target.name or str(target),
        path=target,
        is_dir=is_dir,
        is_symlink=is_symlink,
        symlink_target=symlink_target,
        mime_type=mime_type,
        kind=kind,
        size_bytes=size_bytes,
        size_human=f"{human_size(size_bytes)} ({size_bytes:,} B)",
        item_count=item_count,
        permissions_symbolic=perms_sym,
        permissions_octal=perms_oct,
        owner=_owner_label(int(lstat_res.st_uid), int(lstat_res.st_gid)),
        modified_timestamp=mtime,
        modified_iso=modified_iso,
        free_space_bytes=free_fs,
        total_space_bytes=total_fs,
        trash_orig_path=orig_path,
        trash_deleted_at=deleted_at,
    )


def is_shared_library(path: Path) -> bool:
    return bool(re.search(r"\.so(?:\.\d+)*$", path.name, re.I))


def executable_candidate(path: Path) -> bool:
    """Probe only on activation/context click, never open special files or scan every file."""
    if not path.is_file() or is_shared_library(path):
        return False
    if path.suffix.lower() == ".appimage":
        return True
    try:
        with path.open("rb") as stream:
            magic = stream.read(4)
        if magic.startswith((b"\x7fELF", b"#!")):
            return True
    except OSError:
        pass
    # FAT/NTFS can give ordinary documents the executable bit as well.
    return os.access(path, os.X_OK) and (
        path.suffix.lower() in (".bin", ".run", ".sh", ".bash", ".zsh", ".fish", ".py")
        or not mimetypes.guess_type(path.name)[0]
    )


def make_executable(path: Path) -> None:
    if not executable_candidate(path):
        raise ValueError("Select a binary or a script with a shebang.")
    path.chmod(path.stat().st_mode | stat.S_IXUSR)


def executable_argv(path: Path) -> list[str]:
    argv = [str(path)]
    helper = path.with_name("chrome-sandbox")
    if path != helper and helper.is_file():
        info = helper.stat()
        if info.st_uid != 0 or stat.S_IMODE(info.st_mode) != 0o4755:
            argv.append("--no-sandbox")
    return argv


def open_with_default_app(path: Path, *, which_fn=shutil.which, popen_fn=None) -> list[str]:
    target = Path(path).absolute()
    popen_fn = popen_fn or subprocess.Popen
    if not target.exists():
        raise FileNotFoundError(f"File not found: {target}")
    if executable_candidate(target):
        if not os.access(target, os.X_OK):
            raise PermissionError(f"{target.name} is not executable. Right-click and choose Make Executable.")
        argv = executable_argv(target)
        popen_fn(argv, cwd=str(target.parent), start_new_session=True)
        return argv
    if which_fn("gio"):
        argv = ["gio", "open", str(target)]
    elif which_fn("xdg-open"):
        argv = ["xdg-open", str(target)]
    else:
        raise RuntimeError("Neither 'gio' nor 'xdg-open' is available to open files.")
    popen_fn(
        argv,
        cwd=str(target if target.is_dir() else target.parent),
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return argv


def open_terminal_here(
    directory: Path,
    *,
    terminal_argv: list[str] | None = None,
    which_fn=shutil.which,
    popen_fn=subprocess.Popen,
) -> list[str]:
    target_dir = Path(directory)
    if not target_dir.is_dir():
        raise NotADirectoryError(f"Directory does not exist: {target_dir}")

    base = list(terminal_argv) if terminal_argv else ["kitty"]
    prog_name = Path(base[0]).name
    if not which_fn(base[0]) and prog_name != "kitty" and which_fn("kitty"):
        base = ["kitty"]
        prog_name = "kitty"

    if prog_name == "kitty":
        argv = [*base, "--directory", str(target_dir)]
    else:
        argv = base

    popen_fn(
        argv,
        cwd=str(target_dir),
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return argv


# ------------------------------------------------------------------------------
# Built-in Archive Extraction & Compression (Strict ZipSlip & TarSlip Protection)
# ------------------------------------------------------------------------------
def validate_archive_member_path(member_name: str, dest_dir: Path) -> Path | None:
    """Validate an archive entry path against ZipSlip/TarSlip traversal and symlink escapes.

    Returns the resolved destination `Path` inside `dest_dir`, or `None` for a harmless `.` root entry.
    Raises `UnsafeArchiveError` on any absolute path, drive prefix, NUL byte, `..` segment, or symlink escape.
    """
    if not isinstance(member_name, str) or "\0" in member_name:
        raise UnsafeArchiveError(f"Rejected malformed archive member name: {member_name!r}")

    normalized = member_name.replace("\\", "/")
    if normalized.startswith("/") or WINDOWS_DRIVE_RE.match(normalized):
        raise UnsafeArchiveError(f"Rejected absolute archive path: {member_name!r}")

    # Strip harmless leading './' segments while keeping any '../' intact for detection.
    while normalized.startswith("./"):
        normalized = normalized[2:]
    stripped = normalized.rstrip("/")
    if stripped in ("", "."):
        if ".." in normalized:
            raise UnsafeArchiveError(f"Rejected parent traversal in archive: {member_name!r}")
        return None

    parts = [p for p in stripped.split("/") if p]
    if not parts or any(part in ("..", ".") for part in parts):
        raise UnsafeArchiveError(f"Rejected path traversal in archive member: {member_name!r}")

    dest_resolved = dest_dir.resolve()
    cursor = dest_resolved
    for part in parts:
        cursor = cursor / part
        if cursor.is_symlink():
            raise UnsafeArchiveError(f"Rejected symlink traversal target in archive: {member_name!r}")

    resolved_target = cursor.resolve()
    if resolved_target != dest_resolved and dest_resolved not in resolved_target.parents:
        raise UnsafeArchiveError(f"Archive member escapes destination directory: {member_name!r}")
    return resolved_target


def _extract_zip_into(archive_path: Path, stage_dir: Path, progress_cb=None) -> int:
    with zipfile.ZipFile(archive_path, "r") as zf:
        infos = zf.infolist()
        planned: list[tuple[zipfile.ZipInfo, Path, bool]] = []
        for zi in infos:
            unix_mode = (zi.external_attr >> 16) & 0xFFFF
            if stat.S_ISLNK(unix_mode):
                raise UnsafeArchiveError(f"Rejected symbolic link inside zip archive: {zi.filename!r}")
            target = validate_archive_member_path(zi.filename, stage_dir)
            if target is None:
                continue
            planned.append((zi, target, zi.is_dir()))

        total = max(1, len(planned))
        extracted = 0
        for idx, (zi, target, is_dir) in enumerate(planned, start=1):
            # Re-validate live path in case a rogue nested component collided.
            checked = validate_archive_member_path(zi.filename, stage_dir)
            if checked is None:
                continue
            if progress_cb:
                progress_cb(idx, total, Path(zi.filename.rstrip("/")).name or zi.filename)
            if is_dir:
                checked.mkdir(parents=True, exist_ok=True)
            else:
                checked.parent.mkdir(parents=True, exist_ok=True)
                with zf.open(zi, "r") as src, checked.open("wb") as out:
                    shutil.copyfileobj(src, out, length=65536)
                unix_mode = (zi.external_attr >> 16) & 0o777
                checked.chmod(0o755 if (unix_mode & 0o111) else 0o644)
                extracted += 1
    return extracted


def _validate_tar_member(member: tarfile.TarInfo, stage_dir: Path) -> Path | None:
    if member.issym() or member.islnk() or member.isdev() or member.isfifo():
        raise UnsafeArchiveError(f"Rejected special or link member in tar archive: {member.name!r}")
    return validate_archive_member_path(member.name, stage_dir)


def _extract_tar_object(tf: tarfile.TarFile, stage_dir: Path, progress_cb=None) -> int:
    members = tf.getmembers()
    planned: list[tuple[tarfile.TarInfo, Path]] = []
    for member in members:
        target = _validate_tar_member(member, stage_dir)
        if target is not None:
            planned.append((member, target))

    total = max(1, len(planned))
    extracted = 0
    for idx, (member, _target) in enumerate(planned, start=1):
        checked = _validate_tar_member(member, stage_dir)
        if checked is None:
            continue
        if progress_cb:
            progress_cb(idx, total, Path(member.name.rstrip("/")).name or member.name)
        if member.isdir():
            checked.mkdir(parents=True, exist_ok=True)
        elif member.isfile():
            checked.parent.mkdir(parents=True, exist_ok=True)
            src = tf.extractfile(member)
            if src is None:
                continue
            with src, checked.open("wb") as out:
                shutil.copyfileobj(src, out, length=65536)
            checked.chmod(0o755 if (member.mode & 0o111) else 0o644)
            extracted += 1
    return extracted


def _extract_tar_zst_into(archive_path: Path, stage_dir: Path, *, which_fn=shutil.which, progress_cb=None) -> int:
    zstd_bin = which_fn("zstd")
    if not zstd_bin:
        raise ArchiveToolMissingError("zstd is not installed. Install 'zstd' to extract .tar.zst archives.")

    with tempfile.NamedTemporaryFile(prefix=".soopr-unzst-", suffix=".tar", dir=stage_dir.parent, delete=False) as tmp_tar:
        tmp_tar_path = Path(tmp_tar.name)

    try:
        with tmp_tar_path.open("wb") as out_fh:
            proc = subprocess.run(
                [zstd_bin, "-dc", "-f", "--", str(archive_path)],
                stdin=subprocess.DEVNULL,
                stdout=out_fh,
                stderr=subprocess.PIPE,
                check=False,
                timeout=300,
            )
        if proc.returncode != 0:
            err = proc.stderr.decode("utf-8", errors="replace").strip()
            raise RuntimeError(err or "zstd decompression failed.")
        with tarfile.open(tmp_tar_path, mode="r:") as tf:
            return _extract_tar_object(tf, stage_dir, progress_cb=progress_cb)
    finally:
        tmp_tar_path.unlink(missing_ok=True)


def _find_7z_tool(which_fn=shutil.which) -> str | None:
    for cand in ("7z", "7zz", "7za"):
        found = which_fn(cand)
        if found:
            return found
    return None


def _extract_7z_into(archive_path: Path, stage_dir: Path, *, which_fn=shutil.which, progress_cb=None) -> int:
    tool = _find_7z_tool(which_fn)
    if not tool:
        raise ArchiveToolMissingError(
            "7-Zip ('7z') is not installed. Open Soopy and install '7zip' to extract .7z archives."
        )

    proc = subprocess.run(
        [tool, "l", "-slt", "-ba", "--", str(archive_path)],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        errors="replace",
        check=False,
        timeout=60,
    )
    if proc.returncode != 0:
        raise RuntimeError(proc.stderr.strip() or proc.stdout.strip() or "Failed to inspect .7z archive.")

    member_count = 0
    for line in proc.stdout.splitlines():
        if line.startswith("Path = "):
            rel = line[len("Path = ") :]
            validate_archive_member_path(rel, stage_dir)
            member_count += 1
        elif line.startswith("Symbolic Link = ") and line[len("Symbolic Link = ") :].strip():
            raise UnsafeArchiveError("Rejected symbolic link inside .7z archive.")

    if progress_cb:
        progress_cb(1, 2, archive_path.name)

    ext_proc = subprocess.run(
        [tool, "x", "-y", "-bd", f"-o{stage_dir}", "--", str(archive_path)],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        errors="replace",
        check=False,
        timeout=300,
    )
    if ext_proc.returncode != 0:
        raise RuntimeError(ext_proc.stderr.strip() or ext_proc.stdout.strip() or "7z extraction failed.")

    _verify_no_symlinks_or_escapes(stage_dir)
    if progress_cb:
        progress_cb(2, 2, archive_path.name)
    return max(1, member_count)


def _extract_rar_into(archive_path: Path, stage_dir: Path, *, which_fn=shutil.which, progress_cb=None) -> int:
    unrar = which_fn("unrar")
    seven_z = _find_7z_tool(which_fn)
    if not unrar and not seven_z:
        raise ArchiveToolMissingError(
            "Neither 'unrar' nor '7z' is installed. Open Soopy and install 'unrar' or '7zip' to extract .rar archives."
        )
    if not unrar and seven_z:
        return _extract_7z_into(archive_path, stage_dir, which_fn=which_fn, progress_cb=progress_cb)

    assert unrar is not None
    list_proc = subprocess.run(
        [unrar, "lb", "--", str(archive_path)],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        errors="replace",
        check=False,
        timeout=60,
    )
    if list_proc.returncode != 0:
        raise RuntimeError(list_proc.stderr.strip() or "Failed to list .rar archive contents.")

    names = [ln.strip() for ln in list_proc.stdout.splitlines() if ln.strip()]
    for name in names:
        validate_archive_member_path(name, stage_dir)

    if progress_cb:
        progress_cb(1, 2, archive_path.name)

    ext_proc = subprocess.run(
        [unrar, "x", "-o+", "-y", "--", str(archive_path), f"{stage_dir}/"],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        errors="replace",
        check=False,
        timeout=300,
    )
    if ext_proc.returncode != 0:
        raise RuntimeError(ext_proc.stderr.strip() or "unrar extraction failed.")

    _verify_no_symlinks_or_escapes(stage_dir)
    if progress_cb:
        progress_cb(2, 2, archive_path.name)
    return max(1, len(names))


def _verify_no_symlinks_or_escapes(stage_dir: Path) -> None:
    stage_resolved = stage_dir.resolve()
    for root, dirs, files in os.walk(stage_dir, followlinks=False):
        root_p = Path(root)
        for name in [*dirs, *files]:
            item = root_p / name
            if item.is_symlink():
                raise UnsafeArchiveError(f"Rejected symbolic link extracted from archive: {name!r}")
            res = item.resolve()
            if res != stage_resolved and stage_resolved not in res.parents:
                raise UnsafeArchiveError(f"Archive member escaped staging directory: {name!r}")


def extract_archive(
    archive_path: Path,
    dest_dir: Path,
    *,
    into_subfolder: bool = False,
    which_fn=shutil.which,
    progress_cb=None,
) -> Path:
    """Safely extract an archive into `dest_dir` (`into_subfolder=False`) or a dedicated folder (`True`).

    Uses atomic same-filesystem staging and strict ZipSlip/TarSlip member validation so malicious
    archives leave zero partial files in `dest_dir`.
    """
    src = Path(archive_path)
    target_parent = Path(dest_dir)
    if not src.is_file():
        raise FileNotFoundError(f"Archive file not found: {src}")
    if not target_parent.is_dir():
        raise NotADirectoryError(f"Destination directory not found: {target_parent}")

    fmt = detect_archive_format(src)
    if fmt is None:
        raise ValueError(f"Unsupported archive format: {src.name}")

    stage_root = Path(tempfile.mkdtemp(prefix=".soopr-extract-", dir=target_parent))
    try:
        if fmt == ".zip":
            _extract_zip_into(src, stage_root, progress_cb=progress_cb)
        elif fmt == ".tar.zst":
            _extract_tar_zst_into(src, stage_root, which_fn=which_fn, progress_cb=progress_cb)
        elif fmt in (".tar", ".tar.gz", ".tar.xz", ".tar.bz2"):
            with tarfile.open(src, mode="r:*") as tf:
                _extract_tar_object(tf, stage_root, progress_cb=progress_cb)
        elif fmt == ".7z":
            _extract_7z_into(src, stage_root, which_fn=which_fn, progress_cb=progress_cb)
        elif fmt == ".rar":
            _extract_rar_into(src, stage_root, which_fn=which_fn, progress_cb=progress_cb)
        else:
            raise ValueError(f"Unsupported archive format: {fmt}")

        _verify_no_symlinks_or_escapes(stage_root)

        if into_subfolder:
            folder_base = validate_single_name(strip_archive_suffix(src.name))
            final_folder = deduplicate_path(target_parent / folder_base, copy_style=False)
            stage_root.chmod(0o755)
            os.replace(stage_root, final_folder)
            return final_folder

        # Extract Here: move staged top-level items into target_parent, deduplicating collisions safely.
        for child in sorted(stage_root.iterdir(), key=lambda p: p.name):
            dest_item = deduplicate_path(target_parent / child.name, copy_style=False)
            shutil.move(str(child), str(dest_item))
        return target_parent
    finally:
        if stage_root.exists():
            shutil.rmtree(stage_root, ignore_errors=True)


def _iter_compression_records(sources: list[Path]) -> list[tuple[Path, str, bool]]:
    if not sources:
        raise ValueError("Select at least one file or folder to compress.")
    records: list[tuple[Path, str, bool]] = []
    seen_top: set[str] = set()
    for raw in sources:
        src = Path(raw)
        if not src.exists() and not src.is_symlink():
            raise FileNotFoundError(f"Source item not found: {src}")
        top_name = src.name
        if top_name in seen_top:
            base, ext = split_name_and_ext(top_name)
            idx = 2
            while f"{base} ({idx}){ext}" in seen_top:
                idx += 1
            top_name = f"{base} ({idx}){ext}"
        seen_top.add(top_name)

        if src.is_dir() and not src.is_symlink():
            records.append((src, top_name, True))
            for root, dirs, files in os.walk(src, followlinks=False):
                dirs.sort()
                files.sort()
                root_p = Path(root)
                rel_root = root_p.relative_to(src)
                arc_prefix = top_name if str(rel_root) == "." else f"{top_name}/{rel_root.as_posix()}"
                for dname in dirs:
                    dp = root_p / dname
                    if not dp.is_symlink():
                        records.append((dp, f"{arc_prefix}/{dname}", True))
                for fname in files:
                    fp = root_p / fname
                    if not fp.is_symlink() and fp.is_file():
                        records.append((fp, f"{arc_prefix}/{fname}", False))
        elif src.is_file():
            records.append((src, top_name, False))
    return records


def default_archive_stem(sources: list[Path]) -> str:
    if len(sources) == 1:
        item = Path(sources[0])
        if item.is_dir():
            return item.name or "Archive"
        base, _ext = split_name_and_ext(item.name)
        return base or "Archive"
    parent_name = Path(sources[0]).parent.name
    return parent_name or "Archive"


def compress_to_zip(
    sources: list[Path],
    output_zip: Path | None = None,
    *,
    progress_cb=None,
) -> Path:
    """Compress `sources` into a `.zip` archive atomically without invoking a shell."""
    records = _iter_compression_records(sources)
    parent_dir = Path(sources[0]).parent
    target = (
        Path(output_zip)
        if output_zip is not None
        else deduplicate_path(parent_dir / f"{default_archive_stem(sources)}.zip")
    )
    target.parent.mkdir(parents=True, exist_ok=True)

    with tempfile.NamedTemporaryFile(
        prefix=".soopr-zip-", suffix=".zip", dir=target.parent, delete=False
    ) as tmp:
        tmp_path = Path(tmp.name)

    try:
        total = max(1, len(records))
        with zipfile.ZipFile(tmp_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
            for idx, (fs_path, arcname, is_dir) in enumerate(records, start=1):
                if progress_cb:
                    progress_cb(idx, total, fs_path.name)
                if is_dir:
                    zi = zipfile.ZipInfo(f"{arcname.rstrip('/')}/")
                    zi.external_attr = (0o40755 << 16) | 0x10
                    zf.writestr(zi, b"")
                else:
                    zf.write(fs_path, arcname=arcname)
        tmp_path.chmod(0o644)
        os.replace(tmp_path, target)
        return target
    finally:
        tmp_path.unlink(missing_ok=True)


def compress_to_tar_zst(
    sources: list[Path],
    output_archive: Path | None = None,
    *,
    which_fn=shutil.which,
    progress_cb=None,
) -> Path:
    """Compress `sources` into `.tar.zst` (using `zstd`) or fallback `.tar.gz` when `zstd` is absent."""
    records = _iter_compression_records(sources)
    parent_dir = Path(sources[0]).parent
    zstd_bin = which_fn("zstd")

    if output_archive is not None:
        target = Path(output_archive)
        use_zst = target.name.casefold().endswith((".tar.zst", ".tzst")) and bool(zstd_bin)
        if target.name.casefold().endswith((".tar.zst", ".tzst")) and not zstd_bin:
            stem = strip_archive_suffix(target.name)
            target = deduplicate_path(target.parent / f"{stem}.tar.gz")
    else:
        ext = ".tar.zst" if zstd_bin else ".tar.gz"
        use_zst = bool(zstd_bin)
        target = deduplicate_path(parent_dir / f"{default_archive_stem(sources)}{ext}")

    target.parent.mkdir(parents=True, exist_ok=True)
    total = max(1, len(records))

    if use_zst and zstd_bin:
        with tempfile.NamedTemporaryFile(
            prefix=".soopr-tar-", suffix=".tar", dir=target.parent, delete=False
        ) as raw_tmp:
            raw_tar_path = Path(raw_tmp.name)
        with tempfile.NamedTemporaryFile(
            prefix=".soopr-zst-", suffix=".tar.zst", dir=target.parent, delete=False
        ) as out_tmp:
            out_tmp_path = Path(out_tmp.name)

        try:
            with tarfile.open(raw_tar_path, mode="w") as tf:
                for idx, (fs_path, arcname, _is_dir) in enumerate(records, start=1):
                    if progress_cb:
                        progress_cb(idx, total, fs_path.name)
                    tf.add(fs_path, arcname=arcname, recursive=False)
            proc = subprocess.run(
                [zstd_bin, "-T0", "-q", "-f", "-o", str(out_tmp_path), "--", str(raw_tar_path)],
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                errors="replace",
                check=False,
                timeout=300,
            )
            if proc.returncode != 0:
                raise RuntimeError(proc.stderr.strip() or "zstd compression failed.")
            out_tmp_path.chmod(0o644)
            os.replace(out_tmp_path, target)
            return target
        finally:
            raw_tar_path.unlink(missing_ok=True)
            out_tmp_path.unlink(missing_ok=True)

    # Clean pure-Python .tar.gz fallback when zstd is unavailable.
    with tempfile.NamedTemporaryFile(
        prefix=".soopr-tgz-", suffix=".tar.gz", dir=target.parent, delete=False
    ) as out_tmp:
        out_tmp_path = Path(out_tmp.name)
    try:
        with tarfile.open(out_tmp_path, mode="w:gz") as tf:
            for idx, (fs_path, arcname, _is_dir) in enumerate(records, start=1):
                if progress_cb:
                    progress_cb(idx, total, fs_path.name)
                tf.add(fs_path, arcname=arcname, recursive=False)
        out_tmp_path.chmod(0o644)
        os.replace(out_tmp_path, target)
        return target
    finally:
        out_tmp_path.unlink(missing_ok=True)


# ------------------------------------------------------------------------------
# Mounted Partitions & Removable Drives (lsblk --json + /proc/mounts + udisksctl)
# ------------------------------------------------------------------------------
def _unescape_mount_token(token: str) -> str:
    return (
        token.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
    )


def _should_skip_mountpoint(mp: str) -> bool:
    if not mp or mp == "[SWAP]":
        return True
    for prefix in EXCLUDED_MOUNT_PREFIXES:
        if mp == prefix or mp.startswith(prefix + "/"):
            return True
    return False


def _as_bool(val) -> bool:
    if isinstance(val, bool):
        return val
    if isinstance(val, (int, float)):
        return bool(val)
    if isinstance(val, str):
        return val.strip().lower() in ("1", "true", "yes")
    return False


def _friendly_device_label(
    *,
    label: str,
    partlabel: str,
    model: str,
    mount_point: str,
    device: str,
    size_label: str,
) -> str:
    if mount_point == "/":
        return f"{label} (/)" if label else "System Root"
    if label:
        return label
    if partlabel:
        return partlabel
    if mount_point:
        tail = Path(mount_point).name
        if tail:
            return tail
    if not mount_point:
        return Path(device).name
    if model:
        return f"{model} ({size_label})" if size_label else model
    dev_short = Path(device).name or device
    return f"{dev_short} ({size_label})" if size_label else dev_short


def parse_lsblk_json(raw_json: str) -> list[MountedDevice]:
    """Parse `lsblk --json -b` output into user-relevant partitions & removable volumes."""
    try:
        payload = json.loads(raw_json or "{}")
    except ValueError:
        return []
    blockdevices = payload.get("blockdevices") if isinstance(payload, dict) else None
    if not isinstance(blockdevices, list):
        return []

    devices: list[MountedDevice] = []
    seen_keys: set[str] = set()

    def walk(nodes: list[dict], parent_model: str = "", parent_rm: bool = False):
        for node in nodes:
            if not isinstance(node, dict):
                continue
            children = node.get("children")
            has_children = isinstance(children, list) and len(children) > 0
            model = str(node.get("model") or parent_model or "").strip()
            removable = _as_bool(node.get("rm")) or _as_bool(node.get("hotplug")) or parent_rm
            btype = str(node.get("type") or "").strip().lower()
            name = str(node.get("name") or "").strip()
            dev_path = str(node.get("path") or (f"/dev/{name}" if name else "")).strip()
            fstype = str(node.get("fstype") or "").strip().lower()

            mps_raw = node.get("mountpoints")
            mount_points: list[str] = []
            if isinstance(mps_raw, list):
                mount_points = [str(m).strip() for m in mps_raw if m and str(m).strip()]
            elif node.get("mountpoint"):
                mp_single = str(node["mountpoint"]).strip()
                if mp_single:
                    mount_points = [mp_single]

            if has_children:
                walk(children, parent_model=model, parent_rm=removable)
                if not mount_points:
                    continue

            if btype == "loop" or (btype == "rom" and not mount_points):
                continue
            if name.startswith(("zram", "ram", "loop")):
                continue
            if fstype in ("swap", "squashfs", "crypto_LUKS".lower(), "lvm2_member", "linux_raid_member"):
                continue

            mount_point = next((m for m in mount_points if not _should_skip_mountpoint(m)), "")
            if mount_points and not mount_point:
                # Mounted exclusively on a system/EFI/virtual path -> skip.
                continue
            if not mount_point:
                if fstype not in MOUNTABLE_FILESYSTEMS or not SAFE_DEV_RE.fullmatch(dev_path) or ".." in dev_path:
                    continue
                if btype != "part" and not removable:
                    continue

            try:
                size_bytes = int(node.get("size") or 0)
            except (TypeError, ValueError):
                size_bytes = 0
            size_lbl = human_size(size_bytes) if size_bytes > 0 else ""
            if not mount_point and size_bytes >= 10**9:
                size_lbl = f"{size_bytes / 10**9:.1f}".removesuffix(".0") + " GB"

            dedup_key = mount_point or dev_path
            if not dedup_key or dedup_key in seen_keys:
                continue
            seen_keys.add(dedup_key)

            label = _friendly_device_label(
                label=str(node.get("label") or "").strip(),
                partlabel=str(node.get("partlabel") or "").strip(),
                model=model,
                mount_point=mount_point,
                device=dev_path,
                size_label=size_lbl,
            )
            protected = mount_point in ("/", "/home", "/usr", "/var", "/boot")
            devices.append(
                MountedDevice(
                    device=dev_path,
                    label=label,
                    fstype=fstype,
                    size_bytes=size_bytes,
                    size_label=size_lbl,
                    mount_point=mount_point,
                    removable=removable,
                    can_mount=not mount_point,
                    can_unmount=bool(mount_point and not protected),
                    icon_key="usb" if removable else "drive",
                )
            )

    walk(blockdevices)
    return devices


def parse_proc_mounts(raw_text: str, *, usage_fn=filesystem_usage) -> list[MountedDevice]:
    """Fallback parser for `/proc/mounts` when `lsblk` is unavailable."""
    devices: list[MountedDevice] = []
    seen_mounts: set[str] = set()
    seen_devs: set[str] = set()

    for line in (raw_text or "").splitlines():
        parts = line.split()
        if len(parts) < 3:
            continue
        dev = _unescape_mount_token(parts[0])
        mp = _unescape_mount_token(parts[1])
        fstype = parts[2].strip().lower()

        if fstype in VIRTUAL_FSTYPES or _should_skip_mountpoint(mp):
            continue
        if not dev.startswith("/dev/") or dev.startswith(("/dev/loop", "/dev/zram")):
            continue
        if mp in seen_mounts or (dev in seen_devs and mp != "/"):
            continue

        seen_mounts.add(mp)
        seen_devs.add(dev)
        total, _used, _free = usage_fn(Path(mp)) if usage_fn else (0, 0, 0)
        size_lbl = human_size(total) if total > 0 else ""
        removable = mp.startswith(("/run/media/", "/media/", "/mnt/"))
        protected = mp in ("/", "/home", "/usr", "/var", "/boot")
        label = _friendly_device_label(
            label="",
            partlabel="",
            model="",
            mount_point=mp,
            device=dev,
            size_label=size_lbl,
        )
        devices.append(
            MountedDevice(
                device=dev,
                label=label,
                fstype=fstype,
                size_bytes=total,
                size_label=size_lbl,
                mount_point=mp,
                removable=removable,
                can_mount=False,
                can_unmount=not protected,
                icon_key="usb" if removable else "drive",
            )
        )
    return devices


def _default_runner(argv: list[str], timeout: float = 8.0) -> tuple[int, str, str]:
    try:
        proc = subprocess.run(
            argv,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=timeout,
            env=dict(os.environ, LC_ALL="C"),
            check=False,
        )
        return proc.returncode, proc.stdout, proc.stderr
    except (OSError, subprocess.SubprocessError) as err:
        return -1, "", str(err)


def merge_gio_volumes(
    devices: list[MountedDevice],
    gio_snapshots: list[dict],
    *,
    usage_fn=filesystem_usage,
) -> list[MountedDevice]:
    """Merge `Gio.VolumeMonitor` mounts/volumes with `lsblk` / `/proc/mounts` results."""
    merged = list(devices)
    known_mounts = {d.mount_point for d in merged if d.mount_point}
    known_devs = {d.device for d in merged if d.device}

    for snap in gio_snapshots:
        dev = str(snap.get("device") or "").strip()
        mp = str(snap.get("mount_point") or "").strip()
        label = str(snap.get("label") or "").strip()
        removable = bool(snap.get("removable", True))
        can_mount = bool(snap.get("can_mount", not mp and bool(dev)))
        can_unmount = bool(snap.get("can_unmount", bool(mp)))
        if dev.startswith(("/dev/loop", "/dev/zram")) or snap.get("fstype") == "swap":
            continue
        if mp and _should_skip_mountpoint(mp):
            continue
        if (mp and mp in known_mounts) or (dev and dev in known_devs):
            continue
        if not mp and not (dev and can_mount):
            continue
        total = 0
        if mp and usage_fn:
            total, _used, _free = usage_fn(Path(mp))
        size_lbl = human_size(total) if total > 0 else ""
        protected = mp in ("/", "/home", "/usr", "/var", "/boot")
        merged.append(
            MountedDevice(
                device=dev,
                label=label or (Path(mp).name if mp else Path(dev).name or "Volume"),
                fstype=str(snap.get("fstype") or ""),
                size_bytes=total,
                size_label=size_lbl,
                mount_point=mp,
                removable=removable,
                can_mount=can_mount and not mp,
                can_unmount=bool(mp and can_unmount and not protected),
                icon_key="usb" if removable else "drive",
            )
        )
        if mp:
            known_mounts.add(mp)
        if dev:
            known_devs.add(dev)
    return merged


def list_mounted_devices(
    *,
    runner=None,
    proc_mounts_path: Path = Path("/proc/mounts"),
    which_fn=shutil.which,
    gio_snapshots: list[dict] | None = None,
) -> list[MountedDevice]:
    """Detect mounted devices and mountable filesystems via GIO + `lsblk --json` + `/proc/mounts` fallback."""
    run = runner or _default_runner
    result: list[MountedDevice] = []
    if runner is not None or which_fn("lsblk"):
        rc, out, _err = run(
            [
                "lsblk",
                "-J",
                "-b",
                "-o",
                "NAME,PATH,LABEL,PARTLABEL,MODEL,FSTYPE,SIZE,MOUNTPOINT,MOUNTPOINTS,RM,HOTPLUG,TYPE",
            ],
            timeout=5.0,
        )
        if rc == 0 and out.strip():
            result = parse_lsblk_json(out)

    if not result:
        try:
            raw_mounts = proc_mounts_path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            raw_mounts = ""
        if raw_mounts:
            result = parse_proc_mounts(raw_mounts)

    if gio_snapshots:
        result = merge_gio_volumes(result, gio_snapshots)
    return result


def _validate_block_device(device: str) -> str:
    if not isinstance(device, str) or ".." in device or "\0" in device or not SAFE_DEV_RE.fullmatch(device):
        raise ValueError(f"Rejected unsafe block device path: {device!r}")
    return device


def mounted_path(device: str, run) -> str:
    # gio may exit successfully without printing a path.
    for volume in list_mounted_devices(runner=run):
        if volume.device == device and volume.mount_point:
            return volume.mount_point
    raise RuntimeError(f"Mounted {device}, but could not locate its mount point.")


def mount_device(device: str, *, runner=None, which_fn=shutil.which) -> str:
    """Safely mount a block device using shell-free `udisksctl` or `gio mount`."""
    dev = _validate_block_device(device)
    run = runner or _default_runner
    if runner is not None or which_fn("udisksctl"):
        rc, out, err = run(["udisksctl", "mount", "-b", dev], timeout=20.0)
        if rc == 0:
            # Parse "Mounted /dev/sda1 at /run/media/user/USB." if present.
            match = re.search(r"\bat\s+(/[^\n]+?)\.?\s*$", out.strip())
            if match:
                return match.group(1)
            return mounted_path(dev, run)
        if not which_fn("gio") and runner is None:
            raise RuntimeError(err.strip() or out.strip() or f"Could not mount {dev}.")

    if runner is not None or which_fn("gio"):
        rc, out, err = run(["gio", "mount", "-d", dev], timeout=20.0)
        if rc == 0:
            return mounted_path(dev, run)
        raise RuntimeError(err.strip() or out.strip() or f"Could not mount {dev}.")

    raise RuntimeError("Neither 'udisksctl' nor 'gio' is available to mount removable drives.")


def unmount_device(
    device: str,
    mount_point: str = "",
    *,
    runner=None,
    which_fn=shutil.which,
) -> str:
    """Safely unmount a removable/non-system volume using shell-free `udisksctl` or `gio mount -u`."""
    if mount_point in ("/", "/home", "/usr", "/var", "/boot"):
        raise ValueError(f"Refusing to unmount protected system path: {mount_point}")
    run = runner or _default_runner

    if device and (runner is not None or which_fn("udisksctl")):
        dev = _validate_block_device(device)
        rc, out, err = run(["udisksctl", "unmount", "-b", dev], timeout=20.0)
        if rc == 0:
            return out.strip() or f"Unmounted {mount_point or dev}"
        if not (mount_point and which_fn("gio")) and runner is None:
            raise RuntimeError(err.strip() or out.strip() or f"Could not unmount {dev}.")

    if mount_point and os.path.isabs(mount_point) and "\0" not in mount_point:
        if runner is not None or which_fn("gio"):
            rc, out, err = run(["gio", "mount", "-u", mount_point], timeout=20.0)
            if rc == 0:
                return out.strip() or f"Unmounted {mount_point}"
            raise RuntimeError(err.strip() or out.strip() or f"Could not unmount {mount_point}.")

    raise RuntimeError("Neither 'udisksctl' nor 'gio' is available to unmount volumes.")
