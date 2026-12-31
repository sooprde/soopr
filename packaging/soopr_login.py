"""Shared in-surface GTK controls for ext-session-lock and greetd."""
from datetime import datetime
import json
import os
from pathlib import Path
import subprocess
import threading
import tomllib

import soopr_ui as ui
from soopr_ui import Gdk, GLib, Gtk

# Neutral sooprtheme tokens for a system account without a user theme cache.
PRESETS = {
    "dark": ("#0b0b0c", "#ced9e3", "#a0b8cf", "#ff96a6", .55),
    "light": ("#f7f7f8", "#2e363e", "#3c5a77", "#812238", .55),
    "catppuccin-mocha": ("#11111b", "#cdd6f4", "#cba6f7", "#ff99b5", .55),
    "catppuccin-latte": ("#f7f8fc", "#4c4f69", "#8839ef", "#d20f39", .55),
}
POWER = {"Hibernate": "hibernate", "Reboot": "reboot", "Shutdown": "poweroff"}
CSS = """
window.login, .login > decoration {
    margin: 0; background: transparent; border: none; box-shadow: none; border-radius: 0;
}
.login { font-family: Inter, sans-serif; font-size: 15px; }
.login .veil { background: alpha(@window_bg_color, .26); }
.login .headline { color: @window_fg_color; text-shadow: 0 2px 10px rgba(0,0,0,.35); }
.login .time { font-size: 78px; font-weight: 700; letter-spacing: -3px; }
.login .date { font-size: 18px; font-weight: 500; margin-bottom: 26px; }
.login .power-card, .login entry {
    background: @soopr_panel_bg; border: 1px solid @soopr_panel_border;
    box-shadow: 0 5px 18px rgba(0,0,0,.12);
}
.login entry {
    color: @window_fg_color; padding: 7px 20px;
    min-height: 34px; border-radius: 28px; outline: none;
}
.login entry text, .login entry placeholder {
    color: @window_fg_color; caret-color: @window_fg_color;
}
.login entry placeholder { opacity: .78; }
.login entry:focus-within { border-color: @accent_bg_color; }
.login entry.invalid { border-color: @error_color; box-shadow: 0 0 6px alpha(@error_color,.35); }
.login .feedback { font-size: 13px; }
.login .failure { color: @error_color; }
.login .power-card { padding: 7px; border-radius: 20px; min-width: 178px;
    transform: translateY(9px); transition: transform 170ms ease-out; }
.login .power-card.open { transform: translateY(0); }
.login button.power-trigger, .login button.power-row {
    border-radius: 24px; padding: 0; background: transparent;
    transition: background-color 140ms ease-out;
}
.login button.power-trigger {
    background: @soopr_panel_bg; border: 1px solid @soopr_panel_border;
    min-width: 48px; min-height: 48px; box-shadow: 0 4px 16px rgba(0,0,0,.10);
}
.login button.power-row { padding: 0 14px; min-height: 42px; border-radius: 14px; }
.login button.power-row:hover, .login button.power-row:focus {
    background: alpha(@window_fg_color, .15);
}
.login button.power-trigger:hover, .login button.power-trigger:focus-visible,
.login button.power-trigger.open, .login button.power-row:active {
    background: mix(@soopr_panel_bg, @accent_bg_color, .32);
}
"""


def system_config():
    for path in (os.getenv("SOOPR_GREETER_CONFIG", "/etc/soopr/greeter.toml"),
                 "/usr/local/share/soopr/defaults/soopr.toml"):
        try:
            return tomllib.loads(Path(path).read_text())
        except (OSError, ValueError):
            continue
    return {}


def wallpaper(config, locked=False):
    root = Path(__file__).resolve().parent.parent
    candidates = []
    if locked:
        try:
            state = json.loads(ui.THEME.with_name("state.json").read_text())
            candidates.append(state.get("poster") or state.get("wallpaper"))
        except (OSError, ValueError, AttributeError):
            pass
    candidates.append(config.get("wallpaper"))
    for name in ("soopr-cyan-current-4k.png", "abstract_blured.jpg"):
        candidates.extend((root / "share/soopr/wallpapers" / name,
                           root / "assets/wallpaper" / name,
                           Path("/usr/local/share/soopr/wallpapers") / name))
    for value in candidates:
        if isinstance(value, (str, Path)):
            path = Path(value)
            if path.is_absolute() and path.is_file() and os.access(path, os.R_OK):
                return str(path)
    return None


def palette(theme, preset=None):
    name = preset or theme.get("preset")
    bg, fg, accent, error, default = PRESETS.get(str(name), PRESETS["dark"])
    if theme.get("surface_style") == "solid":
        default = 1.
    elif theme.get("surface_style") == "frosted":
        default = .80 if name in ("light", "catppuccin-latte") else .74
    opacity = theme.get("surface_opacity", theme.get("glass_opacity", default))
    try:
        opacity = float(opacity[:-1]) / 100 if str(opacity).endswith("%") else float(opacity)
    except (TypeError, ValueError):
        opacity = default
    return f"""
@define-color window_bg_color {bg};
@define-color window_fg_color {fg};
@define-color accent_bg_color {accent};
@define-color error_color {error};
@define-color soopr_panel_bg alpha(@window_bg_color, {min(1, max(.25, opacity))});
@define-color soopr_panel_border alpha(@window_fg_color, .19);
"""


def can_hibernate():
    try:
        reply = subprocess.run(["busctl", "--system", "call", "org.freedesktop.login1",
                                "/org/freedesktop/login1", "org.freedesktop.login1.Manager",
                                "CanHibernate"], capture_output=True, text=True, timeout=2, check=True)
        return reply.stdout.strip() in ('s "yes"', 's "challenge"')
    except (OSError, subprocess.SubprocessError):
        return False


def disk_swap(path=Path("/proc/swaps")):
    try:
        return any(fields and "zram" not in fields[0] for fields in
                   (line.split() for line in path.read_text().splitlines()[1:]))
    except OSError:
        return False


def work(task, deliver):
    def run():
        result = task()
        GLib.idle_add(deliver, result)
    threading.Thread(target=run, daemon=True).start()


class PowerMenu:
    """An overlay inside the protected surface, never a separate desktop window."""
    def __init__(self, window, overlay, preview):
        self.window, self.preview = window, preview
        self.trigger = ui.button(child=ui.vector("Shutdown", 23), halign=Gtk.Align.END,
                                 css_classes=["power-trigger"], tooltip_text="Power")
        self.trigger.set_focus_on_click(False)
        self.trigger.connect("clicked", lambda *_: self.show(not self.open))
        self.card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, css_classes=["glass", "power-card"])
        self.rows = {}
        for name in POWER:
            content = Gtk.Box(spacing=14)
            content.append(ui.vector(name, 20))
            content.append(Gtk.Label(label=name))
            row = ui.button(child=content, css_classes=["power-row"])
            row.connect("clicked", lambda _, action=name: self.activate(action))
            self.card.append(row)
            self.rows[name] = row
        self.status = Gtk.Label(visible=False, wrap=True, max_width_chars=22, css_classes=["feedback"])
        self.card.append(self.status)
        self.reveal = Gtk.Revealer(transition_type=Gtk.RevealerTransitionType.CROSSFADE,
                                   transition_duration=170, child=self.card)
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12, halign=Gtk.Align.END,
                      valign=Gtk.Align.END, margin_end=28, margin_bottom=28)
        box.append(self.reveal)
        box.append(self.trigger)
        overlay.add_overlay(box)
        self.show(False)
        keys = Gtk.EventControllerKey(propagation_phase=Gtk.PropagationPhase.CAPTURE)
        keys.connect("key-pressed", lambda _, key, *_args: self.key(key))
        window.add_controller(keys)
        click = Gtk.GestureClick(propagation_phase=Gtk.PropagationPhase.CAPTURE, button=0)
        click.connect("pressed", lambda _, n, x, y: self.dismiss(window.pick(x, y, Gtk.PickFlags.DEFAULT)))
        window.add_controller(click)
        if not preview:
            self.rows["Hibernate"].set_visible(False)
            work(lambda: disk_swap() and can_hibernate(), self.rows["Hibernate"].set_visible)

    def show(self, visible):
        if visible:
            self.previous = self.window.get_focus()
        self.open = visible
        self.reveal.set_reveal_child(visible)
        self.card.set_sensitive(visible)
        for item in (self.card, self.trigger):
            (item.add_css_class if visible else item.remove_css_class)("open")
        if visible:
            self.status.set_visible(False)
            self.available()[0].grab_focus()
        elif getattr(self, "previous", None):
            self.previous.grab_focus()

    def available(self):
        return [row for row in self.rows.values() if row.get_visible()]

    def dismiss(self, target):
        while target:
            if target in (self.trigger, self.card):
                return
            target = target.get_parent()
        if self.open:
            self.show(False)

    def key(self, key):
        if not self.open:
            return False
        rows = self.available()
        focus = self.window.get_focus()
        index = rows.index(focus) if focus in rows else 0
        if key == Gdk.KEY_Escape:
            self.show(False)
        elif key in (Gdk.KEY_Up, Gdk.KEY_Down, Gdk.KEY_Tab, Gdk.KEY_ISO_Left_Tab):
            step = -1 if key in (Gdk.KEY_Up, Gdk.KEY_ISO_Left_Tab) else 1
            rows[(index + step) % len(rows)].grab_focus()
        elif key in (Gdk.KEY_Return, Gdk.KEY_KP_Enter, Gdk.KEY_space) and focus in rows:
            focus.emit("clicked")
        return True

    def activate(self, name):
        if not self.open or not self.rows[name].get_visible():
            return
        if self.preview:
            self.show(False)
            return
        def execute():
            try:
                subprocess.run(["systemctl", POWER[name]], check=True, timeout=20)
                return True
            except (OSError, subprocess.SubprocessError):
                return False

        def done(ok):
            self.card.set_sensitive(self.open)
            if ok:
                self.show(False)
            else:
                self.status.set_text(f"{name} unavailable")
                self.status.set_visible(True)
        if self.card.get_sensitive():
            self.card.set_sensitive(False)
            work(execute, done)


class Backdrop(Gtk.Picture):
    def do_snapshot(self, snapshot):
        snapshot.push_blur(18)
        Gtk.Picture.do_snapshot(self, snapshot)
        snapshot.pop()


def surface(window, config, preview=False, preset=None, locked=False):
    window.add_css_class("login")
    theme = config.get("theme", {})
    tokens = palette(theme if isinstance(theme, dict) else {}, preset)
    if locked and not preset:
        try:
            tokens += ui.THEME.read_text()
        except (OSError, UnicodeError):
            pass
    ui.style(window, tokens + CSS, system=True)
    root = Gtk.Overlay()
    window.set_child(root)
    if preview or locked:
        picture = Backdrop(content_fit=Gtk.ContentFit.COVER, can_shrink=True)
        picture.set_filename(wallpaper(config, locked))
        root.set_child(picture)
    content = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, css_classes=["veil"])
    root.add_overlay(content)
    stack = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, valign=Gtk.Align.CENTER,
                    halign=Gtk.Align.CENTER, vexpand=True)
    content.append(stack)
    clock = Gtk.Label(css_classes=["headline", "time"])
    date = Gtk.Label(css_classes=["headline", "date"])
    stack.append(clock)
    stack.append(date)

    timer = 0

    def tick():
        now = datetime.now()
        for label, fmt in ((clock, "%H:%M"), (date, "%A, %d %B %Y")):
            text = now.strftime(fmt)
            if label.get_text() != text:
                label.set_text(text)
        return GLib.SOURCE_CONTINUE

    def start_clock(*_):
        nonlocal timer
        tick()
        if not timer:
            timer = GLib.timeout_add(1000, tick)

    def stop_clock(*_):
        nonlocal timer
        if timer:
            GLib.source_remove(timer)
            timer = 0

    # The lock backend owns the window's mapping lifecycle. Never depend
    # on a future window map signal to populate the first frame.
    stack.connect("map", start_clock)
    stack.connect("unmap", stop_clock)
    if stack.get_mapped():
        start_clock()
    else:
        tick()
    form = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12, width_request=320)
    stack.append(form)
    return form, PowerMenu(window, root, preview)


class Prompt:
    def __init__(self, form, submit):
        self.entry = Gtk.Entry(buffer=Gtk.PasswordEntryBuffer(), visibility=False, placeholder_text="Password", hexpand=True,
                               input_purpose=Gtk.InputPurpose.PASSWORD, truncate_multiline=True)
        self.entry.connect("activate", lambda *_: submit())
        self.entry.connect("changed", lambda *_: self.feedback(""))
        keys = Gtk.EventControllerKey(propagation_phase=Gtk.PropagationPhase.CAPTURE)
        keys.connect("key-pressed", self.keypad)
        self.entry.add_controller(keys)
        form.append(self.entry)
        # Reserve one line so a failed attempt never shifts the inputs.
        self.status = Gtk.Label(wrap=True, max_width_chars=34, css_classes=["feedback"])
        form.append(self.status)

    def keypad(self, _controller, key, _code, modifiers):
        if modifiers & (Gdk.ModifierType.CONTROL_MASK | Gdk.ModifierType.ALT_MASK |
                        Gdk.ModifierType.SUPER_MASK):
            return False
        if key == Gdk.KEY_KP_Enter:
            self.entry.emit("activate")
            return True
        if Gdk.KEY_KP_0 <= key <= Gdk.KEY_KP_9:
            # Preserve GTK selection, cursor and password masking semantics.
            self.entry.get_delegate().emit("insert-at-cursor", str(key - Gdk.KEY_KP_0))
            return True
        return False  # NumLock off produces distinct navigation keysyms.

    def feedback(self, text, error=False):
        self.status.set_text(text)
        (self.entry.add_css_class if error else self.entry.remove_css_class)("invalid")
        (self.status.add_css_class if error else self.status.remove_css_class)("failure")
