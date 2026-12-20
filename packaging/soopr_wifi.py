"""Shared inline GTK Wi-Fi browser. Hosts supply async dispatch and status updates."""
import soopr_ui as ui
from soopr_ui import Gtk
from gi.repository import Pango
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

    def scan_wifi(self, *, rescan=True):
        state = self.conn_state
        if not state.get("wifi_backend") or not state["wifi_enabled"]:
            self.rebuild_subpanel()
            return
        if rescan:
            self.set_error("")
        self.rebuild_subpanel("Scanning…")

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
