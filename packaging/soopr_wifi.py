"""Shared inline GTK Wi-Fi, Bluetooth and hotspot panels. Hosts supply async dispatch and status updates."""
import math
import secrets
import socket

import soopr_equalizer as audio
import soopr_ui as ui
import soopr_network as network
from soopr_ui import Gtk
from gi.repository import GLib, Pango
from soopr_network import disconnect_argv, run_cmd, scan_networks, signal_glyph, wifi_connect_argv


def ellipsized(text, classes, max_chars=18):
    lbl = Gtk.Label(label=text, xalign=0, hexpand=True, css_classes=classes)
    lbl.set_ellipsize(Pango.EllipsizeMode.END)
    lbl.set_max_width_chars(max_chars)
    return lbl


class WifiPanel:
    def clear_subpanel(self):
        while child := self.subpanel_box.get_first_child():
            self.subpanel_box.remove(child)

    def build_wifi_subpanel(self, status_note=""):
        hdr = Gtk.Box(spacing=8)
        hdr.append(Gtk.Label(label="Wi-Fi Networks", xalign=0, hexpand=True, css_classes=["value"]))
        if status_note:
            hdr.append(Gtk.Label(label=status_note, css_classes=["subtle"]))
        rescan = ui.button(label="Rescan", css_classes=["action-btn"])
        can_scan = self.conn_state.get("wifi_backend") and self.conn_state["wifi_enabled"]
        rescan.set_sensitive(bool(can_scan and not status_note and not self.password_ssid))
        rescan.connect("clicked", lambda *_: self.scan_wifi(rescan=True))
        hdr.append(rescan)
        self.subpanel_box.append(hdr)

        if hint := self.conn_state.get("wifi_hint"):
            self.subpanel_box.append(Gtk.Label(label=hint, wrap=True, max_width_chars=40,
                                               xalign=0, css_classes=["muted"]))
            return
        if not self.conn_state["wifi_enabled"]:
            self.subpanel_box.append(Gtk.Label(label="Turn on Wi-Fi to browse nearby networks.",
                                               xalign=0, css_classes=["muted"]))
            return

        scroll = Gtk.ScrolledWindow(
            hscrollbar_policy=Gtk.PolicyType.NEVER,
            propagate_natural_height=True,
            max_content_height=180,
        )
        rows = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)
        if not self.wifi_networks and not status_note:
            rows.append(Gtk.Label(label="No nearby networks found.", xalign=0, css_classes=["muted"]))
        for net in self.wifi_networks:
            btn = ui.button(hexpand=True,
                            css_classes=["net-row", *(["connected"] if net["in_use"] else [])])
            line = Gtk.Box(spacing=8)
            line.append(Gtk.Label(label=signal_glyph(net["bars"]), css_classes=["mono"]))
            line.append(ellipsized(net["ssid"], ["value"], 22))
            if net["secured"]:
                line.append(ui.vector("Lock", 13))
            if net["in_use"]:
                line.append(Gtk.Label(label="Connected", css_classes=["badge"]))
                btn.set_tooltip_text("Disconnect")
                if self.subpanel_box.has_css_class("inline"):
                    line.append(Gtk.Label(label="Disconnect", css_classes=["subtle"]))
            btn.set_sensitive(not status_note)
            btn.set_child(line)
            btn.connect("clicked", self.on_wifi_row_clicked, net)
            rows.append(btn)
        scroll.set_child(rows)
        self.subpanel_box.append(scroll)

        if self.password_ssid:
            prompt = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
            prompt.append(ellipsized(f"Password for {self.password_ssid}", ["subtle"], 34))
            entry = Gtk.PasswordEntry(show_peek_icon=True, hexpand=True)
            entry.connect("activate", lambda e: self.connect_wifi(self.password_ssid, e.get_text()))
            actions = Gtk.Box(spacing=6)
            connect_btn = ui.button(label="Connect", css_classes=["action-btn", "primary"])
            connect_btn.connect("clicked",
                                lambda *_: self.connect_wifi(self.password_ssid, entry.get_text()))
            cancel_btn = ui.button(label="Cancel", css_classes=["action-btn"])
            cancel_btn.connect("clicked", lambda *_: (
                setattr(self, "password_ssid", None), self.rebuild_subpanel()))
            actions.append(entry)
            actions.append(connect_btn)
            actions.append(cancel_btn)
            prompt.append(actions)
            self.subpanel_box.append(prompt)

    def scan_wifi(self, *, rescan=False):
        state = self.conn_state
        if not state.get("wifi_backend") or not state["wifi_enabled"]:
            self.rebuild_subpanel()
            return
        if rescan:
            self.set_error("")
        self.rebuild_subpanel("Scanning…" if rescan else "Loading…")

        def done(result):
            if any(self.conn_state.get(k) != state.get(k) for k in
                   ("wifi_backend", "wifi_enabled", "wifi_dev", "wifi_ssid")):
                return
            self.wifi_networks, error = result
            if self.expanded_pane == "wifi" and not self.password_ssid:
                if error:
                    self.set_error(error)
                self.rebuild_subpanel()

        self.run_async(lambda: scan_networks(state, rescan), done)

    def on_wifi_row_clicked(self, _, net):
        ssid = net["ssid"]
        if net["in_use"]:
            argv = disconnect_argv(self.conn_state, net)
            self.password_ssid = None
            self.rebuild_subpanel("Disconnecting…")
            self.run_async(lambda: (run_cmd(argv, timeout=6), self.snapshot()),
                           lambda res: self.finish_tile_action("wifi", *res))
            return

        saved = ssid if ssid in self.conn_state["saved_wifi"] else None
        if net["secured"] and not saved:
            self.password_ssid = ssid
            self.rebuild_subpanel()
            return
        self.connect_wifi(ssid, password=None, saved_profile=saved)

    def connect_wifi(self, ssid, password=None, saved_profile=None):
        if not ssid:
            return
        if password is not None and not password:
            self.set_error("Enter the Wi-Fi password to connect.")
            return
        self.password_ssid = None
        device = self.conn_state["wifi_dev"] if self.conn_state.get("wifi_backend") == "iwd" else None
        argv = wifi_connect_argv(ssid, password=password, saved_profile=saved_profile,
                                 iwd_device=device)
        self.rebuild_subpanel("Connecting…")

        def work():
            rc = run_cmd(argv, timeout=18)
            return rc, self.snapshot()

        def done(res):
            rc, snap = res
            if rc[0] != 0 and self.expanded_pane == "wifi":
                self.password_ssid = ssid
            self.finish_tile_action("wifi", rc, snap)

        self.run_async(work, done)


class BusyArc(Gtk.DrawingArea):
    """Animate only while mapped, in sync with the GTK frame clock."""
    def __init__(self):
        super().__init__(content_width=76, content_height=28, valign=Gtk.Align.CENTER)
        self.phase = 0
        self.set_draw_func(self.paint)
        self.tick = self.add_tick_callback(self.advance)

    def advance(self, widget, clock):
        self.phase = math.tau * (clock.get_frame_time() % 900000) / 900000
        widget.queue_draw()
        return GLib.SOURCE_CONTINUE

    def paint(self, widget, cr, width, height):
        color = widget.get_color()
        cr.translate(width / 2, height / 2)
        cr.set_line_width(2.6)
        step = math.tau * 0.75 / 72
        for i in range(72):
            angle = self.phase + i * step
            cr.set_source_rgba(color.red, color.green, color.blue, color.alpha * (i + 1) / 72)
            cr.arc(0, 0, 9, angle, angle + step + 0.025)
            cr.stroke()

    def stop(self):
        if self.tick:
            self.remove_tick_callback(self.tick)
            self.tick = 0


class BluetoothPanel:
    """Inline list shared by Settings and the transient Quick Settings pane."""
    def __init__(self, host):
        self.host = host
        self.box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=7, margin_bottom=12)
        self.devices = []
        self.note = ""
        self.busy = None
        self.arc = None
        self.cooldown = 0
        self.closed = False

    def stop_arc(self):
        if self.arc:
            self.arc.stop()
            self.arc = None

    def close(self):
        self.closed = True
        self.stop_arc()
        if self.cooldown:
            GLib.source_remove(self.cooldown)
            self.cooldown = 0
        self.busy = None
        self.note = ""

    def unlock(self):
        self.cooldown = 0
        self.render()
        return GLib.SOURCE_REMOVE

    def refresh(self, scan=False, action=None, mac=None):
        state = self.host.conn_state
        if self.closed or self.note or (self.cooldown and action == "remove"):
            return
        if not state["bt_powered"]:
            self.devices = []
            self.render()
            return
        self.busy = mac if action else None
        self.note = {"pair": "Pairing…", "connect": "Connecting…",
                     "disconnect": "Disconnecting…", "remove": "Removing…"}.get(
                         action, "Scanning…" if scan else "Loading…")
        self.render()

        def work():
            result = network.bluetooth_action(action, mac) if action else None
            error = ""
            if result and (result[0] or "org.bluez.Error." in result[1]):
                details = (result[2] or result[1]).strip().splitlines()
                return self.devices, details[-1] if details else "Bluetooth action failed"
            if result and action in ("connect", "pair"):
                try:
                    audio.bluetooth_output(mac)
                except audio.AUDIO_ERRORS as exc:
                    error = str(exc)
            devices, refresh_error = network.bluetooth_devices(scan)
            return devices, error or refresh_error

        def loaded(result):
            if self.closed:
                return
            previous = {d["mac"]: (d["paired"], d["connected"]) for d in self.devices}
            devices, error = result
            if devices or not error:
                self.devices = devices
            # Sorting can move a different device under the same pointer.
            changed = any(d["mac"] in previous and previous[d["mac"]] != (d["paired"], d["connected"])
                          for d in self.devices)
            if changed or action:
                if self.cooldown:
                    GLib.source_remove(self.cooldown)
                self.cooldown = GLib.timeout_add(800, self.unlock)
            self.busy = None
            self.note = ""
            if error or action or scan:
                self.host.set_error(" ".join(error.split())[:120])
            self.render()

        self.host.run_async(work, loaded)

    def render(self):
        self.stop_arc()
        if self.closed:
            return
        while child := self.box.get_first_child():
            self.box.remove(child)
        state = self.host.conn_state
        header = Gtk.Box(spacing=8)
        header.append(Gtk.Label(label="Bluetooth Devices", xalign=0, hexpand=True, css_classes=["value"]))
        if self.note and not self.busy:
            header.append(Gtk.Label(label=self.note, css_classes=["subtle"]))
        scan = ui.button(label="Scan", css_classes=["action-btn"])
        scan.set_sensitive(state["bt_powered"] and not self.note)
        scan.connect("clicked", lambda *_: self.refresh(scan=True))
        header.append(scan)
        self.box.append(header)
        if not state["bt_powered"] or not self.devices:
            hint = ("No Bluetooth adapter detected." if not state["bt_available"] else
                    "Turn on Bluetooth to connect or pair devices." if not state["bt_powered"] else
                    "Scan for nearby devices.")
            self.box.append(Gtk.Label(label=hint, wrap=True, xalign=0, css_classes=["muted"]))
            return
        rows = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=5, sensitive=not self.note)
        for device in self.devices:
            row = Gtk.Box(spacing=6)
            row.append(Gtk.Image(icon_name=device["icon"] + "-symbolic", pixel_size=18))
            info = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, hexpand=True)
            info.append(ellipsized(device["name"], ["value"], 20))
            status = "Connected" if device["connected"] else "Paired" if device["paired"] else "Nearby"
            active = device["mac"] == self.busy
            info.append(Gtk.Label(label=self.note if active else status, xalign=0, css_classes=["subtle"]))
            row.append(info)
            if active:
                self.arc = BusyArc()
                row.append(self.arc)
                rows.append(row)
                continue
            primary = "Disconnect" if device["connected"] else "Connect" if device["paired"] else "Pair"
            for title in ([primary, "Remove"] if device["paired"] else [primary]):
                button = ui.button(label=title, css_classes=["action-btn"])
                if title == "Remove":
                    button.set_sensitive(not self.cooldown and not self.busy)
                button.connect("clicked", lambda _, a=title.lower(), m=device["mac"]:
                               self.refresh(action=a, mac=m))
                row.append(button)
            rows.append(row)
        self.box.append(Gtk.ScrolledWindow(child=rows, hscrollbar_policy=Gtk.PolicyType.NEVER,
                                           propagate_natural_height=True, max_content_height=180))


class HotspotPanel:
    def __init__(self, host, update):
        self.host = host
        self.update = update
        self.box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, margin_bottom=8)
        self.busy = self.reveal = False
        self.fallback_device = None
        self.error = ""
        self.password = secrets.token_urlsafe(12)
        self.ssid = "soopr-" + (socket.gethostname() or "arch").split(".")[0][:16]

    def subtitle(self):
        state = self.host.conn_state
        if self.busy:
            return "Stopping…" if state["hotspot_active"] else "Starting…"
        if self.error:
            return self.error
        if state["hotspot_active"]:
            return state.get("hotspot_detail") or f"Single-interface AP · {state['hotspot_ssid']}"
        return state.get("hotspot_hint") or "Off"

    def toggle(self, single=False):
        state = self.host.conn_state
        if self.busy or (not state["hotspot_active"] and state.get("hotspot_hint")):
            return
        if single and (not self.fallback_device or self.fallback_device != state["wifi_dev"]):
            return
        self.busy = True
        self.error = ""
        self.fallback_device = None
        self.update(state)

        def work():
            result = network.toggle_hotspot(state, self.ssid, self.password, single=single)
            if result[0] and not single:
                # Report startup diagnostics immediately, even when NM is slow to respond.
                return result, state
            try:
                return result, self.host.snapshot()
            except (OSError, ValueError, KeyError) as exc:
                return (1, "", str(exc)), state

        def finished(result):
            (code, out, err), snap = result
            self.busy = False
            if code:
                lines = (err or out).strip().splitlines()
                self.error = (lines[-1] if lines else "Hotspot action failed")[:220]
                if code == 3 and not single and not state["hotspot_active"]:
                    self.fallback_device = state["wifi_dev"]
                    self.error += " Single-interface mode pauses client Wi-Fi."
            self.update(snap)

        self.host.run_async(work, finished)

    def render(self):
        while child := self.box.get_first_child():
            self.box.remove(child)
        state = self.host.conn_state
        active = state["hotspot_active"]
        single = bool(not active and self.fallback_device and self.fallback_device == state["wifi_dev"])
        header = Gtk.Box(spacing=8)
        header.append(Gtk.Label(label="Personal Hotspot", xalign=0, hexpand=True, css_classes=["value"]))
        action = ui.button(label="Stop" if active else "Pause Wi-Fi & Start" if single else "Start",
                           css_classes=["action-btn", "primary"])
        action.set_sensitive(not self.busy and (active or not state.get("hotspot_hint")))
        action.connect("clicked", lambda *_: self.toggle(single))
        header.append(action)
        self.box.append(header)
        detail = self.subtitle()
        if detail == "Off":
            detail = f"Ready to share · {self.ssid}"
        self.box.append(Gtk.Label(label=detail, wrap=True, xalign=0, max_width_chars=42,
                                  css_classes=["muted"]))
        if state.get("hotspot_hint") or single:
            return
        key = state["hotspot_psk"] if active else self.password
        if not key:
            return
        row = Gtk.Box(spacing=6)
        row.append(ellipsized("Key  " + (key if self.reveal else "•" * 12), ["mono"], 24))
        reveal = ui.button(label="Hide" if self.reveal else "Show", css_classes=["action-btn"])
        reveal.connect("clicked", self.toggle_key)
        copy = ui.button(label="Copy", css_classes=["action-btn"])
        copy.connect("clicked", lambda *_: self.host.window.get_clipboard().set(key))
        row.append(reveal)
        row.append(copy)
        self.box.append(row)

    def toggle_key(self, *_):
        self.reveal = not self.reveal
        self.render()
