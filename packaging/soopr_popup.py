"""Keyboard-first, bounded result list shared by transient search panels."""
import subprocess
from pathlib import Path

import soopr_ui as ui
from soopr_ui import Gdk, GLib, Gtk
from gi.repository import Pango

CSS = """
.shell .panel {
    background: @soopr_panel_bg;
    border: 1px solid @soopr_panel_border;
    border-radius: 20px; padding: 12px; font-family: Inter, sans-serif;
}
.shell .query, .shell .empty {
    border-radius: 13px; padding: 8px 12px; background: @soopr_card_bg;
    border: 1px solid @soopr_panel_border;
}
.shell .query:focus-within { border-color: alpha(@accent_bg_color,.75); }
.shell entry, .shell entry text {
    color: @window_fg_color; background: transparent; font-size: 16px;
    border: none; padding: 0; outline: none; box-shadow: none; min-height: 28px;
}
.shell entry placeholder { color: alpha(@window_fg_color, .85); opacity: 1; }
.shell .result { border-radius: 12px; padding: 3px 6px; }
.shell button.result { background: transparent; padding: 8px 11px; }
.shell .result:hover, .shell button.tool:hover { background: alpha(@window_fg_color,.11); }
.shell .result.selected { background: alpha(@accent_bg_color,.22); }
.shell .result button, .shell button.tool {
    background: transparent; padding: 5px; min-width: 22px; min-height: 22px;
    border-radius: 9px; font-size: 14px; font-weight: 500; text-shadow: none;
}
.shell button.pinned { background: alpha(@accent_bg_color,.30); }
.shell .note, .shell button.clear { font-size: 12px; }
.shell .note { opacity: .85; }
.shell .empty { padding: 20px; font-size: 14px; }
.shell .preview { border-radius: 8px; border: 1px solid @soopr_panel_border; }
"""


def spawn(argv):
    subprocess.Popen(argv, cwd=Path.home(), start_new_session=True,
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def copy(data):
    # wl-copy forks its Wayland selection owner. Never leave it holding a capture pipe.
    subprocess.run(["wl-copy"], input=data, check=True, timeout=4,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        spawn(["sooprctl", "osd", "show", "custom", "--value", "Copied"])
    except OSError:
        pass


def preview(child):
    frame = Gtk.Box(css_classes=["preview"], overflow=Gtk.Overflow.HIDDEN, valign=Gtk.Align.CENTER)
    frame.append(child)
    return frame


def tool(symbol, title, action):
    button = ui.button(child=ui.vector(symbol, 17), tooltip_text=title, css_classes=["tool"],
                       focusable=False, valign=Gtk.Align.CENTER)
    button.connect("clicked", lambda *_: action())
    return button


class Panel:
    page_size = 6
    empty = "No matches"
    hint = "↑ ↓   Select     ↵   Open     Esc   Close"

    def __init__(self, window, placeholder):
        self.window = window
        ui.style(window, CSS)
        ui.dismiss_on_focus_loss(window)
        window.set_resizable(False)
        root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, width_request=530,
                       css_classes=["panel"])
        window.set_child(root)
        header = Gtk.Box(spacing=10, css_classes=["query"])
        header.append(ui.vector("search", 21))
        self.entry = Gtk.Entry(placeholder_text=placeholder, hexpand=True, max_length=256)
        header.append(self.entry)
        root.append(header)
        self.rows = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
        root.append(self.rows)
        self.footer = Gtk.Box(spacing=8, margin_start=6, margin_end=6)
        self.status = Gtk.Label(xalign=0, hexpand=True, ellipsize=Pango.EllipsizeMode.END,
                                css_classes=["note"])
        self.footer.append(self.status)
        root.append(self.footer)
        self.entry.connect("changed", self.refresh)
        keys = Gtk.EventControllerKey()
        keys.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
        keys.connect("key-pressed", self.keypress)
        window.add_controller(keys)
        scroll = Gtk.EventControllerScroll.new(Gtk.EventControllerScrollFlags.VERTICAL |
                                              Gtk.EventControllerScrollFlags.DISCRETE)
        scroll.connect("scroll", lambda _, dx, dy: self.move(1 if dy > 0 else -1))
        self.rows.add_controller(scroll)
        window.set_focus(self.entry)
        self.refresh()

    def refresh(self, *_):
        self.items = self.resolve(self.entry.get_text().strip())
        self.index = 0
        self.render()

    def render(self):
        while child := self.rows.get_first_child():
            self.rows.remove(child)
        if not self.items:
            self.rows.append(Gtk.Label(label=self.empty, wrap=True, max_width_chars=48,
                                       css_classes=["empty"]))
        self.start = self.index // self.page_size * self.page_size
        for index, item in enumerate(self.items[self.start:self.start + self.page_size], self.start):
            main = ui.button(hexpand=True, focusable=False)
            content = Gtk.Box(spacing=12)
            icon, title, detail = self.describe(item)
            content.append(icon)
            content.append(Gtk.Label(label=title, hexpand=True, xalign=0,
                                     ellipsize=Pango.EllipsizeMode.END, max_width_chars=38))
            if detail:
                content.append(Gtk.Label(label=detail, css_classes=["note"]))
            main.set_child(content)
            main.connect("clicked", lambda _, i=index: self.activate(i))
            self.rows.append(self.result_row(main, item, index))
        self.highlight()

    def result_row(self, main, item, index):
        row = Gtk.Box(spacing=4, css_classes=["result"])
        row.append(main)
        self.extras(row, item)
        return row

    def extras(self, row, item):
        pass

    def highlight(self):
        for i, row in enumerate(self.rows, self.start):
            (row.add_css_class if i == self.index else row.remove_css_class)("selected")
        count = f"{self.index + 1} / {len(self.items)}     " if self.items else ""
        self.status.set_text(count + self.hint)

    def move(self, delta):
        if self.items:
            self.index = (self.index + delta) % len(self.items)
            if not self.start <= self.index < self.start + self.page_size:
                self.render()
            else:
                self.highlight()
        return True

    def activate(self, index):
        if self.items:
            try:
                self.choose(self.items[index])
            except (GLib.Error, OSError, ValueError, subprocess.SubprocessError) as err:
                self.status.set_text(str(err))
                return
            self.window.close()

    def keypress(self, _, key, *_args):
        if key == Gdk.KEY_Escape:
            self.window.close()
        elif key in (Gdk.KEY_Return, Gdk.KEY_KP_Enter):
            self.activate(self.index)
        elif key in (Gdk.KEY_Up, Gdk.KEY_Down):
            self.move(1 if key == Gdk.KEY_Down else -1)
        else:
            return False
        return True
