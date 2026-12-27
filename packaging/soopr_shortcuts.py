"""Read-only presentation of the compiled keymap and application controllers."""
import json
from pathlib import Path
import re
import shlex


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
            return "Capture", "Screen recording", "Start or stop recording" if args == ["toggle"] else command
        if name == "soopr-screenshot":
            return "Capture", "Screenshot", "Capture " + (" ".join(args) or "screen")
        if name in ("wpctl", "playerctl", "brightnessctl"):
            if name == "wpctl":
                title = ("Mute microphone" if "@DEFAULT_AUDIO_SOURCE@" in args else "Mute sound"
                         if "set-mute" in args else "Raise volume" if command.endswith("+") else "Lower volume")
            elif name == "playerctl":
                title = "Media " + " ".join(args)
            else:
                title = "Increase brightness" if command.endswith("+") else "Decrease brightness"
            group = "Media and system"
        elif name == "sooprctl":
            title = " ".join(args).removeprefix("dispatch ").replace("-", " ").capitalize()
            group = "Windows" if "minimize" in title.lower() else "Desktop"
        elif name in ("soopr-lock", "soopr-panel", "soopr-power", "sooprtheme", "soopr-wallpaper-picker"):
            group = "Desktop"
            if name == "sooprtheme":
                title = "Cycle wallpaper" if "--wallpaper" in args else "Theme"
            if name == "soopr-panel" and "swaync" in args:
                title = "Notification center"
        elif name == "sh" and "-c" in args:
            title = next((label for hint, label in (("firefox", "Web browser"), ("codium", "Code editor"),
                          ("waybar", "Toggle Waybar"), ("sooprtheme", "Choose theme")) if hint in command),
                         "Shell command")
        return group, title or "Run command", command
    title = re.sub(r"(?<!^)([A-Z])", r" \1", kind).capitalize()
    group = ("Workspaces" if "Workspace" in kind or "Special" in kind
             else "Session" if kind in ("Exit", "ReloadConfig", "Submap") else "Windows")
    if isinstance(value, dict) and "follow" in value:
        value = f"{value.get('index', value.get('name'))} · " + ("follow window" if value["follow"] else "stay here")
    elif kind == "Resize":
        value = f"Width {value['dx']:+g} px · height {value['dy']:+g} px"
    detail = {"ToggleSticky": "Show on every workspace", "ToggleAlwaysOnTop": "Keep above other windows",
              "FocusNext": "Cycle through windows", "Exit": "End the session",
              "ReloadConfig": "Read compositor settings again", "CloseActive": "Close the focused window",
              "ToggleFloating": "Switch between floating and tiled", "ToggleFullscreen": "Enter or leave fullscreen"}
    return group, title, detail.get(kind, str(value) if value is not None else "Focused window")


def rows(bindings, defaults):
    seen, actions, triggers = set(), set(), {}
    for entry in bindings:
        if "internal" in entry["action"]:
            title = entry["action"]["internal"]
            yield "Global · Compositor", title, entry["chord"], {
                "Switch virtual terminal": "On a TTY, also via XF86Switch_VT_1–12",
                "Release input grabs": "Release pointer confinement and shortcut inhibition",
                "Dismiss menu or preview": "When a compositor menu or preview is open",
            }.get(title, "")
            continue
        flags = entry["flags"]
        key = entry["submap"], entry["chord"], flags["on_release"]
        action = json.dumps(entry["action"], sort_keys=True)
        if (key, action) in seen:
            continue
        seen.add((key, action))
        actions.add(action)
        triggers.setdefault(key, []).append(entry)
    for (submap, chord, release), entries in triggers.items():
        for index, item in enumerate(entries):
            group, title, detail = describe(item["action"])
            hints = [detail]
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
            yield "Global · " + group, title, chord, " · ".join(hints)
    for item in defaults:
        if "internal" in item["action"]:
            continue
        action = json.dumps(item["action"], sort_keys=True)
        if action not in actions:
            actions.add(action)
            _, title, detail = describe(item["action"])
            yield "Unbound · shipped actions", title, "Unbound", detail
    for app, keys in LOCAL.items():
        for chord, title in keys.items():
            yield "Local · " + app, title, chord, ""


def matches(query, row):
    text = " ".join(row).casefold()
    compact = re.sub(r"\s*\+\s*", "+", query.casefold())
    return all(term in text for term in compact.split())
