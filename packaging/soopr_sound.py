"""Shared transient GTK controls for the Sound page and Quick Settings drawer."""
from concurrent.futures import ThreadPoolExecutor
import math
import subprocess

import cairo
import soopr_equalizer as eq
import soopr_ui as ui
from soopr_ui import GLib, Gtk

CSS = """
.settings .eq { background: @soopr_card_bg; border-radius: 18px; padding: 14px; }
.quick .sound-card { border: none; }
.eq .eq-title { font-size: 14px; font-weight: 700; }
.eq .eq-value { font-size: 11px; font-variant-numeric: tabular-nums; }
.eq .eq-freq { font-size: 11px; opacity: .82; }
.eq .eq-curve { color: @accent_bg_color; border-radius: 12px; }
.settings .eq button, .quick .sound-card button {
    border: none; background: alpha(@window_fg_color, .09); border-radius: 18px;
    font-size: 11px; font-weight: 600; min-height: 18px; min-width: 0;
    padding: 5px 9px; box-shadow: none;
}
.settings .eq button:hover, .quick .sound-card button:hover {
    background: alpha(@window_fg_color, .15);
}
.settings .eq button.selected, .quick .sound-card button.selected {
    background: alpha(@accent_bg_color, .30); color: @window_fg_color;
}
.settings .eq scale { padding: 5px 0; }
.settings .eq scale trough, .settings .eq scale highlight, .settings .eq scale slider {
    border: none; box-shadow: none; border-radius: 12px;
}
.settings .eq scale trough { background: alpha(@window_fg_color, .13); min-width: 6px; }
.settings .eq scale highlight { margin: 0; min-height: 0; min-width: 6px; background: alpha(@accent_bg_color, .78); }
.settings .eq scale slider {
    background: @window_fg_color; min-height: 14px; min-width: 14px; margin: -4px;
}
.quick .sound-card .volume-step { font-size: 17px; min-width: 18px; }
.quick .sound-card .volume-value { font-size: 16px; font-weight: 700; }
.quick .sound-card .boost { color: mix(@window_fg_color, #ff9e38, .75); }
"""


def switch(title, active):
    control = Gtk.Switch(active=active, valign=Gtk.Align.CENTER)
    control.set_cursor_from_name("pointer")
    control.update_property([Gtk.AccessibleProperty.LABEL], [title])
    for child in control:
        if isinstance(child, Gtk.Image) and child.get_opacity() == 0:
            child.set_visible(False)
    return control


def draw_curve(widget, cr, width, height, bands):
    color = widget.get_color()
    rgb = color.red, color.green, color.blue
    # Band centers align with the ten slider columns.
    step = width / len(bands)
    mid = height / 2
    cr.set_source_rgba(*rgb, .09)
    cr.rectangle(0, 0, width, height)
    cr.fill()
    cr.set_line_width(1)
    for k in range(len(bands)):
        x = (k + .5) * step
        cr.move_to(x, 0)
        cr.line_to(x, height)
    cr.move_to(0, mid)
    cr.line_to(width, mid)
    cr.set_source_rgba(*rgb, .18)
    cr.stroke()
    points = [((i + .5) * step, mid - db * (mid - 6) / 12) for i, db in enumerate(bands)]
    cr.move_to(*points[0])
    for (x, y), (nx, ny) in zip(points, points[1:]):
        cr.curve_to(x + step / 2, y, nx - step / 2, ny, nx, ny)
    cr.set_line_width(2)
    cr.set_source_rgb(*rgb)
    cr.stroke_preserve()
    cr.line_to(points[-1][0], height)
    cr.line_to(points[0][0], height)
    gradient = cairo.LinearGradient(0, 0, 0, height)
    gradient.add_color_stop_rgba(0, *rgb, .35)
    gradient.add_color_stop_rgba(1, *rgb, 0)
    cr.set_source(gradient)
    cr.fill()
    cr.set_source_rgb(*rgb)
    for x, y in points:
        cr.arc(x, y, 2.6, 0, math.tau)
        cr.fill()


class Equalizer(Gtk.Box):
    def __init__(self, error, *, summary=None):
        super().__init__(orientation=Gtk.Orientation.VERTICAL, spacing=10, css_classes=["eq"])
        self.error = error
        self.summary = summary
        self.state = eq.load()
        self.pending = self.revision = 0
        self.closed = self.syncing = False
        self.worker = ThreadPoolExecutor(max_workers=1, thread_name_prefix="soopr-eq")
        self.scales = []
        self.values = []
        self.buttons = {}
        self.master = switch("Equalizer", self.state["enabled"])
        self.master.connect("notify::active", self.toggled, "enabled")
        top = Gtk.Box(spacing=10)
        top.append(Gtk.Label(label="Equalizer", xalign=0, css_classes=["eq-title"]))
        top.append(self.master)
        if not summary:
            self.auto = switch("Auto Preamp", self.state["auto_preamp"])
            self.auto.connect("notify::active", self.toggled, "auto_preamp")
            self.preamp = Gtk.Label(hexpand=True, xalign=1, css_classes=["eq-value"])
            top.append(self.preamp)
            top.append(self.auto)
            reset = ui.button(label="Reset to Flat")
            reset.connect("clicked", self.select, "Flat")
            top.append(reset)
        self.append(top)
        for i, name in enumerate(eq.PRESETS):
            if i % 4 == 0:
                row = Gtk.Box(spacing=5)
                self.append(row)
            button = ui.button(label=name, hexpand=True)
            button.connect("clicked", self.select, name)
            self.buttons[name] = button
            row.append(button)
        self.curve = Gtk.DrawingArea(content_height=48 if summary else 76,
                                    css_classes=["eq-curve"], overflow=Gtk.Overflow.HIDDEN)
        self.curve.set_draw_func(lambda *args: draw_curve(*args, self.state["bands"]))
        self.append(self.curve)
        if not summary:
            sliders = Gtk.Box(homogeneous=True)
            self.append(sliders)
            for i, hz in enumerate(eq.FREQUENCIES):
                freq = f"{hz} Hz" if hz < 1000 else f"{hz // 1000} kHz"
                column = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
                val = Gtk.Label(css_classes=["eq-value"])
                self.values.append(val)
                column.append(val)
                scale = Gtk.Scale.new_with_range(Gtk.Orientation.VERTICAL, -12, 12, .5)
                scale.set_draw_value(False)
                scale.set_inverted(True)
                scale.set_size_request(-1, 152)
                scale.update_property([Gtk.AccessibleProperty.LABEL], [f"{freq} gain in dB"])
                scale.connect("value-changed", self.changed, i)
                self.scales.append(scale)
                column.append(scale)
                column.append(Gtk.Label(label=freq, css_classes=["eq-freq"]))
                sliders.append(column)
        self.refresh()

    def refresh(self):
        self.syncing = True
        state = self.state
        self.master.set_active(state["enabled"])
        if self.summary:
            self.summary("EQ · " + (state["preset"] if state["enabled"] else "Off"))
        else:
            self.auto.set_active(state["auto_preamp"])
            db = eq.preamp_db(state) or 0.
            self.preamp.set_text(f"Auto Preamp   {db:.1f} dB")
        for name, button in self.buttons.items():
            active = name == state["preset"]
            (button.add_css_class if active else button.remove_css_class)("selected")
            button.update_state([Gtk.AccessibleState.PRESSED], [int(active)])
        for val, scale, db in zip(self.values, self.scales, state["bands"]):
            scale.set_value(db)
            val.set_text(f"{db:+.1f} dB" if db else "0 dB")
        self.curve.queue_draw()
        self.syncing = False

    def toggled(self, control, _param, key):
        if not self.syncing:
            self.state[key] = control.get_active()
            self.commit()

    def select(self, _, name):
        self.state = eq.preset(self.state, name)
        self.commit()

    def changed(self, scale, i):
        if self.syncing:
            return
        self.state["bands"][i] = eq.gain(scale.get_value())
        self.state["preset"] = "Custom"
        self.commit(dragging=True)

    def commit(self, dragging=False):
        self.refresh()
        self.revision += 1
        if dragging:
            # Bound the update rate while dragging, including long continuous drags.
            if not self.pending:
                self.pending = GLib.timeout_add(40, self.flush)
        else:
            self.flush()

    def flush(self):
        if self.pending:
            GLib.source_remove(self.pending)
            self.pending = 0
        revision = self.revision
        state = eq.normalize(self.state)

        def write():
            if revision != self.revision:
                return
            try:
                eq.apply(state)
            except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
                GLib.idle_add(finish, str(exc))
            else:
                GLib.idle_add(finish, "")

        def finish(error):
            if not self.closed and revision == self.revision:
                if error:
                    self.state = eq.load()
                    self.refresh()
                self.error(error)

        self.worker.submit(write)
        return GLib.SOURCE_REMOVE

    def close(self):
        self.closed = True
        if self.pending:
            self.flush()
        self.worker.shutdown(wait=False)
