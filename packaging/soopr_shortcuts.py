"""Read-only presentation of the compiled keymap and application controllers."""
import json
from pathlib import Path
import re
import shlex
from itertools import groupby
from typing import NamedTuple


# Local GTK controllers have no compositor bindings. Keep their scope explicit.
LOCAL = {
    "Files": {
        "Ctrl+Shift+N": "Create a folder", "Ctrl+L": "Edit location",
        "Ctrl+F": "Toggle search", "Ctrl+H": "Show or hide hidden files",
        "Ctrl+R / F5": "Reload folder", "Ctrl+A": "Select all",
        "Ctrl+C": "Copy", "Ctrl+X": "Cut", "Ctrl+V": "Paste", "Ctrl+D": "Duplicate",
        "Ctrl+I / Alt+Enter": "Show properties", "Ctrl+Q / Ctrl+W": "Close window",
        "Alt+Left / Backspace": "Go back", "Alt+Right": "Go forward", "Alt+Up": "Parent folder",
        "F2": "Rename", "Enter": "Open selection or confirm", "Delete": "Move to Trash",
        "Shift+Delete": "Delete permanently", "Arrows / Home / End": "Navigate items",
        "Shift+Arrows / Home / End": "Extend selection", "Escape": "Cancel or clear selection",
    },
    "Launcher": {"Left / Right": "Change page with empty search", "Enter": "Open first result",
                 "Escape": "Dismiss menu or launcher"},
    "Spotlight and Clipboard": {"Up / Down": "Select result", "Enter": "Use result",
                                "Escape": "Close popup"},
    "Clipboard": {"Delete": "Remove selected item"},
    "Soopy": {"Ctrl+F / /": "Focus search", "Escape": "Dismiss search or panel"},
    "Clock": {"Left / Right": "Switch calendar and clock"},
    "Power menu": {"L": "Lock", "H": "Hibernate", "R": "Reboot", "S": "Shut down",
                   "Arrows": "Move focus"},
    "Login": {"Escape": "Cancel authentication or clear prompt", "Enter": "Submit prompt",
              "Up / Down / Tab / Shift+Tab": "Navigate power menu", "Enter / Space": "Choose power action",
              "F10 / F11 / F12": "Mute, lower or raise volume",
              "XF86AudioMute / LowerVolume / RaiseVolume": "Control sound",
              "XF86MonBrightnessUp / Down": "Adjust brightness"},
    "Settings, Monitor, Clock, Power, Quick Settings, Dock and Wallpaper Picker": {
        "Escape": "Close the current panel or dialog"},
}


def describe(action):
    kind, value = (action, None) if isinstance(action, str) else next(iter(action.items()))
    if kind == "Spawn":
        if not value:
            return "Applications", "Empty command", "No program configured"
        program, *args = value
        name = Path(program).name
        command = shlex.join(value)
        title = name.removeprefix("soopr-").replace("-", " ").title()
        group = "Applications"
        if name == "soopr-record":
            return "Capture", "Screen recording", "Start or stop recording" if args == ["toggle"] else "Record the screen"
        if name == "soopr-screenshot":
            modes = {"region": "Select a region", "window": "Capture a window"}
            return "Capture", "Screenshot", modes.get(next(iter(args), ""), "Capture the screen")
        if name in ("wpctl", "playerctl", "brightnessctl"):
            if name == "wpctl":
                title = ("Mute microphone" if "@DEFAULT_AUDIO_SOURCE@" in args else "Mute sound"
                         if "set-mute" in args else "Raise volume" if command.endswith("+") else "Lower volume")
            elif name == "playerctl":
                title = "Media " + (args[0].replace("-", " ") if args else "control")
            else:
                title = "Increase brightness" if command.endswith("+") else "Decrease brightness"
            group = "Media and system"
        elif name == "sooprctl":
            title = ("Minimize focused window" if args == ["dispatch", "minimize-focused"]
                     else "Compositor command")
            group = "Windows" if "minimize" in title.lower() else "Desktop"
        elif name in ("soopr-lock", "soopr-panel", "soopr-power", "sooprtheme", "soopr-wallpaper-picker"):
            group = "Desktop"
            if name == "soopr-lock":
                title = "Lock screen"
            if name == "sooprtheme":
                title = "Cycle wallpaper" if "--wallpaper" in args else "Theme"
            if name == "soopr-panel" and "swaync" in args:
                title = "Notification center"
        elif name == "sh" and "-c" in args:
            title = next((label for hint, label in (("firefox", "Web browser"), ("codium", "Code editor"),
                          ("waybar", "Toggle Waybar"), ("sooprtheme", "Choose theme")) if hint in command),
                         "Shell command")
        return group, title or "Run command", ""
    title = re.sub(r"(?<!^)([A-Z])", r" \1", kind).capitalize()
    group = ("Workspaces" if "Workspace" in kind or "Special" in kind
             else "Session" if kind in ("Exit", "ReloadConfig", "Submap") else "Windows")
    if kind == "Workspace":
        return group, "Switch workspace", f"Workspace {value}"
    if kind == "ToggleSpecial":
        return group, "Toggle special workspace", value
    if kind in ("MoveToWorkspace", "MoveToSpecial"):
        target = "workspace" if kind == "MoveToWorkspace" else "special workspace"
        destination = value.get("index", value.get("name"))
        behavior = "Follow the window" if value["follow"] else "Stay on this workspace"
        return group, f"Move window to {target}", f"Workspace {destination} · {behavior}"
    if kind in ("Focus", "Swap"):
        return group, "Focus window" if kind == "Focus" else "Swap windows", value
    if kind == "Resize":
        title = "Resize window"
        value = f"Width {value['dx']:+g} px · height {value['dy']:+g} px"
    detail = {"ToggleSticky": "Show on every workspace", "ToggleAlwaysOnTop": "Keep above other windows",
              "FocusNext": "Cycle through windows", "Exit": "End the session",
              "ReloadConfig": "Read compositor settings again", "CloseActive": "Close the focused window",
              "ToggleFloating": "Switch between floating and tiled", "ToggleFullscreen": "Enter or leave fullscreen"}
    return group, title, detail.get(kind, str(value) if value is not None else "Focused window")


class Row(NamedTuple):
    group: str
    title: str
    chord: str
    detail: str = ""
    tooltip: str = ""
    aliases: str = ""


def command(action):
    return shlex.join(action["Spawn"]) if isinstance(action, dict) and "Spawn" in action else ""


DIRECTIONS = ("Left", "Right", "Up", "Down")
VIM = ("H", "L", "K", "J")


def family(action, key):
    """Only group conventional one-to-one mappings. Keep remaps explicit."""
    if not isinstance(action, dict):
        return None
    kind, value = next(iter(action.items()))
    if kind in ("Workspace", "MoveToWorkspace") and re.fullmatch("[0-9]", key):
        index = value if kind == "Workspace" else value["index"]
        if index == (int(key) or 10):
            return kind, None if kind == "Workspace" else value["follow"]
    if key in DIRECTIONS or key in VIM:
        keys = DIRECTIONS if key in DIRECTIONS else VIM
        direction = DIRECTIONS[keys.index(key)]
        if kind in ("Focus", "Swap") and value == direction:
            return kind, keys
        if kind == "Resize":
            dx, dy = value["dx"], value["dy"]
            step = abs(dx) + abs(dy)
            if step and (dx, dy) == {"Left": (-step, 0), "Right": (step, 0),
                                     "Up": (0, -step), "Down": (0, step)}[direction]:
                return kind, keys, step
    return None


def grouped(signature, prefix, hints, members):
    if signature[0] in ("Workspace", "MoveToWorkspace"):
        # Split at every gap. Zero represents ten, so only put it at
        # the start of a range when the entire decimal set is present.
        digits = sorted(map(int, members))
        if len(digits) < 10 and digits[0] == 0:
            yield members["0"]
            digits.pop(0)
        for _, run in groupby(enumerate(digits), lambda pair: pair[1] - pair[0]):
            keys = [str(digit) for _, digit in run]
            if len(keys) < 3:
                yield from (members[k] for k in keys)
                continue
            note = "0 selects Workspace 10" if "0" in keys else f"Workspaces {keys[0]}–{keys[-1]}"
            if signature[1] is not None:
                note += " · Follow the window" if signature[1] else " · Stay on this workspace"
            yield combine(prefix, f"{keys[0]}–{keys[-1]}", note, hints, [members[k] for k in keys])
    else:
        keys = [key for key in signature[1] if key in members]
        if len(keys) == 1:
            yield from members.values()
            return
        note = " / ".join(DIRECTIONS[signature[1].index(k)] for k in keys) if signature[1] == VIM else ""
        if signature[0] == "Resize":
            note = f"{signature[2]:g} px per step" + (" · " + note if note else "")
        yield combine(prefix, " / ".join(keys), note, hints, [members[k] for k in keys])


def combine(prefix, keys, note, hints, items):
    aliases = " ".join(f"{item.chord} {item.detail}" for item in items)
    return Row(items[0].group, items[0].title, prefix + keys,
               " · ".join(filter(None, (note, *hints))), aliases=aliases)


def rows(bindings, defaults):
    seen, actions, triggers = set(), set(), {}
    for entry in bindings:
        if "internal" in entry["action"]:
            title = entry["action"]["internal"]
            yield Row("Global · Compositor", title, entry["chord"], {
                "Switch virtual terminal": "On a TTY, also via XF86Switch_VT_1–12",
                "Release input grabs": "Release pointer confinement and shortcut inhibition",
                "Dismiss menu or preview": "When a compositor menu or preview is open",
            }.get(title, ""))
            continue
        flags = entry["flags"]
        key = entry["submap"], entry["chord"], flags["on_release"]
        action = json.dumps(entry["action"], sort_keys=True)
        if (key, action) in seen:
            continue
        seen.add((key, action))
        actions.add(action)
        triggers.setdefault(key, []).append(entry)
    families, alternatives = {}, {}
    for (submap, chord, release), entries in triggers.items():
        for index, item in enumerate(entries):
            group, title, detail = describe(item["action"])
            hints = []
            if chord.endswith("Print"):
                hints.append("Also SysRq or selective screenshot key when unused")
            if chord.endswith(("Num_Lock", "code:69")):
                hints.append("Num Lock is passed through")
            if submap != "default":
                hints.append("Submap " + submap)
            if release:
                hints.append("On release")
            if item["flags"]["repeat"]:
                hints.append("Repeats")
            if item["flags"]["locked"]:
                hints.append("Also when locked")
            if len(entries) > 1:
                hints.append("Conflict · later binding" if index else "Conflict · first match")
            row = Row("Global · " + group, title, chord, " · ".join(filter(None, (detail, *hints))),
                      command(item["action"]))
            mods, separator, key = chord.rpartition("+")
            signature = family(item["action"], key)
            if len(entries) == 1 and signature:
                families.setdefault((signature, mods + separator, tuple(hints)), {})[key] = row
            elif len(entries) == 1 and (row.tooltip or isinstance(item["action"], str)):
                # Different arguments can produce the same display name.
                # Only merge identical actions with identical scope and hints.
                action = json.dumps(item["action"], sort_keys=True)
                alternatives.setdefault((action, submap, row.detail), []).append(row)
            else:
                yield row
    for items in alternatives.values():
        yield items[0]._replace(chord=" / ".join(item.chord for item in items))
    for (signature, prefix, hints), members in families.items():
        yield from grouped(signature, prefix, hints, members)
    for item in defaults:
        if "internal" in item["action"]:
            continue
        action = json.dumps(item["action"], sort_keys=True)
        if action not in actions:
            actions.add(action)
            _, title, detail = describe(item["action"])
            yield Row("Unbound · shipped actions", title, "Unbound", detail, command(item["action"]))
    for app, keys in LOCAL.items():
        for chord, title in keys.items():
            yield Row("Local · " + app, title, chord)


def matches(query, row):
    text = re.sub(r"\s*\+\s*", "+", " ".join(row).casefold())
    compact = re.sub(r"\s*\+\s*", "+", query.casefold())
    return all((re.search(r"(?<![\w+])" + re.escape(term) + r"(?!\w)", text)
                if "+" in term or term.isdecimal() else term in text) for term in compact.split())
