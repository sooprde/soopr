"""Pacman, AppStream and local utility discovery for Soopy."""
from dataclasses import dataclass, field
import gzip
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import soopr_version
import xml.etree.ElementTree as ET

TABS = (
    ("pacman", "Pacman"),
    ("installed", "Installed"),
)
CATEGORIES = ("All", "System", "Internet", "Development", "Media", "Office", "Utilities")

PACKAGE_RE = re.compile(r"^[a-z0-9@._+-]+$")
CATALOG_ID_RE = re.compile(r"^[a-z0-9][a-z0-9._-]{0,63}$")
SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")
PACMAN_HEADER_RE = re.compile(
    r"^([a-z0-9_+-]+)/([a-z0-9@._+-]+)\s+(\S+)(.*)$"
)
INSTALLED_TAG_RE = re.compile(r"\[installed(?::\s*([^\]]+))?\]")

DEFAULT_HELPER_PATH = "/usr/lib/soopr/soopy-helper"

CURATED_DESKTOP_PACKAGES = frozenset({
    "firefox", "chromium", "thunderbird", "telegram-desktop", "signal-desktop",
    "gimp", "inkscape", "blender", "krita", "obs-studio", "vlc", "mpv", "audacity",
    "kdenlive", "libreoffice-fresh", "libreoffice-still", "zathura", "evince", "okular",
    "kitty", "alacritty", "wezterm", "neovim", "code", "zed", "git", "rustup",
    "thunar", "nautilus", "dolphin", "btop", "htop", "fastfetch", "pavucontrol",
    "amberol", "loupe", "imv", "ark", "file-roller", "qbittorrent",
})

_CATEGORY_MAP = {
    "network": "Internet",
    "webbrowser": "Internet",
    "email": "Internet",
    "instantmessaging": "Internet",
    "chat": "Internet",
    "filetransfer": "Internet",
    "ircclient": "Internet",
    "p2p": "Internet",
    "remoteaccess": "Internet",
    "feed": "Internet",
    "development": "Development",
    "ide": "Development",
    "debugger": "Development",
    "revisioncontrol": "Development",
    "translation": "Development",
    "webdevelopment": "Development",
    "building": "Development",
    "guidesigner": "Development",
    "profiling": "Development",
    "audiovideo": "Media",
    "audio": "Media",
    "video": "Media",
    "graphics": "Media",
    "2dgraphics": "Media",
    "3dgraphics": "Media",
    "photography": "Media",
    "music": "Media",
    "player": "Media",
    "recorder": "Media",
    "midi": "Media",
    "mixer": "Media",
    "sequencer": "Media",
    "tv": "Media",
    "game": "Media",
    "office": "Office",
    "wordprocessor": "Office",
    "spreadsheet": "Office",
    "presentation": "Office",
    "calendar": "Office",
    "contactmanagement": "Office",
    "finance": "Office",
    "publishing": "Office",
    "viewer": "Office",
    "system": "System",
    "settings": "System",
    "monitor": "System",
    "security": "System",
    "packagemanager": "System",
    "filesystem": "System",
    "terminalemulator": "System",
    "hardwaresettings": "System",
    "core": "System",
    "utility": "Utilities",
    "utilities": "Utilities",
    "accessories": "Utilities",
    "archiving": "Utilities",
    "compression": "Utilities",
    "calculator": "Utilities",
    "clock": "Utilities",
    "texteditor": "Utilities",
    "texttools": "Utilities",
    "filetools": "Utilities",
    "accessibility": "Utilities",
}

_KEYWORD_CATEGORIES = (
    ("Internet", re.compile(
        r"\b(browser|web|http|network|wifi|wireless|vpn|mail|email|chat|messaging|ssh|ftp|"
        r"torrent|client|firefox|chromium|telegram)\b", re.I)),
    ("Development", re.compile(
        r"\b(compiler|debugger|ide|sdk|git|rust|cargo|python|gcc|clang|llvm|cmake|meson|"
        r"ninja|nodejs|golang|jdk|neovim|vim|editor|programming|devel)\b", re.I)),
    ("Media", re.compile(
        r"\b(audio|video|media|music|sound|image|photo|graphics|player|codec|ffmpeg|mpv|"
        r"vlc|gimp|inkscape|blender|camera|recorder|pipewire|alsa| synthesizer)\b", re.I)),
    ("Office", re.compile(
        r"\b(office|document|pdf|ebook|epub|spreadsheet|presentation|markdown|notes|"
        r"dictionary|accounting|finance|libreoffice|zathura)\b", re.I)),
    ("System", re.compile(
        r"\b(kernel|systemd|driver|firmware|compositor|wayland|filesystem|partition|swap|"
        r"polkit|pacman|btrfs|ext4|hardware|monitor|process|terminal|shell|daemon|boot)\b", re.I)),
)

_APPSTREAM_CACHE = {"key": None, "data": {}}


class ChecksumError(ValueError):
    """Raised when a downloaded artifact fails mandatory SHA256 verification."""


@dataclass
class StoreApp:
    pkg_name: str
    name: str
    summary: str
    source: str  # "soopr" | "pacman"
    category: str = "Utilities"
    version: str = ""
    installed_version: str = ""
    update_version: str = ""
    repo: str = ""
    size_label: str = ""
    description: str = ""
    icon_name: str = ""
    icon_path: str = ""
    homepage: str = ""
    desktop_id: str = ""
    install_type: str = "pacman"
    status: str = "available"
    download_url: str = ""
    sha256: str = ""
    appstream_enriched: bool = False
    extra: dict = field(default_factory=dict)

    @property
    def key(self) -> str:
        return f"{self.source}:{self.pkg_name}"

    @property
    def installed(self) -> bool:
        return bool(self.installed_version)

    @property
    def has_update(self) -> bool:
        return bool(
            self.installed
            and self.update_version
            and self.update_version != self.installed_version
        )


@dataclass
class SooprStorePaths:
    installed_state: Path
    bin_dir: Path
    data_dir: Path


def default_store_paths() -> SooprStorePaths:
    home = Path(os.environ.get("HOME") or Path.home())
    xdg_data = Path(os.environ.get("XDG_DATA_HOME") or (home / ".local/share"))
    bin_dir = Path(os.environ.get("XDG_BIN_HOME") or (home / ".local/bin"))
    return SooprStorePaths(
        installed_state=xdg_data / "soopr/soopy-installed.json",
        bin_dir=bin_dir,
        data_dir=xdg_data / "soopr",
    )


def validate_package_name(name: str) -> str:
    if not isinstance(name, str) or not (1 <= len(name) <= 128):
        raise ValueError(f"Invalid package name: {name!r}")
    if name.startswith(("-", ".")) or ".." in name or not PACKAGE_RE.fullmatch(name):
        raise ValueError(f"Rejected unsafe package name: {name!r}")
    return name


def validate_catalog_id(item_id: str) -> str:
    if not isinstance(item_id, str) or ".." in item_id or not CATALOG_ID_RE.fullmatch(item_id):
        raise ValueError(f"Invalid Soopr catalog identifier: {item_id!r}")
    return item_id


def pkexec_helper_argv(action: str, packages, helper_path: str = DEFAULT_HELPER_PATH) -> list[str]:
    if action not in ("install", "remove", "upgrade"):
        raise ValueError(f"Unsupported package action: {action!r}")
    pkg_list = [validate_package_name(p) for p in packages]
    if action in ("install", "remove") and not pkg_list:
        raise ValueError(f"Action '{action}' requires at least one package.")
    return ["/usr/bin/pkexec", str(helper_path), action, *pkg_list]


def normalize_category(raw_categories=(), pkg_name: str = "", summary: str = "") -> str:
    if isinstance(raw_categories, str):
        tokens = [t.strip() for t in re.split(r"[;,/ ]+", raw_categories) if t.strip()]
    else:
        tokens = [str(t).strip() for t in (raw_categories or ()) if str(t).strip()]

    for token in tokens:
        if token in CATEGORIES and token != "All":
            return token
        mapped = _CATEGORY_MAP.get(token.casefold())
        if mapped:
            return mapped

    haystack = f"{pkg_name} {summary}"
    for category, pattern in _KEYWORD_CATEGORIES:
        if pattern.search(haystack):
            return category
    return "Utilities"


def _strip_ns(tag: str) -> str:
    return tag.rsplit("}", 1)[-1] if "}" in tag else tag


def _xml_has_lang(elem) -> bool:
    return any(k.endswith("lang") for k in elem.attrib)


def _resolve_cached_icon(icon_filename: str, icon_roots) -> str:
    if not icon_filename or "/" in icon_filename or icon_filename.startswith("."):
        return ""
    stem = Path(icon_filename).stem
    for root in icon_roots:
        root_path = Path(root)
        if not root_path.is_dir():
            continue
        for repo_dir in sorted(root_path.iterdir()):
            if not repo_dir.is_dir():
                continue
            for size_dir in ("128x128", "64x64", "scalable", "48x48"):
                candidate = repo_dir / size_dir / icon_filename
                if candidate.is_file():
                    return str(candidate)
                for ext in (".png", ".svg"):
                    alt = repo_dir / size_dir / f"{stem}{ext}"
                    if alt.is_file():
                        return str(alt)
    return ""


def parse_appstream_xml(source, icon_roots=()) -> dict[str, dict]:
    """Parse AppStream collection XML bytes/file/stream into a pkgname -> metadata dict."""
    if isinstance(source, (bytes, bytearray)):
        stream = io.BytesIO(source)
    elif isinstance(source, str):
        stream = io.BytesIO(source.encode("utf-8"))
    else:
        stream = source

    entries: dict[str, dict] = {}
    try:
        context = ET.iterparse(stream, events=("end",))
        for _event, elem in context:
            if _strip_ns(elem.tag) != "component":
                continue
            comp_type = elem.attrib.get("type", "")
            pkgname = ""
            name_c = ""
            name_any = ""
            summary_c = ""
            summary_any = ""
            desc_parts = []
            categories = []
            cached_icon = ""
            stock_icon = ""
            homepage = ""
            desktop_id = ""

            for child in elem:
                ctag = _strip_ns(child.tag)
                text = (child.text or "").strip()
                if ctag == "pkgname" and text and not pkgname:
                    pkgname = text
                elif ctag == "name" and text:
                    if not _xml_has_lang(child) and not name_c:
                        name_c = text
                    elif not name_any:
                        name_any = text
                elif ctag == "summary" and text:
                    if not _xml_has_lang(child) and not summary_c:
                        summary_c = text
                    elif not summary_any:
                        summary_any = text
                elif ctag == "description" and not _xml_has_lang(child):
                    paragraphs = [
                        " ".join("".join(p.itertext()).split())
                        for p in child
                        if _strip_ns(p.tag) in ("p", "li")
                    ]
                    if paragraphs:
                        desc_parts.extend(p for p in paragraphs if p)
                    elif text:
                        desc_parts.append(" ".join(text.split()))
                elif ctag == "categories":
                    for cat in child:
                        if _strip_ns(cat.tag) == "category" and (cat.text or "").strip():
                            categories.append(cat.text.strip())
                elif ctag == "icon" and text:
                    itype = child.attrib.get("type", "")
                    if itype == "cached" and not cached_icon:
                        cached_icon = text
                    elif itype in ("stock", "") and not stock_icon:
                        stock_icon = text
                    elif itype == "local" and os.path.isabs(text) and not cached_icon:
                        cached_icon = text
                elif ctag == "url" and text and child.attrib.get("type") == "homepage":
                    homepage = text
                elif ctag == "launchable" and text and child.attrib.get("type") == "desktop-id":
                    desktop_id = text

            if pkgname:
                display_name = name_c or name_any
                summary = summary_c or summary_any
                is_desktop = comp_type in ("desktop", "desktop-application") or bool(desktop_id)
                existing = entries.get(pkgname)
                if not existing or (is_desktop and not existing.get("is_desktop")):
                    icon_path = ""
                    if cached_icon and os.path.isabs(cached_icon) and Path(cached_icon).is_file():
                        icon_path = cached_icon
                    elif cached_icon:
                        icon_path = _resolve_cached_icon(cached_icon, icon_roots)
                    entries[pkgname] = {
                        "name": display_name,
                        "summary": summary,
                        "description": "\n\n".join(desc_parts),
                        "categories": categories,
                        "icon_name": stock_icon or Path(cached_icon).stem if (stock_icon or cached_icon) else "",
                        "icon_path": icon_path,
                        "homepage": homepage,
                        "desktop_id": desktop_id,
                        "is_desktop": is_desktop,
                    }
            elem.clear()
    except (ET.ParseError, OSError, EOFError):
        pass
    return entries


def _unquote_yaml(val: str) -> str:
    val = val.strip()
    if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
        return val[1:-1]
    return val


def parse_appstream_yaml(text: str, icon_roots=()) -> dict[str, dict]:
    """Zero-dependency DEP-11 AppStream YAML parser for .yml / .yml.gz catalogs."""
    entries: dict[str, dict] = {}
    for doc in re.split(r"(?m)^---\s*$", text):
        if not doc.strip():
            continue
        pkgname = ""
        comp_type = ""
        name_c = ""
        summary_c = ""
        desc_c = ""
        homepage = ""
        stock_icon = ""
        cached_icon = ""
        desktop_id = ""
        categories = []

        section = ""
        subsection = ""
        for raw_line in doc.splitlines():
            if not raw_line.strip() or raw_line.lstrip().startswith("#"):
                continue
            indent = len(raw_line) - len(raw_line.lstrip(" "))
            stripped = raw_line.strip()
            if indent == 0 and ":" in stripped:
                key, rest = stripped.split(":", 1)
                section = key.strip()
                subsection = ""
                val = _unquote_yaml(rest)
                if section == "Package" and val:
                    pkgname = val
                elif section == "Type" and val:
                    comp_type = val
            elif indent >= 2:
                if section in ("Name", "Summary", "Description") and ":" in stripped:
                    lang, rest = stripped.split(":", 1)
                    if lang.strip() in ("C", "en", "en_US"):
                        val = _unquote_yaml(rest)
                        if val and val not in ("|", ">", "|-", ">-"):
                            if section == "Name" and not name_c:
                                name_c = val
                            elif section == "Summary" and not summary_c:
                                summary_c = val
                            elif section == "Description" and not desc_c:
                                desc_c = re.sub(r"<[^>]+>", " ", val).strip()
                elif section == "Categories" and stripped.startswith("- "):
                    categories.append(_unquote_yaml(stripped[2:]))
                elif section == "Url" and ":" in stripped:
                    ukey, rest = stripped.split(":", 1)
                    if ukey.strip() == "homepage":
                        homepage = _unquote_yaml(rest)
                elif section == "Launchable":
                    if stripped.endswith(":"):
                        subsection = stripped[:-1].strip()
                    elif subsection == "desktop-id" and stripped.startswith("- ") and not desktop_id:
                        desktop_id = _unquote_yaml(stripped[2:])
                elif section == "Icon":
                    if indent == 2 and ":" in stripped:
                        ikey, rest = stripped.split(":", 1)
                        subsection = ikey.strip()
                        val = _unquote_yaml(rest)
                        if subsection == "stock" and val:
                            stock_icon = val
                    elif subsection == "cached" and "name:" in stripped and not cached_icon:
                        cached_icon = _unquote_yaml(stripped.split("name:", 1)[1])

        if pkgname:
            is_desktop = comp_type in ("desktop", "desktop-application") or bool(desktop_id)
            existing = entries.get(pkgname)
            if not existing or (is_desktop and not existing.get("is_desktop")):
                icon_path = _resolve_cached_icon(cached_icon, icon_roots) if cached_icon else ""
                entries[pkgname] = {
                    "name": name_c,
                    "summary": summary_c,
                    "description": " ".join(desc_c.split()),
                    "categories": categories,
                    "icon_name": stock_icon or (Path(cached_icon).stem if cached_icon else ""),
                    "icon_path": icon_path,
                    "homepage": homepage,
                    "desktop_id": desktop_id,
                    "is_desktop": is_desktop,
                }
    return entries


def clear_appstream_cache() -> None:
    _APPSTREAM_CACHE["key"] = None
    _APPSTREAM_CACHE["data"] = {}


def load_appstream_catalog(search_dirs=None, icon_dirs=None) -> dict[str, dict]:
    """Load and cache Arch AppStream metadata if installed; gracefully return {} if missing."""
    if search_dirs is None:
        search_dirs = (
            Path("/usr/share/swcatalog/xml"),
            Path("/usr/share/app-info/xmls"),
            Path("/usr/share/swcatalog/yaml"),
            Path("/usr/share/app-info/yaml"),
        )
    else:
        search_dirs = tuple(Path(p) for p in search_dirs)

    if icon_dirs is None:
        icon_dirs = (
            Path("/usr/share/swcatalog/icons"),
            Path("/usr/share/app-info/icons"),
        )
    else:
        icon_dirs = tuple(Path(p) for p in icon_dirs)

    files = []
    for directory in search_dirs:
        if not directory.is_dir():
            continue
        try:
            for entry in sorted(directory.iterdir()):
                if entry.is_file() and entry.name.endswith(
                    (".xml", ".xml.gz", ".yml", ".yaml", ".yml.gz", ".yaml.gz")
                ):
                    st = entry.stat()
                    files.append((entry, st.st_mtime_ns, st.st_size))
        except OSError:
            continue

    cache_key = (tuple((str(p), m, s) for p, m, s in files), tuple(str(p) for p in icon_dirs))
    if _APPSTREAM_CACHE["key"] == cache_key:
        return _APPSTREAM_CACHE["data"]

    merged: dict[str, dict] = {}
    for path, _mtime, _size in files:
        try:
            is_gz = path.name.endswith(".gz")
            base_name = path.name[:-3] if is_gz else path.name
            if base_name.endswith(".xml"):
                if is_gz:
                    with gzip.open(path, "rb") as fh:
                        parsed = parse_appstream_xml(fh, icon_dirs)
                else:
                    with path.open("rb") as fh:
                        parsed = parse_appstream_xml(fh, icon_dirs)
            else:
                if is_gz:
                    with gzip.open(path, "rt", encoding="utf-8", errors="replace") as fh:
                        parsed = parse_appstream_yaml(fh.read(), icon_dirs)
                else:
                    parsed = parse_appstream_yaml(
                        path.read_text(encoding="utf-8", errors="replace"), icon_dirs
                    )
            for pkg, meta in parsed.items():
                prev = merged.get(pkg)
                if not prev or (meta.get("is_desktop") and not prev.get("is_desktop")):
                    merged[pkg] = meta
        except (OSError, EOFError, zlib_error_types()):
            continue

    _APPSTREAM_CACHE["key"] = cache_key
    _APPSTREAM_CACHE["data"] = merged
    return merged


def zlib_error_types():
    import zlib
    return zlib.error


def parse_pacman_search(output: str) -> list[dict]:
    """Parse `LC_ALL=C pacman -Ss` output into structured package dicts."""
    results = []
    current = None
    for line in (output or "").splitlines():
        if not line:
            continue
        if not line[0].isspace():
            match = PACMAN_HEADER_RE.match(line.strip())
            if not match:
                current = None
                continue
            repo, name, version, tail = match.groups()
            inst_match = INSTALLED_TAG_RE.search(tail)
            installed_ver = ""
            if inst_match:
                installed_ver = (inst_match.group(1) or version).strip()
            current = {
                "repo": repo,
                "pkg_name": name,
                "version": version,
                "installed_version": installed_ver,
                "summary": "",
            }
            results.append(current)
        elif current is not None:
            part = line.strip()
            if part:
                current["summary"] = (
                    f"{current['summary']} {part}".strip() if current["summary"] else part
                )
    return results


def parse_pacman_q(output: str) -> dict[str, str]:
    """Parse `pacman -Q` output into {pkg_name: installed_version}."""
    installed = {}
    for line in (output or "").splitlines():
        parts = line.strip().split(None, 1)
        if len(parts) == 2 and PACKAGE_RE.fullmatch(parts[0]):
            installed[parts[0]] = parts[1]
    return installed


def parse_pacman_qu(output: str) -> dict[str, str]:
    """Parse `pacman -Qu` output into {pkg_name: new_version}."""
    updates = {}
    for line in (output or "").splitlines():
        if "[ignored]" in line:
            continue
        # Format: pkgname old_ver -> new_ver
        parts = line.strip().split()
        if len(parts) >= 4 and parts[2] == "->" and PACKAGE_RE.fullmatch(parts[0]):
            updates[parts[0]] = parts[3]
    return updates


def parse_pacman_info(output: str) -> list[dict[str, str]]:
    """Parse `LC_ALL=C pacman -Qi` or `pacman -Si` key-value blocks."""
    records = []
    current: dict[str, str] = {}
    last_key = ""
    for line in (output or "").splitlines():
        if not line.strip():
            if current:
                records.append(current)
                current = {}
                last_key = ""
            continue
        if ":" in line and not line.startswith((" ", "\t")):
            key, val = line.split(":", 1)
            last_key = key.strip()
            current[last_key] = val.strip()
        elif last_key and line.startswith((" ", "\t")):
            extra = line.strip()
            if extra:
                current[last_key] = f"{current[last_key]} {extra}".strip()
    if current:
        records.append(current)
    return records


def _default_runner(argv: list[str], timeout: float = 15.0) -> tuple[int, str, str]:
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


def _pretty_pkg_title(pkg_name: str) -> str:
    if pkg_name in ("vlc", "mpv", "gimp", "obs-studio", "btop", "htop"):
        return {
            "vlc": "VLC Media Player",
            "mpv": "mpv Media Player",
            "gimp": "GIMP",
            "obs-studio": "OBS Studio",
            "btop": "btop++",
            "htop": "htop",
        }[pkg_name]
    return pkg_name


def build_pacman_store_apps(
    search_rows: list[dict],
    installed_map: dict[str, str],
    updates_map: dict[str, str],
    appstream: dict[str, dict] | None = None,
) -> list[StoreApp]:
    """Combine pacman sync rows, installed versions, updates, and AppStream metadata."""
    appstream = appstream or {}
    seen: dict[str, StoreApp] = {}

    for row in search_rows:
        pkg = row["pkg_name"]
        if pkg in seen:
            continue
        meta = appstream.get(pkg) or {}
        inst_ver = installed_map.get(pkg) or row.get("installed_version", "")
        version = row.get("version", "") or inst_ver
        upd_ver = updates_map.get(pkg, "")
        if inst_ver and not upd_ver and version and version != inst_ver:
            upd_ver = version

        summary = meta.get("summary") or row.get("summary") or "Official Arch Linux package"
        category = normalize_category(meta.get("categories", ()), pkg, summary)
        display_name = meta.get("name") or _pretty_pkg_title(pkg)

        seen[pkg] = StoreApp(
            pkg_name=pkg,
            name=display_name,
            summary=summary,
            description=meta.get("description") or summary,
            source="pacman",
            repo=row.get("repo", "extra"),
            category=category,
            version=version,
            installed_version=inst_ver,
            update_version=upd_ver,
            icon_name=meta.get("icon_name") or pkg,
            icon_path=meta.get("icon_path") or "",
            homepage=meta.get("homepage") or "",
            desktop_id=meta.get("desktop_id") or "",
            install_type="pacman",
            status="available",
            appstream_enriched=bool(meta.get("is_desktop") or meta.get("name")),
        )

    return list(seen.values())


def query_pacman_apps(runner=None, appstream: dict[str, dict] | None = None) -> list[StoreApp]:
    runner = runner or _default_runner
    if appstream is None:
        appstream = load_appstream_catalog()

    rc_q, out_q, _ = runner(["pacman", "-Q"], timeout=8.0)
    installed_map = parse_pacman_q(out_q) if rc_q == 0 else {}

    rc_qu, out_qu, _ = runner(["pacman", "-Qu"], timeout=8.0)
    updates_map = parse_pacman_qu(out_qu) if rc_qu in (0, 1) else {}

    rc_ss, out_ss, _ = runner(["pacman", "-Ss"], timeout=20.0)
    search_rows = parse_pacman_search(out_ss) if rc_ss == 0 else []

    apps = build_pacman_store_apps(search_rows, installed_map, updates_map, appstream)
    known = {a.pkg_name for a in apps}

    # Ensure locally installed packages appear in the Installed tab even if sync DB is empty.
    for pkg, ver in sorted(installed_map.items()):
        if pkg in known:
            continue
        meta = appstream.get(pkg) or {}
        summary = meta.get("summary") or "Installed local package"
        apps.append(
            StoreApp(
                pkg_name=pkg,
                name=meta.get("name") or _pretty_pkg_title(pkg),
                summary=summary,
                description=meta.get("description") or summary,
                source="pacman",
                repo="local",
                category=normalize_category(meta.get("categories", ()), pkg, summary),
                version=ver,
                installed_version=ver,
                update_version=updates_map.get(pkg, ""),
                icon_name=meta.get("icon_name") or pkg,
                icon_path=meta.get("icon_path") or "",
                homepage=meta.get("homepage") or "",
                desktop_id=meta.get("desktop_id") or "",
                install_type="pacman",
                status="available",
                appstream_enriched=bool(meta.get("is_desktop") or meta.get("name")),
            )
        )
    return apps


def query_pacman_details(pkg_name: str, installed: bool = False, runner=None) -> dict[str, str]:
    validate_package_name(pkg_name)
    runner = runner or _default_runner
    flag = "-Qi" if installed else "-Si"
    rc, out, _ = runner(["pacman", flag, "--", pkg_name], timeout=6.0)
    if rc != 0 and installed:
        rc, out, _ = runner(["pacman", "-Si", "--", pkg_name], timeout=6.0)
    records = parse_pacman_info(out) if rc == 0 else []
    return records[0] if records else {}


def parse_soopr_catalog(raw) -> list[dict]:
    """Validate and normalize `defaults/soopy/catalog.json` or remote catalog JSON."""
    data = json.loads(raw) if isinstance(raw, (str, bytes, bytearray)) else raw
    if isinstance(data, dict):
        items = data.get("apps")
    elif isinstance(data, list):
        items = data
    else:
        raise ValueError("Catalog root must be a JSON object or list.")
    if not isinstance(items, list):
        raise ValueError("Catalog JSON missing 'apps' array.")

    validated = []
    seen = set()
    for entry in items:
        if not isinstance(entry, dict):
            continue
        item_id = entry.get("id", "")
        if not isinstance(item_id, str) or not CATALOG_ID_RE.fullmatch(item_id) or item_id in seen:
            continue
        name = str(entry.get("name") or item_id).strip()
        summary = str(entry.get("summary") or "").strip()
        install_type = str(entry.get("install_type") or "binary").strip()
        status = str(entry.get("status") or "available").strip()
        if install_type not in ("binary", "tarball", "theme", "meta"):
            continue
        if status not in ("available", "coming_soon"):
            continue
        sha256 = str(entry.get("sha256") or "").strip().lower()
        if status == "available" and sha256 and not SHA256_RE.fullmatch(sha256):
            continue
        seen.add(item_id)
        validated.append({
            "id": item_id,
            "name": name,
            "summary": summary or "Soopr ecosystem module",
            "description": str(entry.get("description") or summary or "").strip(),
            "category": normalize_category(entry.get("category", "Utilities"), item_id, summary),
            "version": str(entry.get("version") or soopr_version.UNKNOWN).strip(),
            "size_label": str(entry.get("size_label") or "").strip(),
            "icon": str(entry.get("icon") or "soopy").strip(),
            "download_url": str(entry.get("download_url") or "").strip(),
            "sha256": sha256,
            "install_type": install_type,
            "status": status,
            "bundled": bool(entry.get("bundled", False)),
            "homepage": str(entry.get("homepage") or "").strip(),
        })
    return validated


def _write_json_atomic(dest: Path, payload, mode: int = 0o600) -> None:
    import tempfile
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile("w", encoding="utf-8", dir=dest.parent, delete=False) as tmp:
        try:
            json.dump(payload, tmp, ensure_ascii=False, indent=2)
            tmp.write("\n")
            tmp.flush()
            os.fchmod(tmp.fileno(), mode)
            os.fsync(tmp.fileno())
            os.replace(tmp.name, dest)
        finally:
            Path(tmp.name).unlink(missing_ok=True)


def load_installed_soopr_state(state_path: Path) -> dict[str, dict]:
    try:
        raw = json.loads(state_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    if not isinstance(raw, dict):
        return {}
    items = raw.get("items")
    if not isinstance(items, dict):
        return {}
    cleaned = {}
    for key, val in items.items():
        if isinstance(key, str) and CATALOG_ID_RE.fullmatch(key) and isinstance(val, dict):
            cleaned[key] = val
    return cleaned


def save_installed_soopr_state(state_path: Path, items: dict[str, dict]) -> None:
    _write_json_atomic(state_path, {"version": 1, "items": items}, mode=0o600)


# Standalone distribution is inactive. Discover launchable utilities from
# the installation and existing local receipts, never cached discovery data.
BUNDLED_UTILITIES = {
    "soopr-files": ("Soopr Files", "File manager", "System"),
    "soopr-settings": ("Soopr Settings", "Desktop preferences", "System"),
    "soopr-monitor": ("System Monitor", "Resource usage and processes", "System"),
    "soopr-clock": ("Soopr Clock", "Clock and timers", "Utilities"),
    "soopr-wallpaper-picker": ("Wallpaper Picker", "Choose a wallpaper", "Utilities"),
}


# A distribution may also register the desktop or one of its components
# with Pacman. Such a record must not expose a second path to Remove.
SESSION_PACKAGES = frozenset(BUNDLED_UTILITIES) | {
    "soopr", "sooprde", "sooprwm", "sooprctl", "sooprtheme", "soopr-lock",
    "soopr-launcher", "soopr-panel", "soopr-greeter", "soopr-quick-settings",
    "xdg-desktop-portal-soopr",
}


def installed_utilities(paths: SooprStorePaths, *, detect_system=False) -> list[StoreApp]:
    receipts = load_installed_soopr_state(paths.installed_state)
    apps = []
    installed_release = None
    for pkg in sorted(BUNDLED_UTILITIES.keys() | receipts.keys()):
        receipt = receipts.get(pkg, {})
        if receipt.get("install_type") in ("theme", "meta"):
            continue
        # A local archive may have installed an executable with a different
        # name. Only accept launchers directly under the user's bin directory.
        files = receipt.get("files")
        candidates = [paths.bin_dir / pkg]
        if isinstance(files, list) and pkg not in BUNDLED_UTILITIES:
            candidates.extend(Path(f) for f in files if isinstance(f, str)
                              and Path(f).parent == paths.bin_dir)
        binary = next((p for p in candidates if p.is_file() and os.access(p, os.X_OK)), None)
        if binary is None and not (detect_system and shutil.which(pkg)):
            continue
        name, summary, category = BUNDLED_UTILITIES.get(pkg, (
            receipt.get("name") or pkg, receipt.get("summary") or "Installed Soopr utility",
            receipt.get("category") or "Utilities"))
        if pkg in BUNDLED_UTILITIES and installed_release is None:
            installed_release = soopr_version.installed_version()
        version = str(receipt.get("version") or
                      (installed_release if pkg in BUNDLED_UTILITIES else soopr_version.UNKNOWN))
        apps.append(StoreApp(pkg, str(name), str(summary), "soopr", category=str(category),
                             version=version, installed_version=version, icon_name=pkg,
                             install_type="bundled" if pkg in BUNDLED_UTILITIES else "local",
                             extra={"executable": binary.name if binary else pkg}))
    return apps


def compute_sha256(file_path: Path) -> str:
    import hashlib
    digest = hashlib.sha256()
    with file_path.open("rb") as fh:
        while chunk := fh.read(65536):
            digest.update(chunk)
    return digest.hexdigest()


def verify_sha256_file(file_path: Path, expected_sha256: str) -> str:
    if not isinstance(expected_sha256, str) or not SHA256_RE.fullmatch(expected_sha256.strip()):
        raise ChecksumError("Missing or malformed expected SHA256 checksum.")
    expected = expected_sha256.strip().lower()
    actual = compute_sha256(file_path).lower()
    if actual != expected:
        raise ChecksumError(
            f"SHA256 verification failed: expected {expected[:12]}…, got {actual[:12]}…"
        )
    return actual


def _is_within(child: Path, parent: Path) -> bool:
    try:
        child.resolve().relative_to(parent.resolve())
        return True
    except ValueError:
        return False


def _extract_safe_tarball(archive_path: Path, dest_dir: Path) -> list[Path]:
    """Safely extract .tar / .tar.gz / .tar.xz / .tar.zst rejecting traversal & unsafe members."""
    import tarfile
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest_resolved = dest_dir.resolve()
    created: list[Path] = []

    def extract_from_tar(tf: tarfile.TarFile):
        for member in tf.getmembers():
            rel = Path(member.name)
            if rel.is_absolute() or ".." in rel.parts or not rel.parts:
                raise ValueError(f"Unsafe archive path in tarball: {member.name!r}")
            if member.issym() or member.islnk() or member.isdev() or member.isfifo():
                raise ValueError(f"Rejected special/link tar member: {member.name!r}")
            target = (dest_resolved / rel).resolve()
            if target != dest_resolved and dest_resolved not in target.parents:
                raise ValueError(f"Archive member escapes target directory: {member.name!r}")
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
            elif member.isfile():
                target.parent.mkdir(parents=True, exist_ok=True)
                src = tf.extractfile(member)
                if src is None:
                    continue
                with src, target.open("wb") as out:
                    shutil.copyfileobj(src, out)
                mode = 0o755 if (member.mode & 0o111) else 0o644
                target.chmod(mode)
                created.append(target)

    if archive_path.name.endswith(".tar.zst") or archive_path.suffix == ".zst":
        zstd = shutil.which("zstd")
        if not zstd:
            raise RuntimeError("zstd is required to extract .tar.zst packages.")
        proc = subprocess.run(
            [zstd, "-dc", "--", str(archive_path)],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            check=False,
            timeout=60,
        )
        if proc.returncode != 0:
            raise RuntimeError(proc.stderr.decode("utf-8", errors="replace").strip() or "zstd decompression failed")
        with tarfile.open(fileobj=io.BytesIO(proc.stdout), mode="r:*") as tf:
            extract_from_tar(tf)
    else:
        with tarfile.open(archive_path, mode="r:*") as tf:
            extract_from_tar(tf)
    return created


def install_soopr_app(
    app: StoreApp,
    paths: SooprStorePaths | None = None,
    *,
    allow_file_url: bool = False,
) -> dict:
    """Offline artifact verification for local fixtures only."""
    from datetime import datetime, timezone
    import tempfile
    import tomllib
    import urllib.parse

    if not allow_file_url or urllib.parse.urlparse(app.download_url).scheme != "file":
        raise ValueError("Remote Soopr installations are disabled.")
    paths = paths or default_store_paths()
    pkg_id = validate_catalog_id(app.pkg_name)
    if app.status != "available":
        raise ValueError(f"'{app.name}' is marked as coming soon and cannot be installed yet.")
    if not app.download_url:
        raise ValueError(f"'{app.name}' has no download URL configured.")
    if not SHA256_RE.fullmatch((app.sha256 or "").strip()):
        raise ChecksumError(f"Refusing to install '{app.name}' without a valid SHA256 checksum.")

    paths.bin_dir.mkdir(parents=True, exist_ok=True)
    paths.data_dir.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory() as tmp_dir:
        tmp_root = Path(tmp_dir)
        url_name = Path(urllib.parse.urlparse(app.download_url).path).name or pkg_id
        safe_name = re.sub(r"[^A-Za-z0-9._+-]", "_", url_name)
        staged = tmp_root / safe_name

        src = Path(urllib.parse.unquote(urllib.parse.urlparse(app.download_url).path))
        shutil.copyfile(src, staged)
        verified_sha = verify_sha256_file(staged, app.sha256)

        installed_files: list[str] = []
        if app.install_type == "binary":
            target = paths.bin_dir / pkg_id
            tmp_target = paths.bin_dir / f".{pkg_id}.tmp.{os.getpid()}"
            shutil.copyfile(staged, tmp_target)
            tmp_target.chmod(0o755)
            os.replace(tmp_target, target)
            installed_files.append(str(target))
        elif app.install_type == "theme":
            tomllib.loads(staged.read_text(encoding="utf-8"))
            themes_dir = paths.data_dir / "themes"
            themes_dir.mkdir(parents=True, exist_ok=True)
            target = themes_dir / f"{pkg_id}.toml"
            shutil.copyfile(staged, target)
            target.chmod(0o644)
            installed_files.append(str(target))
        elif app.install_type == "tarball":
            pkg_dir = paths.data_dir / "packages" / pkg_id
            if pkg_dir.exists():
                shutil.rmtree(pkg_dir)
            extracted = _extract_safe_tarball(staged, pkg_dir)
            installed_files.extend(str(p) for p in extracted)
            bin_sub = pkg_dir / "bin"
            if bin_sub.is_dir():
                for exe in sorted(bin_sub.iterdir()):
                    if exe.is_file() and PACKAGE_RE.fullmatch(exe.name) and not exe.name.startswith((".", "-")):
                        dest_exe = paths.bin_dir / exe.name
                        tmp_exe = paths.bin_dir / f".{exe.name}.tmp.{os.getpid()}"
                        shutil.copyfile(exe, tmp_exe)
                        tmp_exe.chmod(0o755)
                        os.replace(tmp_exe, dest_exe)
                        installed_files.append(str(dest_exe))
        elif app.install_type == "meta":
            pkg_dir = paths.data_dir / "packages" / pkg_id
            pkg_dir.mkdir(parents=True, exist_ok=True)
            target = pkg_dir / safe_name
            shutil.copyfile(staged, target)
            target.chmod(0o644)
            installed_files.append(str(target))
        else:
            raise ValueError(f"Unsupported install_type: {app.install_type!r}")

    state = load_installed_soopr_state(paths.installed_state)
    # Clean up stale files from a previous install/upgrade of the same ID if no longer present.
    prev_files = set(state.get(pkg_id, {}).get("files", ())) - set(installed_files)
    for old_file in prev_files:
        old_path = Path(old_file)
        if not old_path.is_symlink() and (
            _is_within(old_path, paths.bin_dir) or _is_within(old_path, paths.data_dir)
        ):
            old_path.unlink(missing_ok=True)

    record = {
        "id": pkg_id,
        "name": app.name,
        "summary": app.summary,
        "category": app.category,
        "version": app.version,
        "icon": app.icon_name,
        "install_type": app.install_type,
        "sha256": verified_sha,
        "homepage": app.homepage,
        "installed_at": datetime.now(timezone.utc).isoformat(),
        "files": installed_files,
    }
    state[pkg_id] = record
    save_installed_soopr_state(paths.installed_state, state)
    return record


def remove_soopr_app(pkg_id: str, paths: SooprStorePaths | None = None) -> list[str]:
    """Remove a locally installed Soopr ecosystem item and update soopy-installed.json."""
    paths = paths or default_store_paths()
    pkg_id = validate_catalog_id(pkg_id)
    state = load_installed_soopr_state(paths.installed_state)
    record = state.get(pkg_id)
    if not record:
        raise ValueError(f"Soopr package '{pkg_id}' is not installed.")

    removed: list[str] = []
    for file_str in record.get("files", ()):
        target = Path(file_str)
        parent_ok = (
            _is_within(target.parent, paths.bin_dir)
            or _is_within(target.parent, paths.data_dir)
            or target.parent == paths.bin_dir
            or target.parent == paths.data_dir
        )
        if not parent_ok:
            continue
        if target.exists() and not target.is_dir():
            target.unlink(missing_ok=True)
            removed.append(str(target))

    pkg_dir = paths.data_dir / "packages" / pkg_id
    if pkg_dir.is_dir() and not pkg_dir.is_symlink() and _is_within(pkg_dir, paths.data_dir):
        shutil.rmtree(pkg_dir, ignore_errors=True)

    del state[pkg_id]
    save_installed_soopr_state(paths.installed_state, state)
    return removed


def _search_score(app: StoreApp, query: str) -> tuple | None:
    name_cf = app.name.casefold()
    pkg_cf = app.pkg_name.casefold()
    sum_cf = app.summary.casefold()
    cat_cf = app.category.casefold()

    if not query:
        # Empty query: updates first, then Soopr ecosystem, curated/AppStream GUI apps, installed, alphabetical.
        tier = (
            0 if app.has_update else
            1 if app.source == "soopr" else
            2 if app.pkg_name in CURATED_DESKTOP_PACKAGES else
            3 if app.appstream_enriched else
            4 if app.installed else
            5
        )
        return (tier, name_cf, pkg_cf)

    tokens = [t for t in query.casefold().split() if t]
    haystack = f"{name_cf} {pkg_cf} {sum_cf} {cat_cf} {app.repo.casefold()}"
    if not all(tok in haystack for tok in tokens):
        return None

    q = " ".join(tokens)
    if pkg_cf == q or name_cf == q:
        rank = 0
    elif pkg_cf.startswith(q) or name_cf.startswith(q):
        rank = 1
    elif any(w.startswith(q) for w in re.split(r"[-_.\s]+", f"{name_cf} {pkg_cf}")):
        rank = 2
    elif q in pkg_cf or q in name_cf:
        rank = 3
    else:
        rank = 4

    gui_bonus = 0 if (app.source == "soopr" or app.appstream_enriched or app.pkg_name in CURATED_DESKTOP_PACKAGES) else 1
    return (rank, gui_bonus, len(pkg_cf), name_cf)


def filter_and_rank_apps(
    apps: list[StoreApp],
    *,
    tab: str = "pacman",
    category: str = "All",
    query: str = "",
) -> list[StoreApp]:
    """Filter apps by primary tab, category chip, and search query with deterministic ranking."""
    tab_key = "installed" if tab == "installed" else "pacman"
    cat_key = category or "All"
    q = (query or "").strip()

    scored = []
    for app in apps:
        if tab_key == "pacman" and app.source != "pacman":
            continue
        if tab_key == "installed" and not app.installed:
            continue
        if cat_key != "All" and app.category != cat_key:
            continue
        score = _search_score(app, q)
        if score is not None:
            scored.append((score, app))

    scored.sort(key=lambda pair: pair[0])
    return [app for _score, app in scored]
