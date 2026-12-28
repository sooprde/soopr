"""Shared GTK shell, desktop catalog and vector artwork for transient soopr tools."""
import fcntl
from functools import cache
import json
import math
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import tomllib

import cairo
import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
gi.require_version("GdkWayland", "4.0")
gi.require_version("GioUnix", "2.0")
from gi.repository import Gdk, GdkWayland, Gio, GioUnix, GLib, Gtk

THEME = Path(GLib.get_user_cache_dir()) / "soopr/theme/gtk4.css"
FALLBACK = """
@define-color window_bg_color #1e1e2e;
@define-color window_fg_color #f4f5ff;
@define-color accent_bg_color #89b4fa;
@define-color accent_fg_color @window_bg_color;
@define-color soopr_panel_bg alpha(@window_bg_color, .55);
@define-color soopr_bar_bg rgba(17, 17, 27, 0.55);
@define-color soopr_launcher_scrim rgba(8, 10, 20, 0.70);
@define-color soopr_card_bg alpha(@window_fg_color, .10);
@define-color soopr_panel_border alpha(@window_fg_color, .18);
"""
BASE = """
switch, switch:checked, switch > slider, switch:checked > slider {
    border: none;
    outline: none;
    box-shadow: none;
    border-radius: 9999px;
}
switch:checked { background: alpha(@accent_bg_color, .82); }
switch:checked > slider { background: white; }
switch:not(:checked) {
    background: alpha(@window_fg_color, .14);
    border: none;
    box-shadow: none;
}
switch:not(:checked):hover { background: alpha(@window_fg_color, .20); }
switch:not(:checked) > slider {
    background: alpha(@window_fg_color, .84);
    border: none; box-shadow: none;
}
.settings spinbutton > button {
    min-width: 28px; min-height: 28px; padding: 0; border-radius: 9999px;
}
window.shell { background: transparent; color: @window_fg_color; box-shadow: none; }
.shell button { box-shadow: none; outline: none; border: none; color: inherit; }
.shell label { color: inherit; }
popover { background: transparent; color: @window_fg_color; }
popover > contents, popover arrow {
    background: @soopr_panel_bg;
    color: @window_fg_color;
    border: 1px solid @soopr_panel_border;
}
popover > contents {
    border-radius: 14px;
    box-shadow: 0 6px 20px alpha(black, .20);
    padding: 6px;
}
popover button, popover modelbutton {
    color: @window_fg_color;
    background: transparent;
    border: none;
    border-radius: 9px;
    padding: 7px 10px;
    box-shadow: none;
    text-shadow: none;
    transition: background-color 140ms ease-out;
}
popover button:hover, popover button:focus-visible,
popover modelbutton:hover, popover modelbutton:focus-visible {
    background: alpha(@window_fg_color, .12);
}
popover button:active, popover modelbutton:active { background: alpha(@accent_bg_color, .24); }
popover button label, popover modelbutton label { color: inherit; }
popover separator { background: @soopr_panel_border; min-height: 1px; }
popover entry {
    background: alpha(@window_fg_color, .08);
    border: 1px solid @soopr_panel_border;
    color: @window_fg_color;
}
"""
SYSTEM = {"soopr-" + key: name for key, name in (
    ("settings", "Settings"), ("monitor", "Monitor"), ("wallpaper-picker", "Wallpaper"),
    ("clock", "Clock"), ("power", "Power Menu"), ("launcher", "Launcher"))}


# Native BarMotion owns the opening spring and paints outside the client.
# Keep the first row of pixels square, unshadowed and exactly bar-colored.
BAR_CSS = """
window.bar-popup, window.bar-popup > decoration {
    background: transparent; border: none; margin: 0; padding: 0;
    box-shadow: none; border-radius: 0;
}
.bar-popup .panel {
    background: @soopr_bar_bg; border: none; margin: 0;
    box-shadow: none; border-radius: 0 0 20px 20px;
}
window.bar-popup.panel-left .panel {
    border-radius: 0 20px 20px 0;
}
"""


def bar_position():
    try:
        path = Path(GLib.get_user_config_dir()) / "soopr/soopr.toml"
        if tomllib.loads(path.read_text()).get("appearance", {}).get("bar_position") == "left":
            return "left"
    except (OSError, ValueError):
        pass
    return "top"


def bar_popup_rect(position, screen, size, trigger_y, rail_edge=8 + 36):
    """Logical bounds for the stock panel before Wayland configures the toplevel."""
    sw, sh = screen
    width, height = size
    if position == "left":
        inset = min(36, max(0, (sh - 1) // 2))
        width, height = min(width, max(1, sw - rail_edge)), min(height, sh - 2 * inset)
        return rail_edge, max(inset, min(trigger_y - height // 2, sh - inset - height)), width, height
    width, height = min(width, max(1, sw - 72)), min(height, max(1, sh - 35))
    return sw - 36 - width, 35, width, height


def fit_bar_popup(window, width, height):
    """Bound GTK's minimum size. sooprwm owns final placement and the actual layer zone."""
    if not hasattr(window, "_panel_position"):
        window._panel_position = bar_position()
        window.add_css_class("bar-popup")
        if window._panel_position == "left":
            window.add_css_class("panel-left")
    display = window.get_display()
    surface = window.get_surface()
    monitor = display.get_monitor_at_surface(surface) if surface else None
    screens = [monitor] if monitor else list(display.get_monitors())
    if not screens:
        return
    # Before initial configure GTK cannot identify the compositor's focused output.
    screen = (min(m.get_geometry().width for m in screens),
              min(m.get_geometry().height for m in screens))
    _, _, w, h = bar_popup_rect(window._panel_position, screen, (width, height), screen[1])
    child = window.get_child()
    if (w < width or h < height) and not isinstance(child, Gtk.ScrolledWindow):
        window.set_child(None)
        scroll = Gtk.ScrolledWindow(child=child)
        window.set_child(scroll)
    window.set_default_size(w, h)


def theme_css():
    try:
        theme = THEME.read_text()
    except OSError:
        theme = ""
    return FALLBACK + theme + BASE


def direct_scroll(scroller):
    # Short finger bursts can fling a whole page after axis_stop.
    # Keep GTK's native precision, units, wheel and touchscreen gestures.
    # Only drop the velocity extrapolation on pointer scroll controllers.
    for controller in scroller.observe_controllers():
        if isinstance(controller, Gtk.EventControllerScroll):
            flags = controller.get_flags() & ~int(Gtk.EventControllerScrollFlags.KINETIC)
            controller.set_flags(Gtk.EventControllerScrollFlags(flags))
    return scroller


WALLPAPER_SPEEDS = (0.1, 0.25, 0.5, 1.0, 1.5, 2.0, 4.0, 8.0)


class WallpaperSpeed(Gtk.Box):
    """Reflect the engine's decoded media type, including single-frame GIFs."""
    def __init__(self, state, change, title):
        super().__init__(spacing=10, valign=Gtk.Align.CENTER)
        self.state = state
        self.append(Gtk.Label(label=title, xalign=0, hexpand=True))
        self.selector = Gtk.DropDown(model=Gtk.StringList.new([f"{s}×" for s in WALLPAPER_SPEEDS]))
        self.selector.set_cursor_from_name("pointer")
        self.append(self.selector)
        reset = Gtk.Button(label="Reset", tooltip_text="Reset playback speed to 1.0×")
        reset.set_cursor_from_name("pointer")
        reset.connect("clicked", lambda _: self.selector.set_selected(WALLPAPER_SPEEDS.index(1.0)))
        self.append(reset)

        def selected(widget, _):
            index = widget.get_selected()
            if index < len(WALLPAPER_SPEEDS):
                change(WALLPAPER_SPEEDS[index])

        self.handler = self.selector.connect("notify::selected", selected)
        self.refresh()

    def refresh(self, *_):
        try:
            state = json.loads(self.state.read_text())
        except (OSError, ValueError):
            state = {}
        self.set_visible(isinstance(state, dict) and state.get("moving") is True)
        if self.get_visible():
            speed = state.get("wallpaper_speed", 1.0)
            with self.selector.handler_block(self.handler):
                self.selector.set_selected(WALLPAPER_SPEEDS.index(speed if speed in WALLPAPER_SPEEDS else 1.0))


MOTION_SCALES = (0.25, 0.5, 1.0, 1.5, 2.0, 4.0, 8.0)


def motion_scale(path):
    try:
        config = tomllib.loads(path.read_text()).get("animations", {})
        scale = config.get("duration_scale", 1.0)
        if config.get("enabled") is False:
            return 0.0
        if type(scale) in (int, float) and scale in MOTION_SCALES:
            return scale
    except (OSError, ValueError, AttributeError):
        pass
    return 1.0


def motion_css(css, scale):
    # Only transition declarations from a Soopr utility's own provider.
    def transition(match):
        return re.sub(r"\b(\d+)ms\b", lambda m: f"{int(m[1]) * scale:g}ms", match[0])
    return re.sub(r"\btransition\s*:[^;}]+", transition, css)


class Motion:
    """One event-driven config watch per mapped utility, no animation tick."""
    def __init__(self, window):
        self.path = Path(GLib.get_user_config_dir()) / "soopr/soopr.toml"
        self.scale = motion_scale(self.path)
        self.widgets = {}
        self.watch = None
        window.connect("realize", self.start)
        window.connect("unrealize", self.stop)
        if window.get_realized():
            self.start(window)

    def start(self, _window):
        self.watch = Gio.File.new_for_path(str(self.path)).monitor_file(
            Gio.FileMonitorFlags.NONE, None)
        self.watch.connect("changed", self.refresh)
        self.refresh()

    def stop(self, _window):
        if self.watch:
            self.watch.cancel()
            self.watch = None

    def refresh(self, *_):
        scale = motion_scale(self.path)
        if scale != self.scale:
            self.scale = scale
            self.provider.load_from_string(motion_css(self.css, scale))
            for widget, base in self.widgets.items():
                widget.set_transition_duration(round(base * scale))

    def register(self, *widgets):
        for widget in widgets:
            base = self.widgets.setdefault(widget, widget.get_transition_duration())
            widget.set_transition_duration(round(base * self.scale))


def motion_style(window, provider, css):
    if not hasattr(window, "soopr_motion"):
        window.soopr_motion = Motion(window)
    motion = window.soopr_motion
    motion.provider, motion.css = provider, css
    provider.load_from_string(motion_css(css, motion.scale))


def style(window, css, *, system=False):
    # Scope this override to the transient process. Global GTK CSS can otherwise
    # replace both the active palette and the dock's exact button dimensions.
    provider = Gtk.CssProvider()
    if system:
        provider.load_from_string(FALLBACK + BASE + css)
    else:
        motion_style(window, provider, theme_css() + css)
    Gtk.StyleContext.add_provider_for_display(window.get_display(), provider,
                                               Gtk.STYLE_PROVIDER_PRIORITY_USER + 1)


def desktop_apps(directories=None):
    """Honor XDG overrides (including Hidden), then check unexported Flatpak roots."""
    if directories is None:
        directories = [Path(p) / "applications" for p in
                       (GLib.get_user_data_dir(), *GLib.get_system_data_dirs())]
        directories += [Path(GLib.get_user_data_dir()) / "flatpak/exports/share/applications",
                        Path("/var/lib/flatpak/exports/share/applications")]
    seen = set()
    for directory in dict.fromkeys(directories):
        for path in directory.rglob("*.desktop"):
            ident = "-".join(path.relative_to(directory).parts).removesuffix(".desktop")
            if ident in seen:
                continue
            seen.add(ident)
            try:
                app = GioUnix.DesktopAppInfo.new_from_filename(str(path))
            except TypeError:  # Invalid entry or unavailable TryExec
                continue
            if app and not app.get_is_hidden():
                yield ident, app


def terminal_command(file):
    try:
        data = tomllib.loads(file.read_text())
        general = data.get("general", {})
        value = general.get("terminal", data.get("terminal")) if isinstance(general, dict) else None
        args = [value] if isinstance(value, str) else value
        if (isinstance(args, list) and args and all(isinstance(a, str) and "\0" not in a for a in args)
                and args[0].strip()):
            return args
    except (OSError, ValueError):
        pass
    return ["kitty"]


def launch_terminal(app, config):
    # Split before expanding codes, so quoted arguments stay intact. Never invoke a shell.
    argv = []
    for arg in shlex.split(app.get_string("Exec") or ""):
        cleaned = re.sub(r"%[fFuUick%]", lambda m: "%" if m[0] == "%%" else "", arg)
        if cleaned or not arg:
            argv.append(cleaned)
    if not argv or not argv[0]:
        raise ValueError("Missing application command")
    subprocess.Popen([*terminal_command(config), "-e", *argv],
                     cwd=app.get_string("Path") or str(Path.home()), start_new_session=True)


def aliases(ident, app):
    for key in (ident, app.get_startup_wm_class(), app.get_executable(), app.get_display_name()):
        if key:
            yield Path(key).name.casefold()


def system_id(name):
    key = name.removesuffix(".desktop").casefold()
    if key.startswith("org.soopr."):
        key = "soopr-" + key.rsplit(".", 1)[-1]
    return key if key in SYSTEM else None


def draw_symbol(cr, key, rgb):
    cr.set_line_width(1.8)
    cr.set_line_cap(cairo.LINE_CAP_ROUND)
    cr.set_line_join(cairo.LINE_JOIN_ROUND)
    cr.set_source_rgb(*rgb)

    def line(x, y, *points):
        cr.move_to(x, y)
        for end in points:
            cr.line_to(*end)
        cr.stroke()

    def circle(x, y, r, start=0, end=math.tau):
        cr.arc(x, y, r, start, end)
        cr.stroke()

    if key in ("soopr-power", "Shutdown"):
        circle(12, 12, 9, -0.85, math.pi + 0.85)
        line(12, 2, (12, 11))
    elif key == "Equalizer":
        for x, y in ((5, 8), (12, 16), (19, 10)):
            line(x, 3, (x, y - 2))
            line(x, y + 2, (x, 21))
            circle(x, y, 2)
    elif key == "Battery":
        line(4, 6, (18, 6), (20, 8), (20, 16), (18, 18), (4, 18), (2, 16), (2, 8), (4, 6))
        line(23, 10, (23, 14))
        for x in (6, 9, 12):
            line(x, 10, (x, 14))
    elif key == "Plug":
        for x in (9, 15):
            line(x, 3, (x, 9))
        line(5, 9, (19, 9))
        line(6, 9, (6, 14), (10, 18), (14, 18), (18, 14), (18, 9))
        line(12, 18, (12, 22))
    elif key == "Lock":
        circle(12, 10, 5, math.pi, math.tau)
        cr.rectangle(5, 10, 14, 11)
        cr.stroke()
        line(12, 14, (12, 17))
    elif key == "Hibernate":
        cr.arc(12, 12, 9, 0.22, 4.45)
        cr.arc_negative(18, 5, 9, 3.31, 1.23)
        cr.close_path()
        cr.stroke()
    elif key == "Reboot":
        circle(12, 12, 9, -2.4, 2.7)
        line(5, 1.5, (5, 6.5), (10, 6.5))
    elif key == "soopr-settings":
        for y, x in ((5, 8), (12, 16), (19, 10)):
            line(3, y, (x - 2, y))
            circle(x, y, 2)
            line(x + 2, y, (21, y))
    elif key == "soopr-clock":
        circle(12, 12, 9)
        line(12, 6, (12, 12), (16, 14))
    elif key == "soopr-launcher":
        for x in (7, 17):
            for y in (7, 17):
                circle(x, y, 3.5)
    elif key == "add":
        line(5, 12, (19, 12))
        line(12, 5, (12, 19))
    elif key == "info":
        circle(12, 12, 9)
        line(12, 11, (12, 16))
        circle(12, 7.5, .45)
    elif key == "delete":
        line(5, 6, (19, 6))
        line(9, 5, (10, 3), (14, 3), (15, 5))
        line(6, 7, (7, 20), (17, 20), (18, 7))
        for x in (10, 14):
            line(x, 10, (x, 16))
    elif key == "clipboard":
        line(8, 5, (5, 5), (5, 21), (19, 21), (19, 5), (16, 5))
        cr.rectangle(8, 3, 8, 4)
        cr.stroke()
        line(9, 12, (15, 12))
        line(9, 16, (13, 16))
    elif key == "pin":
        line(8, 3, (16, 3), (15, 10), (19, 14), (5, 14), (9, 10), (8, 3))
        line(12, 14, (12, 21))
    elif key == "search":
        circle(10, 10, 7)
        line(15, 15, (21, 21))
    elif key == "folder":
        line(2, 6, (9, 6), (11, 9), (22, 9), (22, 20), (2, 20), (2, 6))
    elif key == "Wifi":
        for radius, spread in ((14, 0.78), (9.5, 0.75), (5.2, 0.72)):
            circle(12, 18.5, radius, -math.pi / 2 - spread, -math.pi / 2 + spread)
        circle(12, 18.8, 1.2)
    elif key == "Bluetooth":
        line(7, 7, (17, 17), (12, 21.5), (12, 2.5), (17, 7), (7, 17))
    elif key == "Hotspot":
        circle(9.5, 12, 5.2, 0.55, math.tau - 0.55)
        circle(14.5, 12, 5.2, math.pi + 0.55, math.pi + math.tau - 0.55)
    elif key == "ChevronDown":
        line(6, 9.5, (12, 15.5), (18, 9.5))
    elif key == "ChevronUp":
        line(6, 15, (12, 9), (18, 15))
    elif key == "soopy":
        line(6, 8, (18, 8), (19.5, 20), (4.5, 20), (6, 8))
        circle(12, 8, 3.3, math.pi, math.tau)
        circle(12, 12.2, 2.9, 0, math.pi)
    elif key == "package":
        line(12, 2.5, (20.5, 7), (20.5, 17), (12, 21.5), (3.5, 17), (3.5, 7), (12, 2.5))
        line(3.5, 7, (12, 11.5), (20.5, 7))
        line(12, 11.5, (12, 21.5))
    elif key == "download":
        line(12, 3.5, (12, 15))
        line(7.5, 11, (12, 15.5), (16.5, 11))
        line(4.5, 19.5, (19.5, 19.5))
    elif key == "check":
        line(5, 12.5, (9.8, 17.2), (19, 7.2))
    elif key == "external":
        line(14, 4.5, (19.5, 4.5), (19.5, 10))
        line(10.5, 13.5, (19.5, 4.5))
        line(19, 13.5, (19, 19.5), (4.5, 19.5), (4.5, 5), (10.5, 5))
    else:
        cr.rectangle(3, 4, 18, 16)
        cr.stroke()
        if key == "soopr-wallpaper-picker":
            circle(8, 9, 1.5)
            line(3, 18, (10, 13), (13, 16), (17, 10), (21, 15))
        elif key == "soopr-monitor":
            line(5, 13, (9, 13), (11, 8), (14, 16), (16, 12), (19, 12))
        else:
            line(3, 9, (21, 9))


def vector(key, size):
    def draw(widget, cr, width, height):
        color = widget.get_color()
        cr.translate((width - size) / 2, (height - size) / 2)
        cr.scale(size / 24, size / 24)
        draw_symbol(cr, key, (color.red, color.green, color.blue))

    area = Gtk.DrawingArea(content_width=size, content_height=size)
    area.set_draw_func(draw)
    return area


def branding_dir():
    directory = Path(__file__).resolve().parent
    if directory.name == "packaging":
        return directory.parent / "assets/branding"
    return directory.parent / "share/soopr/branding"


def brand_svg(filename, size, *, symbolic=False):
    """Render vector artwork directly at the GTK surface scale."""
    path = branding_dir() / filename
    if not path.is_file():
        return None
    try:
        gi.require_version("Rsvg", "2.0")
        from gi.repository import Rsvg
        handle = Rsvg.Handle.new_from_file(str(path))
    except (ImportError, ValueError, GLib.Error):
        return None

    def draw(widget, cr, width, height):
        viewport = Rsvg.Rectangle()
        viewport.width = viewport.height = min(width, height, size)
        viewport.x = (width - viewport.width) / 2
        viewport.y = (height - viewport.height) / 2
        # The launcher always has a dark scrim. Other surfaces can use
        # dark foreground ink on a light background.
        tint = symbolic and widget.get_color().red < .55
        if tint:
            cr.push_group()
        handle.render_document(cr, viewport)
        if tint:
            mask = cr.pop_group()
            Gdk.cairo_set_source_rgba(cr, widget.get_color())
            cr.mask(mask)

    area = Gtk.DrawingArea(content_width=size, content_height=size)
    area.set_draw_func(draw)
    return area


@cache
def dock_art():
    try:
        return json.loads((branding_dir() / "dock.json").read_text())
    except (OSError, ValueError):
        return {}


def draw_dock_icon(cr, shapes, rgb):
    cr.set_line_cap(cairo.LINE_CAP_ROUND)
    for operation, values in shapes:
        cr.new_path()
        cr.set_source_rgba(*rgb, .95 if operation == "line" else 1)
        cr.set_line_width(1.65 if operation == "line" else 1.7)
        if operation == "line":
            x, y, x2, y2 = values
            cr.move_to(x, y)
            cr.line_to(x2, y2)
        elif operation == "dot":
            cr.arc(*values, 0, math.tau)
            cr.fill()
            continue
        elif operation == "rect":
            x, y, w, h, radius = values
            for cx, cy, start in ((x+radius, y+radius, math.pi),
                                  (x+w-radius, y+radius, math.pi*1.5),
                                  (x+w-radius, y+h-radius, 0),
                                  (x+radius, y+h-radius, math.pi/2)):
                cr.arc(cx, cy, radius, start, start + math.pi/2)
            cr.close_path()
        elif operation == "arc":
            x, y, radius, start, end = values
            cr.arc(x, y, radius, math.radians(start), math.radians(end))
        cr.stroke()


def dock_icon(name, size):
    key = name.casefold().removesuffix(".desktop")
    if key.startswith("org.soopr."):
        key = key.removeprefix("org.soopr.")
        if key != "soopy" and not key.startswith("soopr-"):
            key = "soopr-" + key
    if key in ("kitty", "net.kovidgoyal.kitty"):
        return brand_svg("soopr-kitty.svg", size, symbolic=True)
    if key not in ("soopr-settings", "soopr-files", "soopy"):
        return None
    shapes = dock_art().get(key)
    if not shapes:
        return None

    def draw(widget, cr, width, height):
        color = widget.get_color()
        cr.translate((width - size) / 2, (height - size) / 2)
        cr.scale(size / 32, size / 32)
        draw_dock_icon(cr, shapes, (color.red, color.green, color.blue))

    area = Gtk.DrawingArea(content_width=size, content_height=size)
    area.set_draw_func(draw)
    return area


def icon(name, app, size):
    if name and (shared := dock_icon(name, size)):
        return shared
    norm = name.removesuffix(".desktop").casefold() if name else ""
    if norm in ("soopy", "org.soopr.soopy"):
        return vector("soopy", size)
    if norm in ("soopr-files", "org.soopr.files", "org.soopr.soopr-files"):
        return vector("folder", size)
    key = system_id(name)
    if key:
        return vector(key, size)
    theme = Gtk.IconTheme.get_for_display(Gdk.Display.get_default())
    value = app.get_string("Icon") if app else None
    for candidate in (value, name, name.casefold()):
        if not candidate:
            continue
        try:
            if os.path.isabs(candidate):
                paint = Gdk.Texture.new_from_filename(candidate)
            elif theme.has_icon(candidate.removesuffix("-symbolic")):
                paint = theme.lookup_icon(candidate.removesuffix("-symbolic"), None,
                                          max(48, size), 1, Gtk.TextDirection.NONE,
                                          Gtk.IconLookupFlags.FORCE_REGULAR)
            else:
                continue
            image = Gtk.Image.new_from_paintable(paint)
            image.set_pixel_size(size)
            return image
        except GLib.Error:
            continue
    return vector("window", size)


def button(**kwargs):
    widget = Gtk.Button(**kwargs)
    widget.set_cursor_from_name("pointer")
    return widget


# GDK names directional flags TOP_TILED, etc. Check the alternate spelling
# too so a single tiled edge is sufficient even without the aggregate bit.
_TILED = Gdk.ToplevelState.TILED
for _edge in ("TOP", "BOTTOM", "LEFT", "RIGHT"):
    _TILED |= getattr(Gdk.ToplevelState, f"{_edge}_TILED", 0)
    _TILED |= getattr(Gdk.ToplevelState, f"TILED_{_edge}", 0)


def watch_window_controls(window, *controls):
    """Follow the current toplevel, including surface replacement on re-realize."""
    binding = None

    def update(surface, *_):
        visible = not (surface.get_state() & _TILED)
        for control in controls:
            if control.get_visible() != visible:
                control.set_visible(visible)

    def detach(_window):
        nonlocal binding
        if binding:
            surface, handler = binding
            surface.disconnect(handler)
            binding = None

    def attach(widget):
        nonlocal binding
        detach(widget)
        surface = widget.get_surface()
        if isinstance(surface, Gdk.Toplevel):
            binding = surface, surface.connect("notify::state", update)
            update(surface)

    window.connect("realize", attach)
    window.connect("unrealize", detach)
    if window.get_realized():
        attach(window)


def outside(window, x, y, protected):
    target = window.pick(x, y, Gtk.PickFlags.DEFAULT)
    while target:
        if isinstance(target, Gtk.Button) or target in protected:
            return False
        target = target.get_parent()
    return True


def dismiss_on_focus_loss(window, keep_open=lambda: False):
    # Match Clock's map grace period and let a second Waybar click toggle us off.
    timer = 0

    def cancel(*_):
        nonlocal timer
        if timer:
            GLib.source_remove(timer)
            timer = 0

    def dismiss():
        nonlocal timer
        timer = 0
        if window.get_mapped() and not window.is_active() and not keep_open():
            window.close()
        return GLib.SOURCE_REMOVE

    def focus_changed(*_):
        nonlocal timer
        cancel()
        if window.get_mapped() and not window.is_active():
            timer = GLib.timeout_add(100, dismiss)

    def mapped(*_):
        nonlocal timer
        cancel()
        timer = GLib.timeout_add(250, dismiss)

    window.connect("map", mapped)
    window.connect("notify::is-active", focus_changed)
    window.connect("unmap", cancel)


def run(app_id, build, *, fullscreen=True, instance=None, panel=False):
    """Hold the lock until all windows have closed. A second invocation toggles off."""
    GLib.set_prgname(app_id)
    app = Gtk.Application(flags=Gio.ApplicationFlags.NON_UNIQUE)
    # Distinct bar buttons may share an app_id for placement. Only a repeat
    # of the same button should close without presenting its requested view.
    name = f"{app_id}-{instance}" if instance else app_id

    def activate(application):
        window = Gtk.ApplicationWindow(application=application, decorated=False,
                                       title=app_id, css_classes=["shell"])
        window.connect("realize", lambda w: w.get_surface().set_application_id(app_id)
                       if isinstance(w.get_surface(), GdkWayland.WaylandToplevel) else None)
        if fullscreen:
            window.fullscreen()
        build(window)
        window.present()

    app.connect("activate", activate)
    if panel:
        import soopr_panel
        return soopr_panel.run(app, name, [])

    with (Path(GLib.get_user_runtime_dir()) / (name + ".pid")).open("a+") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            lock.seek(0)
            pid = lock.read().strip()
            if pid.isdecimal() and int(pid) > 1:
                try:
                    os.kill(int(pid), signal.SIGUSR1)
                except ProcessLookupError:
                    pass
            return 0

        def quit_app():
            # Give popups a chance to flush debounced edits on a second click.
            for window in app.get_windows():
                window.close()
            app.quit()
            return GLib.SOURCE_REMOVE

        source = GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR1, quit_app)
        lock.truncate(0)
        lock.write(str(os.getpid()))
        lock.flush()
        try:
            return app.run([])
        finally:
            lock.truncate(0)
            if GLib.MainContext.default().find_source_by_id(source):
                GLib.source_remove(source)


def center_steppers(spin):
    for child in spin:
        if isinstance(child, Gtk.Button):
            child.set_valign(Gtk.Align.CENTER)
            child.set_halign(Gtk.Align.CENTER)
            child.set_hexpand(False)
            child.set_vexpand(False)


WALLPAPER_VIDEO = {".mp4", ".webm", ".mkv", ".mov"}
WALLPAPER_MEDIA = WALLPAPER_VIDEO | {
    ".jpg", ".jpeg", ".png", ".webp", ".bmp", ".avif", ".tif", ".tiff", ".gif", ".apng",
}


def wallpaper_preview(path):
    # Called only on an IO worker. The engine uses the same decoder on apply.
    if path.suffix.lower() not in WALLPAPER_MEDIA or not path.is_file():
        raise ValueError("Choose a supported local image or video.")
    try:
        result = subprocess.run(["sooprtheme", "thumbnail", "--", str(path)],
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=20)
    except subprocess.TimeoutExpired as err:
        raise ValueError("Wallpaper decoding timed out.") from err
    if result.returncode or not result.stdout.startswith(b"\x89PNG"):
        raise ValueError("Cannot decode this wallpaper. Check the format and video codec.")
    return result.stdout


def pick_path(parent, mode, title, done, config=None, start=None, *, content=None, wallpaper=False):
    """Deliver (local path, error) once, including (None, None) on dismissal."""
    try:
        prefs = tomllib.loads(config.read_text()).get("default_apps", {}) if config else {}
    except (OSError, ValueError):
        prefs = {}
    if isinstance(prefs, dict) and prefs.get("file_picker") == "gtk":
        dialog = Gtk.FileDialog(title=title, modal=True)
        if start:
            dialog.set_initial_folder(Gio.File.new_for_path(str(start)))
        if mode == "image":
            images = Gtk.FileFilter(name="Wallpaper images and videos" if wallpaper else "Images")
            suffixes = (sorted(s.lstrip(".") for s in WALLPAPER_MEDIA) if wallpaper
                        else ("png", "jpg", "jpeg", "svg", "webp", "ico"))
            for suffix in suffixes:
                images.add_suffix(suffix)
            filters = Gio.ListStore.new(Gtk.FileFilter)
            filters.append(images)
            dialog.set_filters(filters)
            dialog.set_default_filter(images)

        def selected(chooser, result):
            try:
                file = (chooser.select_folder_finish(result) if mode == "folder"
                        else chooser.open_finish(result))
            except GLib.Error as error:
                cancelled = error.matches(Gtk.dialog_error_quark(), Gtk.DialogError.DISMISSED)
                done(None, None if cancelled else error.message)
                return
            done(Path(file.get_path()) if file and file.get_path() else None, None)

        try:
            (dialog.select_folder if mode == "folder" else dialog.open)(parent, None, selected)
        except GLib.Error as error:
            done(None, error.message)
        return

    argv = ["soopr-files", "--pick-" + mode, "--title", title]
    if wallpaper:
        argv.append("--wallpaper")
    if start:
        argv.extend(["--start-dir", str(start)])
    try:
        proc = Gio.Subprocess.new(argv, Gio.SubprocessFlags.STDOUT_PIPE)
    except GLib.Error as error:
        done(None, error.message)
        return
    closed = False

    def cancel(*_):
        nonlocal closed
        closed = True
        proc.force_exit()
        return False

    if parent:
        # Keep a custom titlebar usable while its chooser is open.
        content = parent if content is None else content
        content.set_sensitive(False)
        handler = parent.connect("close-request", cancel)

    def finished(child, result):
        if closed:
            return
        if parent:
            parent.disconnect(handler)
            content.set_sensitive(True)
        try:
            _, output, _ = child.communicate_utf8_finish(result)
            if output.startswith("{"):
                output = json.loads(output)["paths"][0]
            else:
                output = output.removesuffix("\n")
            path = Path(output)
            if child.get_successful() and path.is_absolute():
                done(path, None)
            elif child.get_if_exited() and child.get_exit_status() == 1:
                done(None, None)
            else:
                done(None, "Soopr Files could not select a path.")
        except (GLib.Error, ValueError, KeyError, IndexError, TypeError) as error:
            done(None, str(error))

    proc.communicate_utf8_async(None, None, finished)
