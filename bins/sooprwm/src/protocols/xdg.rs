use std::time::Duration;

use smithay::{
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy,
        find_popup_root_surface, get_popup_toplevel_coords,
    },
    input::{Seat, pointer::Focus},
    output::Output,
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_server::{
            Resource,
            protocol::{wl_output, wl_seat, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size},
    wayland::{
        compositor,
        foreign_toplevel_list::{ForeignToplevelListHandler, ForeignToplevelListState},
        fractional_scale::{self, FractionalScaleHandler},
        shell::xdg::{
            Configure, PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface,
            XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
            decoration::{XdgDecorationHandler, XdgDecorationState},
            dialog::{ToplevelDialogHint, XdgDialogHandler},
        },
        xdg_activation::{
            XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
        },
        xdg_system_bell::XdgSystemBellHandler,
        xdg_toplevel_icon::XdgToplevelIconHandler,
        xdg_toplevel_tag::XdgToplevelTagHandler,
    },
};
use soopr_config::{
    schema::{PlacementRule, WindowAnchor, WindowTier},
    truncate_match_subject, truncate_match_title,
};
use soopr_core::{
    animation::{ClosingAnimTrack, CubicBezier, PopinStyle, WindowAnimTrack},
    geometry::{LogicalRect, ResizeEdge, SizeConstraints},
    id::{WindowId, WorkspaceId},
    layout::{ElementInfo, LayoutOp, TargetMode, WindowPlacement, WorkspaceTarget},
    rules::{DynamicRuleOverrides, InitialRuleMode},
};
use soopr_ipc::WorkspaceMode;

use crate::{
    input::KeyboardFocusTarget,
    protocols::{compositor::resolve_surface_blur_region, layer::main_layer_surface_logical_rect},
    state::{BarEffects, BarMotion, ClosingLayer, State, WindowCore, WindowMode},
};

/// Maximum age (`10 seconds`) accepted for `xdg-activation-v1` tokens (`01_ARCHITECTURE.md` §5.2).
const MAX_ACTIVATION_TOKEN_AGE: Duration = Duration::from_secs(10);

fn is_top_right_popup(app_id: &str) -> bool {
    matches!(app_id, "soopr-power" | "soopr-quick-settings")
}

fn is_search_panel(app_id: &str) -> bool {
    matches!(app_id, "soopr-spotlight" | "soopr-clipboard")
}

fn search_panel_rect(area: LogicalRect, size: (f64, f64), dock_top: Option<f64>) -> LogicalRect {
    let width = size.0.min(area.width);
    let bottom = dock_top.map_or(area.y + area.height, |top| top - 10.);
    let height = size.1.min((bottom - area.y).max(1.));
    let y = if dock_top.is_some() {
        bottom - height
    } else {
        area.y + (area.height - height) * 0.62
    };
    LogicalRect::new(
        area.x + (area.width - width) * 0.5,
        y.max(area.y),
        width,
        height,
    )
}

fn dialog_constraints(constraints: SizeConstraints) -> bool {
    matches!(constraints.min_size, Some((w,h)) if w > 0.0 && h > 0.0)
        && constraints.min_size == constraints.max_size
}

fn classify_tier(
    rules: &[PlacementRule],
    app_id: &str,
    title: &str,
    dialog: bool,
    constraints: SizeConstraints,
) -> WindowTier {
    if dialog || is_search_panel(app_id) || dialog_constraints(constraints) {
        return WindowTier::Popup;
    }
    if let Some(tier) = rules
        .iter()
        .rev()
        .find(|rule| rule.tier.is_some() && rule.matches(app_id, title))
        .and_then(|rule| rule.tier)
    {
        return tier;
    }
    // Also support existing configurations created before the tier field.
    let app = truncate_match_subject(app_id).to_ascii_lowercase();
    if matches!(
        app.as_str(),
        "soopr-settings"
            | "soopr-wallpaper-picker"
            | "soopr-minimized-dock"
            | "soopr-power"
            | "soopr-quick-settings"
            | "soopr-launcher"
            | "soopr-clock"
            | "org.soopr.clock"
            | "org.gnome.nautilus.filechooser"
    ) || app.contains("polkit")
        || app.contains("policykit")
        || app.starts_with("xdg-desktop-portal-")
        || app.contains("filechooser")
        || matches!(
            title,
            "Open File" | "Save File" | "Save As" | "Select File" | "Choose File" | "Select Folder"
        )
    {
        WindowTier::Popup
    } else {
        WindowTier::Workspace
    }
}

struct InitialPlacement {
    tier: WindowTier,
    mode: InitialRuleMode,
    target_ws: Option<WorkspaceId>,
    info: ElementInfo,
    rect: Option<LogicalRect>,
    center: bool,
    anchor: Option<WindowAnchor>,
}

impl InitialPlacement {
    /// A fixed-size SSD client still needs its full requested content height.
    fn with_frame(mut self, decoration: Option<DecorationMode>) -> Self {
        if crate::state::frame_mode(self.tier, decoration) == Some(DecorationMode::ServerSide)
            && self.anchor.is_none()
            && matches!(self.mode, InitialRuleMode::Floating)
        {
            let inset = f64::from(crate::state::HEADER_HEIGHT);
            self.info.constraints =
                framed_constraints(self.info.constraints, crate::state::HEADER_HEIGHT);
            if let Some((_, h)) = &mut self.info.preferred_floating_size {
                *h += inset;
                if let Some(rect) = &mut self.rect {
                    rect.height += inset;
                }
            }
        }
        self
    }
}

fn popup_area(handle: &Output) -> LogicalRect {
    let origin = handle.current_location();
    let zone = smithay::desktop::layer_map_for_output(handle).non_exclusive_zone();
    LogicalRect::new(
        f64::from(origin.x) + f64::from(zone.loc.x),
        f64::from(origin.y) + f64::from(zone.loc.y),
        f64::from(zone.size.w),
        f64::from(zone.size.h),
    )
}

/// Use the actual lower edge of Waybar. The exclusive zone may include a
/// bottom margin or a second reservation, neither belongs in the seam.
fn bar_popup_area(handle: &Output) -> LogicalRect {
    let area = popup_area(handle);
    let bar = {
        let map = smithay::desktop::layer_map_for_output(handle);
        map.layers()
            .find(|l| l.namespace() == "waybar")
            .and_then(|l| map.layer_geometry(l))
    };
    let Some(bar) = bar.filter(|g| g.size.h > 0 && g.size.w > 0) else {
        return area;
    };
    let origin = handle.current_location();
    let y = f64::from(origin.y + bar.loc.y + bar.size.h);
    LogicalRect::new(
        f64::from(origin.x + bar.loc.x),
        y,
        f64::from(bar.size.w),
        (area.y + area.height - y).max(1.),
    )
}

fn top_popup_rect(
    area: LogicalRect,
    (width, height): (f64, f64),
    anchor: WindowAnchor,
    cursor_x: f64,
) -> LogicalRect {
    // Leave the Waybar endcap and the concave fillet clear on both sides.
    let margin = 26_f64.min(area.width * 0.5);
    let width = width.min((area.width - 2. * margin).max(1.));
    let left = area.x + margin;
    let right = (area.x + area.width - width - margin).max(left);
    let x = match anchor {
        WindowAnchor::TopLeft => left,
        WindowAnchor::TopRight => right,
        WindowAnchor::TopCursor => (cursor_x - width * 0.5).clamp(left, right),
    };
    LogicalRect::new(x, area.y, width, height.min(area.height.max(1.)))
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.core.protocols.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let surface_id = surface.wl_surface().id();
        let (app_id, title) = read_toplevel_metadata(&surface);
        let default_ws = self
            .core
            .layout
            .monitors
            .values()
            .next()
            .map(|m| m.active_workspace)
            .or_else(|| self.core.layout.detached_workspaces.first().copied());

        let win_id = self.core.windows.insert(WindowCore {
            toplevel: surface,
            decoration: None,
            foreign_toplevel_handle: None,
            app_id,
            title,
            mode: WindowMode::Tiled,
            tier: WindowTier::Workspace,
            parent: None,
            saved_floating_rect: None,
            sticky: false,
            always_on_top: false,
            snap: None,
            is_maximized: false,
            top_anchor: None,
            trigger_y: 0.,
            applied_workspace_mode: None,
            workspace: default_ws,
            is_mapped: false,
            is_urgent: false,
            is_modal_dialog: false,
            pending_fullscreen_request: false,
            is_resizing: false,
            is_dragging: false,
            render_rect: LogicalRect::default(),
            last_acked_size: None,
        });
        self.core.surface_to_window.insert(surface_id, win_id);

        tracing::debug!(?win_id, "Registered new unmapped xdg_toplevel");
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let surface_id = surface.wl_surface().id();
        let Some(win_id) = self.core.surface_to_window.remove(&surface_id) else {
            return;
        };
        self.core.rule_overrides.remove(win_id);
        self.core.forget_minimized(win_id);
        let removed_win = self.core.windows.remove(win_id);
        if let Some(ref w) = removed_win
            && let Some(ref ft_handle) = w.foreign_toplevel_handle
        {
            self.core
                .protocols
                .foreign_toplevel_list_state
                .remove_toplevel(ft_handle);
        }
        let was_mapped = removed_win.as_ref().is_some_and(|w| w.is_mapped);
        let (last_rect, last_mode, last_ws) = removed_win
            .map_or((LogicalRect::default(), WindowMode::Tiled, None), |w| {
                (w.render_rect, w.mode, w.workspace)
            });

        self.cleanup_window_visuals_and_spawn_closing(
            win_id, was_mapped, last_rect, last_mode, last_ws,
        );
        if self.core.popup_blur_ids.len() > 64 {
            self.core.popup_blur_ids.clear();
        }

        self.stop_capture_sessions_for_window(win_id);
        self.core.popups.cleanup();
        self.core.reap_children();

        if was_mapped {
            self.core.ipc.mark_window_closed(win_id);
            self.core
                .layout
                .apply(LayoutOp::RemoveWindow { window: win_id });
            self.sync_layout_and_focus();
        } else {
            self.refresh_idle_inhibition();
        }
        tracing::debug!(?win_id, was_mapped, "Cleaned up destroyed xdg_toplevel");
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        if let Some(&win_id) = self.core.surface_to_window.get(&surface.wl_surface().id())
            && let Some(win) = self.core.windows.get_mut(win_id)
        {
            let (app_id, _) = read_toplevel_metadata(&surface);
            if win.app_id != app_id {
                win.app_id = app_id;
                self.core.ipc.pending.minimized_dirty |= self.core.minimized.contains_key(&win_id);
                if let Some(ref ft) = win.foreign_toplevel_handle {
                    ft.send_app_id(&win.app_id);
                    ft.send_done();
                }
            }
            let dyn_rules = self.core.rules.evaluate_dynamic(
                truncate_match_subject(&win.app_id),
                truncate_match_title(&win.title),
            );
            if dyn_rules == DynamicRuleOverrides::default() {
                self.core.rule_overrides.remove(win_id);
            } else {
                self.core.rule_overrides.insert(win_id, dyn_rules);
            }
            self.core.ipc.mark_window_changed(win_id);
            self.sync_layout_and_focus();
        }
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(&win_id) = self.core.surface_to_window.get(&surface.wl_surface().id())
            && let Some(win) = self.core.windows.get_mut(win_id)
        {
            let (_, title) = read_toplevel_metadata(&surface);
            if win.title != title {
                win.title = title;
                self.core.ipc.pending.minimized_dirty |= self.core.minimized.contains_key(&win_id);
                if let Some(ref ft) = win.foreign_toplevel_handle {
                    ft.send_title(&win.title);
                    ft.send_done();
                }
            }
            let dyn_rules = self.core.rules.evaluate_dynamic(
                truncate_match_subject(&win.app_id),
                truncate_match_title(&win.title),
            );
            if dyn_rules == DynamicRuleOverrides::default() {
                self.core.rule_overrides.remove(win_id);
            } else {
                self.core.rule_overrides.insert(win_id, dyn_rules);
            }
            self.core.ipc.mark_window_changed(win_id);
            self.sync_layout_and_focus();
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        if let Err(err) = self.core.popups.track_popup(PopupKind::from(surface)) {
            tracing::warn!(error = %err, "Failed to track new xdg_popup in PopupManager");
        }
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        self.core.unmap_bar_surface(&surface.wl_surface().id());
        self.core.popups.cleanup();
        self.schedule_all_outputs_redraw();
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
        self.schedule_all_outputs_redraw();
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat): Option<Seat<Self>> = Seat::from_resource(&seat) else {
            return;
        };
        let kind = PopupKind::Xdg(surface);
        let Ok(root_surface) = find_popup_root_surface(&kind) else {
            return;
        };
        if self.is_session_locked() {
            let lock_target = self.core.outputs.values().find_map(|rt| {
                let ls = rt.lock_surface.as_ref()?;
                (ls.alive() && ls.wl_surface() == &root_surface)
                    .then(|| KeyboardFocusTarget::Lock(ls.clone()))
            });
            let Some(root_target) = lock_target else {
                // Reject popup grabs from background unlocked clients while session is locked!
                return;
            };
            if let Ok(mut grab) = self
                .core
                .popups
                .grab_popup(root_target, kind, &seat, serial)
                && let Some(keyboard) = seat.get_keyboard()
            {
                if keyboard.is_grabbed()
                    && !(keyboard.has_grab(serial)
                        || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
                {
                    grab.ungrab(PopupUngrabStrategy::All);
                    return;
                }
                keyboard.set_focus(self, grab.current_grab(), serial);
                keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
            }
            return;
        }
        let root_target = if let Some(&win_id) = self.core.surface_to_window.get(&root_surface.id())
        {
            self.core
                .windows
                .get(win_id)
                .map(|w| KeyboardFocusTarget::Toplevel(w.toplevel.clone()))
        } else {
            self.core
                .tracked_layers
                .get(&root_surface.id())
                .map(|t| KeyboardFocusTarget::Layer(t.desktop_layer.clone()))
        };
        let Some(root_target) = root_target else {
            return;
        };

        if let Ok(mut grab) = self
            .core
            .popups
            .grab_popup(root_target, kind, &seat, serial)
        {
            if let Some(keyboard) = seat.get_keyboard() {
                if keyboard.is_grabbed()
                    && !(keyboard.has_grab(serial)
                        || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
                {
                    grab.ungrab(PopupUngrabStrategy::All);
                    return;
                }
                keyboard.set_focus(self, grab.current_grab(), serial);
                keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
            }
            if let Some(pointer) = seat.get_pointer() {
                if pointer.is_grabbed()
                    && !(pointer.has_grab(serial)
                        || pointer
                            .has_grab(grab.previous_serial().unwrap_or_else(|| grab.serial())))
                {
                    grab.ungrab(PopupUngrabStrategy::All);
                    return;
                }
                pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
            }
        }
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat): Option<Seat<Self>> = Seat::from_resource(&seat) else {
            return;
        };
        let Some(&win_id) = self.core.surface_to_window.get(&surface.wl_surface().id()) else {
            return;
        };
        let Some(pointer) = seat.get_pointer() else {
            return;
        };
        if !pointer.has_grab(serial) {
            return;
        }
        let Some(start_data) = pointer.grab_start_data() else {
            return;
        };
        self.start_pointer_move_grab(win_id, start_data, serial);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        let Some(seat): Option<Seat<Self>> = Seat::from_resource(&seat) else {
            return;
        };
        let Some(&win_id) = self.core.surface_to_window.get(&surface.wl_surface().id()) else {
            return;
        };
        let Some(pointer) = seat.get_pointer() else {
            return;
        };
        if !pointer.has_grab(serial) {
            return;
        }
        let Some(start_data) = pointer.grab_start_data() else {
            return;
        };
        self.set_floating_maximized(win_id, false);
        let core_edges = map_xdg_resize_edge(edges);
        self.start_pointer_resize_grab(win_id, start_data, Some(core_edges), serial);
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(&id) = self.core.surface_to_window.get(&surface.wl_surface().id()) {
            let _ = self.minimize_window(id);
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(&id) = self.core.surface_to_window.get(&surface.wl_surface().id())
            && self.set_floating_maximized(id, true)
        {
            return;
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(&id) = self.core.surface_to_window.get(&surface.wl_surface().id())
            && self.set_floating_maximized(id, false)
        {
            return;
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        wl_output: Option<wl_output::WlOutput>,
    ) {
        let Some(&win_id) = self.core.surface_to_window.get(&surface.wl_surface().id()) else {
            return;
        };
        let is_mapped = self.core.windows.get(win_id).is_some_and(|w| w.is_mapped);

        if is_mapped {
            if self.core.minimized.contains_key(&win_id) || !self.core.is_workspace_window(win_id) {
                surface.send_configure();
                return;
            }
            // Optional output targeting requested by client:
            if let Some(ref wl_out) = wl_output
                && let Some(requested_out) = Output::from_resource(wl_out)
                && let Some(out_id) = self
                    .core
                    .outputs
                    .iter()
                    .find_map(|(id, rt)| (rt.output == requested_out).then_some(id))
                && let Some(mon) = self.core.layout.monitors.get(&out_id)
            {
                let dest_ws = mon.active_workspace;
                self.core.layout.apply(LayoutOp::MoveWindowToWorkspace {
                    window: win_id,
                    target: WorkspaceTarget::Id(dest_ws),
                    follow: false,
                });
            }

            self.core.layout.apply(LayoutOp::SetMode {
                window: win_id,
                mode: TargetMode::Fullscreen,
            });
            self.sync_layout_and_focus();
            if surface.is_initial_configure_sent() {
                surface.send_configure();
            }
        } else {
            if let Some(win) = self.core.windows.get_mut(win_id) {
                win.pending_fullscreen_request = true;
            }
            if surface.is_initial_configure_sent() {
                surface.send_configure();
            }
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        let Some(&win_id) = self.core.surface_to_window.get(&surface.wl_surface().id()) else {
            return;
        };
        let is_mapped = self.core.windows.get(win_id).is_some_and(|w| w.is_mapped);

        if is_mapped {
            if matches!(
                self.core.layout.window_placement(&win_id),
                Some(WindowPlacement::Fullscreen { .. })
            ) {
                self.core.layout.apply(LayoutOp::SetMode {
                    window: win_id,
                    mode: TargetMode::ToggleFullscreen,
                });
                self.sync_layout_and_focus();
            }
            if surface.is_initial_configure_sent() {
                surface.send_configure();
            }
        } else {
            if let Some(win) = self.core.windows.get_mut(win_id) {
                win.pending_fullscreen_request = false;
            }
            if surface.is_initial_configure_sent() {
                surface.send_configure();
            }
        }
    }

    fn ack_configure(&mut self, surface: WlSurface, configure: Configure) {
        if let Configure::Toplevel(ref cfg) = configure
            && let Some(&win_id) = self.core.surface_to_window.get(&surface.id())
        {
            tracing::trace!(
                ?win_id,
                serial = ?cfg.serial,
                size = ?cfg.state.size,
                "Client acknowledged xdg_toplevel configure"
            );
        }
    }
}

impl State {
    fn set_decoration(&mut self, toplevel: ToplevelSurface, mode: Option<DecorationMode>) {
        let Some(&id) = self.core.surface_to_window.get(&toplevel.wl_surface().id()) else {
            return;
        };
        let Some(win) = self.core.windows.get_mut(id) else {
            return;
        };
        // ServerSide remains negotiated while tiled: ClientSide would ask
        // the toolkit to draw its own frame. Placement decides the SSD inset.
        let mode = negotiated_decoration(mode);
        win.decoration = mode;
        toplevel.with_pending_state(|state| state.decoration_mode = mode);
        if win.is_mapped {
            if self.core.layout.window_placement(&id) == Some(WindowPlacement::Floating) {
                self.core.refresh_floating_constraints(id);
            }
            self.sync_layout_and_focus();
        }
        if toplevel.is_initial_configure_sent() {
            let _ = toplevel.send_pending_configure();
        }
    }
}

fn negotiated_decoration(request: Option<DecorationMode>) -> Option<DecorationMode> {
    request.map(|_| DecorationMode::ServerSide)
}

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.set_decoration(toplevel, Some(DecorationMode::ServerSide));
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
        self.set_decoration(toplevel, Some(mode));
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.set_decoration(toplevel, Some(DecorationMode::ServerSide));
    }

    fn decoration_destroyed(&mut self, toplevel: ToplevelSurface) {
        self.set_decoration(toplevel, None);
    }
}

impl XdgDialogHandler for State {
    fn dialog_hint_changed(&mut self, toplevel: ToplevelSurface, hint: ToplevelDialogHint) {
        if let Some(&win_id) = self.core.surface_to_window.get(&toplevel.wl_surface().id())
            && let Some(win) = self.core.windows.get_mut(win_id)
        {
            win.is_modal_dialog = matches!(hint, ToplevelDialogHint::Modal);
        }
    }
}

impl FractionalScaleHandler for State {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let preferred_scale = self.preferred_scale_for_surface(&surface);
        compositor::with_states(&surface, |states| {
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(preferred_scale);
            });
        });
    }
}

impl XdgActivationHandler for State {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.core.protocols.xdg_activation_state
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        // Reclaim any expired tokens first so `known_tokens` never grows unboundedly.
        self.core
            .protocols
            .xdg_activation_state
            .retain_tokens(|_, data| data.timestamp.elapsed() <= MAX_ACTIVATION_TOKEN_AGE);
        let _ = self
            .core
            .protocols
            .xdg_activation_state
            .remove_token(&token);

        if token_data.timestamp.elapsed() > MAX_ACTIVATION_TOKEN_AGE {
            tracing::debug!("Ignoring expired xdg_activation_v1 token (> 10s)");
            return;
        }

        let Some(&win_id) = self.core.surface_to_window.get(&surface.id()) else {
            return;
        };
        let is_mapped = self.core.windows.get(win_id).is_some_and(|w| w.is_mapped);
        if !is_mapped {
            return;
        }

        // Never allow `xdg_activation_v1` to steal focus while `ext-session-lock-v1` is active!
        if self.is_session_locked() {
            if let Some(win) = self.core.windows.get_mut(win_id)
                && !win.is_urgent
            {
                win.is_urgent = true;
                self.core.ipc.mark_window_urgency(win_id, true);
                self.sync_ext_workspaces();
            }
            return;
        }

        if self.core.layout.is_window_on_visible_workspace(&win_id) {
            if let Some(win) = self.core.windows.get_mut(win_id)
                && win.is_urgent
            {
                win.is_urgent = false;
                self.core.ipc.mark_window_urgency(win_id, false);
            }
            self.core.focused_on_demand_layer = None;
            self.core
                .layout
                .apply(LayoutOp::FocusWindow { window: win_id });
            self.sync_layout_and_focus();
        } else if let Some(win) = self.core.windows.get_mut(win_id) {
            // Different hidden workspace: flag `is_urgent` instead of stealing user's workspace!
            if !win.is_urgent {
                win.is_urgent = true;
                self.core.ipc.mark_window_urgency(win_id, true);
            }
            tracing::info!(
                ?win_id,
                app_id = %win.app_id,
                "Marked off-workspace window urgent via xdg_activation_v1"
            );
            self.sync_ext_workspaces();
            self.sync_layout_and_focus();
        }
    }
}

impl ForeignToplevelListHandler for State {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.core.protocols.foreign_toplevel_list_state
    }
}

impl XdgToplevelIconHandler for State {
    fn set_icon(&mut self, _toplevel: xdg_toplevel::XdgToplevel, wl_surface: WlSurface) {
        if let Some(&win_id) = self.core.surface_to_window.get(&wl_surface.id()) {
            self.core.ipc.mark_window_changed(win_id);
        }
    }
}

impl XdgToplevelTagHandler for State {
    fn set_tag(&mut self, toplevel: xdg_toplevel::XdgToplevel, _tag: String) {
        if let Some(win_id) = self
            .core
            .windows
            .iter()
            .find_map(|(id, w)| (*w.toplevel.xdg_toplevel() == toplevel).then_some(id))
        {
            self.core.ipc.mark_window_changed(win_id);
        }
    }

    fn set_description(&mut self, toplevel: xdg_toplevel::XdgToplevel, _description: String) {
        if let Some(win_id) = self
            .core
            .windows
            .iter()
            .find_map(|(id, w)| (*w.toplevel.xdg_toplevel() == toplevel).then_some(id))
        {
            self.core.ipc.mark_window_changed(win_id);
        }
    }
}

impl XdgSystemBellHandler for State {
    fn ring(&mut self, surface: Option<WlSurface>) {
        let Some(surf) = surface else {
            return;
        };
        let resolved_win_id = self
            .core
            .surface_to_window
            .get(&surf.id())
            .copied()
            .or_else(|| {
                let popup = self.core.popups.find_popup(&surf)?;
                let root = find_popup_root_surface(&popup).ok()?;
                self.core.surface_to_window.get(&root.id()).copied()
            });

        let Some(win_id) = resolved_win_id else {
            return;
        };
        if self.core.focused_window == Some(win_id) {
            return;
        }
        if let Some(win) = self.core.windows.get_mut(win_id)
            && win.is_mapped
            && !win.is_urgent
        {
            win.is_urgent = true;
            self.core.ipc.mark_window_urgency(win_id, true);
            self.sync_ext_workspaces();
            self.sync_layout_and_focus();
        }
    }
}

impl State {
    /// Resolves the output fractional scale appropriate for `surface`.
    #[must_use]
    pub fn preferred_scale_for_surface(&self, surface: &WlSurface) -> f64 {
        if let Some(&win_id) = self.core.surface_to_window.get(&surface.id())
            && let Some(ws_id) = self.core.layout.window_workspace(&win_id)
            && let Some(mon) = self
                .core
                .layout
                .monitors
                .values()
                .find(|m| m.active_workspace == ws_id)
        {
            return mon.scale.as_f64();
        }
        if let Some(out_id) = self.core.layout.focused_output
            && let Some(out_rt) = self.core.outputs.get(out_id)
        {
            return out_rt.output.current_scale().fractional_scale();
        }
        self.core
            .outputs
            .values()
            .next()
            .map_or(1.0, |rt| rt.output.current_scale().fractional_scale())
    }

    /// Handles `wl_surface.commit` for an `xdg_toplevel` strictly obeying `xdg_wm_base` v7
    /// ack-before-commit semantics via `with_committed_state` (`last_acked`).
    pub fn handle_toplevel_commit(&mut self, win_id: WindowId) {
        let Some((toplevel, was_mapped, is_modal, pending_fs, decoration)) =
            self.core.windows.get(win_id).map(|w| {
                (
                    w.toplevel.clone(),
                    w.is_mapped,
                    w.is_modal_dialog,
                    w.pending_fullscreen_request,
                    w.decoration,
                )
            })
        else {
            return;
        };

        let (app_id, title) = read_toplevel_metadata(&toplevel);
        let constraints = read_size_constraints(&toplevel);
        if was_mapped
            && self.core.layout.window_placement(&win_id) == Some(WindowPlacement::Floating)
        {
            self.core.refresh_floating_constraints(win_id);
        }
        let parent_surface = toplevel.parent();
        let parent = parent_surface
            .as_ref()
            .and_then(|p| self.core.surface_to_window.get(&p.id()).copied());
        let mut relationship_changed = false;
        if let Some(win) = self.core.windows.get_mut(win_id) {
            relationship_changed = win.parent != parent;
            win.parent = parent;
            if was_mapped
                && win.tier == WindowTier::Workspace
                && (parent_surface.is_some() || is_modal || dialog_constraints(constraints))
            {
                win.tier = WindowTier::Popup;
                relationship_changed = true;
            }
        }

        let committed_state_size = toplevel.with_committed_state(|state| state.map(|s| s.size));

        match committed_state_size {
            Some(acked_size) => {
                self.core.clock.sync_live();
                let dyn_rules = self.core.rules.evaluate_dynamic(
                    truncate_match_subject(&app_id),
                    truncate_match_title(&title),
                );
                if dyn_rules == DynamicRuleOverrides::default() {
                    self.core.rule_overrides.remove(win_id);
                } else {
                    self.core.rule_overrides.insert(win_id, dyn_rules);
                }

                let surface_bounds = compositor::with_states(toplevel.wl_surface(), |states| {
                    let mut guard = states.cached_state.get::<SurfaceCachedState>();
                    guard.current().geometry.map(|g| {
                        Rectangle::new(
                            (0, 0).into(),
                            (
                                g.loc.x.saturating_add(g.size.w).max(1),
                                g.loc.y.saturating_add(g.size.h).max(1),
                            )
                                .into(),
                        )
                    })
                })
                .or_else(|| acked_size.map(|s| Rectangle::new((0, 0).into(), s)))
                .unwrap_or_else(|| Rectangle::new((0, 0).into(), (8192, 8192).into()));
                if let Some(rects) =
                    resolve_surface_blur_region(toplevel.wl_surface(), surface_bounds)
                {
                    self.core.blur_regions.insert(win_id, rects);
                } else {
                    self.core.blur_regions.remove(win_id);
                }

                if let Some(win) = self.core.windows.get_mut(win_id) {
                    if win.app_id != app_id {
                        win.app_id.clone_from(&app_id);
                        if let Some(ref ft) = win.foreign_toplevel_handle {
                            ft.send_app_id(&win.app_id);
                            ft.send_done();
                        }
                    }
                    if win.title != title {
                        win.title.clone_from(&title);
                        if let Some(ref ft) = win.foreign_toplevel_handle {
                            ft.send_title(&win.title);
                            ft.send_done();
                        }
                    }
                    win.last_acked_size = acked_size;
                }

                if !was_mapped {
                    let ft_handle = self
                        .core
                        .protocols
                        .foreign_toplevel_list_state
                        .new_toplevel::<Self>(title.clone(), app_id.clone());
                    ft_handle.user_data().insert_if_missing(|| win_id);

                    let InitialPlacement {
                        tier,
                        mode,
                        target_ws,
                        info,
                        rect,
                        center,
                        anchor,
                    } = self
                        .initial_placement(
                            &app_id,
                            &title,
                            parent,
                            parent_surface.is_some() || is_modal,
                            pending_fs,
                            constraints,
                        )
                        .with_frame(decoration);
                    let workspace_mode = target_ws.map(|id| self.core.workspace_mode(id));
                    if let Some(win) = self.core.windows.get_mut(win_id) {
                        win.tier = tier;
                        let trigger = self.core.pointer.current_location();
                        win.top_anchor = anchor.map(|a| (a, trigger.x));
                        win.trigger_y = trigger.y;
                        win.applied_workspace_mode = workspace_mode;
                        win.is_mapped = true;
                        win.pending_fullscreen_request = false;
                        win.foreign_toplevel_handle = Some(ft_handle);
                    }
                    self.core.focused_on_demand_layer = None;

                    let op = match mode {
                        InitialRuleMode::Tiled => LayoutOp::InsertTiled {
                            window: win_id,
                            info,
                            target_ws,
                        },
                        InitialRuleMode::Floating => LayoutOp::InsertFloating {
                            window: win_id,
                            info,
                            rect,
                            center,
                            target_ws,
                        },
                        InitialRuleMode::Fullscreen => LayoutOp::InsertFullscreen {
                            window: win_id,
                            info,
                            target_ws,
                            was_floating: workspace_mode == Some(WorkspaceMode::Floating),
                        },
                    };
                    self.core.apply_preserving_fullscreen(op);

                    let assigned_ws = self.core.layout.window_workspace(&win_id);
                    let assigned_mode = self
                        .core
                        .layout
                        .window_placement(&win_id)
                        .map_or(WindowMode::Tiled, WindowMode::from);

                    if let Some(win) = self.core.windows.get_mut(win_id) {
                        win.workspace = assigned_ws;
                        win.mode = assigned_mode;
                        tracing::info!(
                            ?win_id,
                            app_id = %win.app_id,
                            title = %win.title,
                            mode = ?win.mode,
                            workspace = ?win.workspace,
                            acked_size = ?win.last_acked_size,
                            "Mapped xdg_toplevel into layout"
                        );
                    }
                    self.core.ipc.mark_window_changed(win_id);
                    self.core.ipc.mark_workspaces_dirty();
                    self.notify_window_capture_damage(win_id);
                    self.sync_layout_and_focus();
                } else if self.core.minimized.contains_key(&win_id) {
                    self.core.ipc.pending.minimized_dirty |= relationship_changed;
                } else if relationship_changed {
                    self.core.ipc.mark_workspaces_dirty();
                    self.notify_window_capture_damage(win_id);
                    self.sync_layout_and_focus();
                } else if (is_top_right_popup(&app_id) || is_search_panel(&app_id))
                    && let Some((width, height)) = constraints.min_size
                    && self.core.windows.get(win_id).is_some_and(|win| {
                        (win.top_anchor.is_some() || is_search_panel(&app_id))
                            && (win.render_rect.width, win.render_rect.height) != (width, height)
                    })
                {
                    // A failed action adds a status row to the fixed-size grid.
                    self.sync_layout_and_focus();
                    self.notify_window_capture_damage(win_id);
                } else {
                    self.notify_window_capture_damage(win_id);
                    self.refresh_idle_inhibition();
                    self.schedule_all_outputs_redraw();
                }
            }
            None => {
                if was_mapped {
                    self.core.forget_minimized(win_id);
                    let mut last_rect = LogicalRect::default();
                    let mut last_mode = WindowMode::Tiled;
                    let mut last_ws = None;
                    let removed_ft = self.core.windows.get_mut(win_id).and_then(|win| {
                        last_rect = win.render_rect;
                        last_mode = win.mode;
                        last_ws = win.workspace;
                        win.is_mapped = false;
                        win.snap = None;
                        win.is_maximized = false;
                        win.last_acked_size = None;
                        win.foreign_toplevel_handle.take()
                    });
                    if let Some(ft) = removed_ft {
                        self.core
                            .protocols
                            .foreign_toplevel_list_state
                            .remove_toplevel(&ft);
                    }
                    self.stop_capture_sessions_for_window(win_id);
                    self.cleanup_window_visuals_and_spawn_closing(
                        win_id, true, last_rect, last_mode, last_ws,
                    );
                    self.core.ipc.mark_window_closed(win_id);
                    self.core
                        .layout
                        .apply(LayoutOp::RemoveWindow { window: win_id });
                    self.sync_layout_and_focus();
                }

                if !toplevel.is_initial_configure_sent() {
                    let InitialPlacement {
                        mode: initial_mode,
                        target_ws,
                        info,
                        rect,
                        center,
                        ..
                    } = self
                        .initial_placement(
                            &app_id,
                            &title,
                            parent,
                            parent_surface.is_some() || is_modal,
                            pending_fs,
                            constraints,
                        )
                        .with_frame(decoration);
                    let predicted_size =
                        if !is_modal && parent.is_none() && app_id == "soopr-launcher" {
                            self.core
                                .layout
                                .predict_fullscreen_configure_size(target_ws)
                        } else if app_id == "soopr-minimized-dock"
                            || is_top_right_popup(&app_id)
                            || is_search_panel(&app_id)
                        {
                            (0, 0)
                        } else {
                            match initial_mode {
                                InitialRuleMode::Tiled => {
                                    self.core.layout.predict_insert_configure_size(target_ws)
                                }
                                InitialRuleMode::Floating => {
                                    self.core.layout.predict_floating_configure_size(
                                        info,
                                        rect.map(|r| (r.width, r.height)),
                                        center,
                                        target_ws,
                                    )
                                }
                                InitialRuleMode::Fullscreen => self
                                    .core
                                    .layout
                                    .predict_fullscreen_configure_size(target_ws),
                            }
                        };

                    let placement = match initial_mode {
                        InitialRuleMode::Tiled => WindowPlacement::Tiled,
                        InitialRuleMode::Floating => WindowPlacement::Floating,
                        InitialRuleMode::Fullscreen => WindowPlacement::Fullscreen {
                            was_floating: false,
                        },
                    };
                    let Some(win) = self.core.windows.get(win_id) else {
                        return;
                    };
                    toplevel.with_pending_state(|pending| {
                        pending.size = (predicted_size != (0, 0))
                            .then(|| win.client_size(placement, predicted_size));
                        pending.decoration_mode = win.decoration;
                        pending
                            .capabilities
                            .set(xdg_toplevel::WmCapabilities::Minimize);
                        pending
                            .capabilities
                            .set(xdg_toplevel::WmCapabilities::Maximize);
                        apply_xdg_placement_states(pending, placement, true, false, false);
                        if win.is_overlay() {
                            pending.states.set(xdg_toplevel::State::Fullscreen);
                        }
                    });
                    toplevel.send_configure();
                }
            }
        }
    }

    /// Predict and map with exactly the same rules, including the parent's workspace.
    fn initial_placement(
        &mut self,
        app_id: &str,
        title: &str,
        parent: Option<WindowId>,
        dialog: bool,
        pending_fs: bool,
        constraints: SizeConstraints,
    ) -> InitialPlacement {
        let tier = classify_tier(
            &self.core.placement_rules,
            app_id,
            title,
            dialog,
            constraints,
        );
        let rule = self
            .core
            .rules
            .evaluate_static(truncate_match_subject(app_id), truncate_match_title(title));
        let target_ws = parent
            .and_then(|id| self.core.layout.window_workspace(&id))
            .or_else(|| {
                self.resolve_rule_target_workspace(rule.workspace.as_ref(), rule.monitor.as_deref())
            })
            .or_else(|| self.core.active_workspace_id());
        let workspace_mode = target_ws.map_or_else(
            || self.core.default_workspace_mode(),
            |id| self.core.workspace_mode(id),
        );
        let mode = if tier == WindowTier::Popup {
            InitialRuleMode::Floating
        } else if pending_fs || matches!(rule.initial_mode, Some(InitialRuleMode::Fullscreen)) {
            InitialRuleMode::Fullscreen
        } else if workspace_mode == WorkspaceMode::Floating {
            InitialRuleMode::Floating
        } else {
            InitialRuleMode::Tiled
        };
        let anchor = self
            .core
            .placement_rules
            .iter()
            .rev()
            .find(|r| r.anchor.is_some() && r.matches(app_id, title))
            .and_then(|r| r.anchor)
            .or_else(|| {
                (is_top_right_popup(app_id) || matches!(app_id, "soopr-clock" | "org.soopr.Clock"))
                    .then_some(WindowAnchor::TopRight)
            });
        // Fixed-size GTK popups supply their own natural size at map.
        let rect = rule
            .size
            .or_else(|| {
                constraints
                    .min_size
                    .filter(|_| anchor.is_some() && dialog_constraints(constraints))
            })
            .map(|(w, h)| LogicalRect::new(0., 0., w, h))
            .or_else(|| {
                if tier == WindowTier::Popup || !matches!(mode, InitialRuleMode::Floating) {
                    return None;
                }
                let id = target_ws?;
                let index = self
                    .core
                    .layout
                    .workspaces
                    .get(id)?
                    .elements
                    .keys()
                    .filter(|&&wid| self.core.is_workspace_window(wid))
                    .count();
                self.core.cascade_rect(id, index)
            });
        InitialPlacement {
            tier,
            mode,
            target_ws,
            rect,
            info: ElementInfo {
                constraints,
                preferred_floating_size: rule.size,
            },
            anchor,
            center: anchor.is_none() && (rule.center || tier == WindowTier::Popup),
        }
    }

    fn resolve_rule_target_workspace(
        &mut self,
        ws_spec: Option<&soopr_core::rules::WorkspaceTargetSpec>,
        monitor_name: Option<&str>,
    ) -> Option<WorkspaceId> {
        if let Some(spec) = ws_spec {
            let target = WorkspaceTarget::from(spec.clone());
            return Some(self.core.layout.ensure_workspace_target(&target));
        }
        if let Some(mon_name) = monitor_name
            && let Some(out_id) = self
                .core
                .outputs
                .iter()
                .find_map(|(id, rt)| (rt.output.name() == mon_name).then_some(id))
            && let Some(mon) = self.core.layout.monitors.get(&out_id)
        {
            return Some(mon.active_workspace);
        }
        None
    }

    /// Synchronizes `Layout<WindowId>` window geometries, `WindowMode`, `xdg_toplevel` pending
    /// states, and seat keyboard focus without redundant Wayland configure traffic.
    pub fn sync_layout_and_focus(&mut self) {
        self.core.clock.sync_live();
        self.core.sync_workspace_slides();
        let tracked_ids: Vec<WindowId> = self.core.windows.keys().collect();
        self.core.sync_workspace_modes(&tracked_ids);
        self.sync_mode_osd();
        let all_active = self.core.layout.all_active_windows_for_configure();
        let new_focus = self.core.layout.focused_window();

        // Keep `workspace` and `mode` accurate even for windows on hidden/detached workspaces.
        for id in tracked_ids {
            let ws_opt = self.core.layout.window_workspace(&id);
            let mode_opt = self.core.layout.window_placement(&id).map(WindowMode::from);
            let mut cleared_urgent = false;
            let mut metadata_changed = false;

            if let Some(win) = self.core.windows.get_mut(id)
                && win.is_mapped
            {
                if win.workspace != ws_opt {
                    win.workspace = ws_opt;
                    metadata_changed = true;
                }
                if let Some(m) = mode_opt
                    && win.mode != m
                {
                    win.mode = m;
                    metadata_changed = true;
                }
                if new_focus == Some(id) && win.is_urgent {
                    win.is_urgent = false;
                    cleared_urgent = true;
                }
            }
            if cleared_urgent {
                self.core.ipc.mark_window_urgency(id, false);
            }
            if metadata_changed {
                self.core.ipc.mark_window_changed(id);
            }
        }

        self.core.clock.sync_live();
        let now = self.core.clock.now();
        let anims_cfg = &self.core.config.animations;
        let anims_enabled = anims_cfg.enabled;
        let open_dur = Duration::from_millis(u64::from(anims_cfg.window_open.duration_ms));
        let open_curve =
            CubicBezier::from_name_or_map(&anims_cfg.window_open.curve, &anims_cfg.curves);
        let open_style = PopinStyle::parse(anims_cfg.window_open.style.as_deref());
        let move_dur = Duration::from_millis(u64::from(anims_cfg.window_move.duration_ms));
        let move_curve =
            CubicBezier::from_name_or_map(&anims_cfg.window_move.curve, &anims_cfg.curves);
        let fade_dur = Duration::from_millis(u64::from(anims_cfg.fade.duration_ms));
        let fade_curve = CubicBezier::from_name_or_map(&anims_cfg.fade.curve, &anims_cfg.curves);

        for (out_id, mut item) in all_active {
            // Floating layout clamps to gaps + borders. Bar popups instead use
            // layer reservations and their own margins after size snapping.
            let mut anchored = false;
            if item.placement == WindowPlacement::Floating
                && let Some(win) = self
                    .core
                    .windows
                    .get(item.window)
                    .filter(|w| !w.is_maximized)
                && let Some(mon) = self.core.layout.monitors.get(&out_id)
            {
                if win.is_overlay() {
                    item.render_rect = mon.logical_rect;
                    anchored = true;
                } else if is_search_panel(&win.app_id) {
                    let area = self
                        .core
                        .outputs
                        .get(out_id)
                        .map_or(mon.logical_rect, |rt| popup_area(&rt.output));
                    let size = read_size_constraints(&win.toplevel)
                        .min_size
                        .filter(|(w, h)| *w > 0. && *h > 0.)
                        .unwrap_or((item.render_rect.width, item.render_rect.height));
                    let dock_top = self
                        .core
                        .dock
                        .frame
                        .as_ref()
                        .filter(|_| self.core.dock.output == Some(out_id))
                        .map(|frame| frame.glass_bounds().y);
                    item.render_rect = search_panel_rect(area, size, dock_top);
                    anchored = true;
                } else if let Some((anchor, x)) = win.top_anchor {
                    let area = self
                        .core
                        .outputs
                        .get(out_id)
                        .map_or(mon.logical_rect, |rt| bar_popup_area(&rt.output));
                    let mut size = (item.render_rect.width, item.render_rect.height);
                    if (win.app_id == "soopr-minimized-dock" || is_top_right_popup(&win.app_id))
                        && let Some(natural) = read_size_constraints(&win.toplevel).min_size
                        && natural.0 > 0.
                        && natural.1 > 0.
                    {
                        size = natural;
                    }
                    item.render_rect = top_popup_rect(area, size, anchor, x);
                    // Without a bar there is no seam to attach to.
                    if area.y == mon.logical_rect.y {
                        item.render_rect.y +=
                            8_f64.min((area.height - item.render_rect.height).max(0.));
                    }
                    anchored = true;
                }
                if anchored {
                    item.configure_size = (
                        item.render_rect.width.round() as i32,
                        item.render_rect.height.round() as i32,
                    );
                }
            }
            let effective_focused = item.is_focused && self.core.focused_on_demand_layer.is_none();
            let (target_opacity, border_start, border_end) =
                self.resolve_window_target_visuals(item.window, effective_focused);

            let mut geo_changed = false;
            let Some((prev_mode, is_resizing, is_dragging)) =
                self.core.windows.get_mut(item.window).map(|win| {
                    let prev_mode = win.mode;
                    let next_mode = WindowMode::from(item.placement);
                    if win.render_rect != item.render_rect || win.mode != next_mode {
                        geo_changed = true;
                    }
                    win.render_rect = item.render_rect;
                    win.mode = next_mode;
                    let is_resizing = win.is_resizing;
                    let is_dragging = win.is_dragging;

                    let desired_size = win.client_size(item.placement, item.configure_size);
                    win.toplevel.with_pending_state(|pending| {
                        pending.size = Some(desired_size);
                        pending.decoration_mode = win.decoration;
                        apply_xdg_placement_states(
                            pending,
                            item.placement,
                            effective_focused,
                            is_resizing,
                            win.is_maximized,
                        );
                        if win.is_overlay() {
                            pending.states.set(xdg_toplevel::State::Fullscreen);
                        }
                    });

                    if win.toplevel.is_initial_configure_sent() {
                        let _ = win.toplevel.send_pending_configure();
                    }
                    (prev_mode, is_resizing, is_dragging)
                })
            else {
                continue;
            };

            let next_mode = WindowMode::from(item.placement);
            let is_fullscreen = matches!(next_mode, WindowMode::Fullscreen { .. });
            let was_fullscreen = matches!(prev_mode, WindowMode::Fullscreen { .. });

            if let Some(track) = self.core.anim_tracks.get_mut(item.window) {
                if !anims_enabled || is_fullscreen || was_fullscreen {
                    track.snap_all(item.render_rect, target_opacity, border_start, border_end);
                } else {
                    // An unchanged configure must not restart a drop-in or replace
                    // it with the move/focus duration during the first commits.
                    if is_resizing || is_dragging || (anchored && open_dur.is_zero()) {
                        track.snap_rect(item.render_rect);
                    } else if !anchored || track.rect.target() != item.render_rect {
                        if move_dur.is_zero() {
                            track.snap_rect(item.render_rect);
                        } else {
                            track.retarget_rect(item.render_rect, now, move_dur, move_curve);
                        }
                    }
                    let keep_fade = anchored && track.opacity.target() == target_opacity;
                    if fade_dur.is_zero() {
                        if !keep_fade {
                            track.opacity.snap_to(target_opacity);
                        }
                        track.border_start.snap_to(border_start);
                        track.border_end.snap_to(border_end);
                    } else {
                        if !keep_fade {
                            track.retarget_opacity(target_opacity, now, fade_dur, fade_curve);
                        }
                        track.retarget_border(border_start, border_end, now, fade_dur, fade_curve);
                    }
                }
            } else {
                // Bar and shell overlays start only once a renderable buffer exists.
                let new_track = if anchored || !anims_enabled || is_fullscreen {
                    WindowAnimTrack::settled(
                        item.render_rect,
                        target_opacity,
                        border_start,
                        border_end,
                    )
                } else {
                    WindowAnimTrack::new_open(
                        item.render_rect,
                        target_opacity,
                        border_start,
                        border_end,
                        now,
                        open_dur,
                        open_curve,
                        open_style,
                        fade_dur,
                        fade_curve,
                    )
                };
                self.core.anim_tracks.insert(item.window, new_track);
            }

            if geo_changed {
                self.core.ipc.mark_window_changed(item.window);
            }
        }

        let desired_kb_target = self.resolve_desired_keyboard_focus(new_focus);

        let keyboard = self.core.keyboard.clone();
        if !keyboard.is_grabbed() && keyboard.current_focus() != desired_kb_target {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.set_focus(self, desired_kb_target, serial);
        }
        self.core.focused_window = new_focus;
        self.sync_ext_workspaces();
        self.refresh_idle_inhibition();

        self.schedule_all_outputs_redraw();
    }

    fn resolve_window_target_visuals(
        &self,
        win_id: WindowId,
        is_focused: bool,
    ) -> (f32, [f32; 4], [f32; 4]) {
        let dyn_rule = self
            .core
            .rule_overrides
            .get(win_id)
            .copied()
            .unwrap_or_default();
        let target_opacity = if let Some(pair) = dyn_rule.opacity {
            if is_focused {
                pair.active
            } else {
                pair.inactive
            }
        } else {
            1.0_f32
        };
        let is_urgent = self.core.windows.get(win_id).is_some_and(|w| w.is_urgent);
        let (border_start, border_end) = if is_urgent {
            let u = self.core.theme_anim.urgent_border.target();
            (u, u)
        } else if let Some(override_col) = dyn_rule.border_color {
            (override_col, override_col)
        } else if is_focused {
            (
                self.core.theme_anim.active_border_start.target(),
                self.core.theme_anim.active_border_end.target(),
            )
        } else {
            let inact = self.core.theme_anim.inactive_border.target();
            (inact, inact)
        };
        (target_opacity, border_start, border_end)
    }

    fn cleanup_window_visuals_and_spawn_closing(
        &mut self,
        win_id: WindowId,
        was_mapped: bool,
        last_rect: LogicalRect,
        last_mode: WindowMode,
        last_ws: Option<WorkspaceId>,
    ) {
        let regions = self.core.blur_regions.remove(win_id);
        let removed_track = self.core.anim_tracks.remove(win_id);
        let removed_visual = self.core.window_visuals.remove(win_id);

        if !was_mapped || matches!(last_mode, WindowMode::Fullscreen { .. }) {
            return;
        }
        let anims = &self.core.config.animations;
        let close_dur = BarMotion::Retract.duration(anims);
        if close_dur.is_zero() {
            return;
        }

        let Some(vis) = removed_visual else {
            return;
        };
        let Some((ctx_id, snapshot)) = vis.last_snapshot else {
            return;
        };

        self.core.clock.sync_live();
        let now = self.core.clock.now();
        let start_rect = removed_track.map_or(last_rect, |t| t.rect.value_at(now));
        let start_opacity = removed_track.map_or(1.0, |t| t.opacity.value_at(now));
        if start_rect.width < 1.0 || start_rect.height < 1.0 || start_opacity <= 0.001 {
            return;
        }

        let Some(ws) = last_ws else { return };
        let (layer, track, effects) = if let Some(bar) = vis.anchored {
            (
                if bar.overlay {
                    ClosingLayer::Overlay(ws)
                } else {
                    ClosingLayer::Anchored(ws)
                },
                BarMotion::Retract.track(start_rect, bar.compact, start_opacity, now, close_dur),
                Some(BarEffects {
                    fillets: vis.fillets,
                    blur: vis.popup_blur.unwrap_or(soopr_core::rules::BlurMode::None),
                    regions: if bar.overlay { None } else { regions },
                    mask: vis.popup_mask,
                    shadow: bar.shadow.then_some((vis.shadow, bar.focused)),
                    blur_ids: vis.blur_ids,
                }),
            )
        } else {
            let close_dur = Duration::from_millis(u64::from(anims.window_close.duration_ms));
            let curve = CubicBezier::from_name_or_map(&anims.window_close.curve, &anims.curves);
            let style = PopinStyle::parse(anims.window_close.style.as_deref());
            (
                ClosingLayer::Workspace(ws),
                ClosingAnimTrack::new(start_rect, start_opacity, now, close_dur, curve, style),
                vis.popup_blur.map(|blur| BarEffects {
                    fillets: None,
                    blur,
                    regions,
                    mask: vis.popup_mask,
                    shadow: None,
                    blur_ids: vis.blur_ids,
                }),
            )
        };
        self.core
            .enqueue_close(layer, ctx_id, snapshot, track, effects);
    }

    /// Constrains an `xdg_popup` within the logical bounds of its parent window's or layer-shell
    /// surface's output.
    pub fn unconstrain_popup(&self, popup: &PopupSurface) {
        let popup_kind = PopupKind::Xdg(popup.clone());
        let Ok(root) = find_popup_root_surface(&popup_kind) else {
            return;
        };

        let mut waybar = None;
        let resolved_bounds: Option<(LogicalRect, (i32, i32))> =
            if let Some(&win_id) = self.core.surface_to_window.get(&root.id()) {
                let Some(win) = self.core.windows.get(win_id) else {
                    return;
                };
                let out_rect = self
                    .core
                    .layout
                    .window_workspace(&win_id)
                    .and_then(|ws_id| {
                        if self.core.layout.active_special_workspace == Some(ws_id) {
                            self.core
                                .layout
                                .focused_output
                                .and_then(|oid| self.core.layout.monitors.get(&oid))
                                .map(|m| m.logical_rect)
                        } else {
                            self.core
                                .layout
                                .monitors
                                .values()
                                .find(|m| m.active_workspace == ws_id)
                                .map(|m| m.logical_rect)
                        }
                    })
                    .or_else(|| {
                        self.core
                            .layout
                            .monitors
                            .values()
                            .next()
                            .map(|m| m.logical_rect)
                    });
                out_rect.map(|r| {
                    (
                        r,
                        (
                            win.render_rect.x.round() as i32,
                            win.render_rect.y.round() as i32
                                + self
                                    .core
                                    .layout
                                    .window_placement(&win_id)
                                    .map_or(0, |placement| win.header_height(placement)),
                        ),
                    )
                })
            } else if let Some(tracked) = self.core.tracked_layers.get(&root.id()) {
                let out_rect = self.core.outputs.iter().find_map(|(oid, rt)| {
                    (rt.output == tracked.output)
                        .then(|| self.core.layout.monitors.get(&oid).map(|m| m.logical_rect))
                        .flatten()
                });
                let layer_rect =
                    main_layer_surface_logical_rect(&tracked.output, &tracked.desktop_layer);
                if tracked.desktop_layer.namespace() == "waybar"
                    && popup.get_parent_surface().as_ref() == Some(&root)
                {
                    waybar = Some(layer_rect);
                }
                out_rect.map(|r| {
                    (
                        r,
                        (layer_rect.x.round() as i32, layer_rect.y.round() as i32),
                    )
                })
            } else {
                None
            };

        let Some((out_rect, root_origin)) = resolved_bounds else {
            return;
        };

        let mut target = Rectangle::<i32, Logical>::new(
            Point::from((out_rect.x.round() as i32, out_rect.y.round() as i32)),
            Size::from((
                (out_rect.width.round() as i32).max(1),
                (out_rect.height.round() as i32).max(1),
            )),
        );
        target.loc -= get_popup_toplevel_coords(&popup_kind);
        target.loc -= Point::from(root_origin);

        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
            if let Some(bar) = waybar {
                let geo = &mut state.geometry;
                geo.loc.y = bar.height.round() as i32;
                let extra = (bar.width.round() as i32 - geo.size.w).max(0);
                let margin = 26.min(extra / 2);
                geo.loc.x = geo.loc.x.clamp(margin, extra - margin);
            }
        });
    }
}

fn apply_xdg_placement_states(
    pending: &mut smithay::wayland::shell::xdg::ToplevelState,
    placement: WindowPlacement,
    is_focused: bool,
    is_resizing: bool,
    is_maximized: bool,
) {
    if is_maximized && placement == WindowPlacement::Floating {
        pending.states.set(xdg_toplevel::State::Maximized);
    } else {
        pending.states.unset(xdg_toplevel::State::Maximized);
    }
    match placement {
        WindowPlacement::Tiled => {
            pending.states.unset(xdg_toplevel::State::Fullscreen);
            pending.states.set(xdg_toplevel::State::TiledLeft);
            pending.states.set(xdg_toplevel::State::TiledRight);
            pending.states.set(xdg_toplevel::State::TiledTop);
            pending.states.set(xdg_toplevel::State::TiledBottom);
        }
        WindowPlacement::Floating => {
            pending.states.unset(xdg_toplevel::State::Fullscreen);
            pending.states.unset(xdg_toplevel::State::TiledLeft);
            pending.states.unset(xdg_toplevel::State::TiledRight);
            pending.states.unset(xdg_toplevel::State::TiledTop);
            pending.states.unset(xdg_toplevel::State::TiledBottom);
        }
        WindowPlacement::Fullscreen { .. } => {
            pending.states.set(xdg_toplevel::State::Fullscreen);
            pending.states.unset(xdg_toplevel::State::TiledLeft);
            pending.states.unset(xdg_toplevel::State::TiledRight);
            pending.states.unset(xdg_toplevel::State::TiledTop);
            pending.states.unset(xdg_toplevel::State::TiledBottom);
        }
    }

    if is_focused {
        pending.states.set(xdg_toplevel::State::Activated);
    } else {
        pending.states.unset(xdg_toplevel::State::Activated);
    }

    if is_resizing {
        pending.states.set(xdg_toplevel::State::Resizing);
    } else {
        pending.states.unset(xdg_toplevel::State::Resizing);
    }
}

fn map_xdg_resize_edge(edge: xdg_toplevel::ResizeEdge) -> ResizeEdge {
    match edge {
        xdg_toplevel::ResizeEdge::Top => ResizeEdge::Top,
        xdg_toplevel::ResizeEdge::Bottom => ResizeEdge::Bottom,
        xdg_toplevel::ResizeEdge::Left => ResizeEdge::Left,
        xdg_toplevel::ResizeEdge::Right => ResizeEdge::Right,
        xdg_toplevel::ResizeEdge::TopLeft => ResizeEdge::TopLeft,
        xdg_toplevel::ResizeEdge::TopRight => ResizeEdge::TopRight,
        xdg_toplevel::ResizeEdge::BottomLeft => ResizeEdge::BottomLeft,
        xdg_toplevel::ResizeEdge::BottomRight => ResizeEdge::BottomRight,
        _ => ResizeEdge::BottomRight,
    }
}

fn read_toplevel_metadata(surface: &ToplevelSurface) -> (String, String) {
    compositor::with_states(surface.wl_surface(), |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .and_then(|m| m.lock().ok())
            .map(|role| {
                (
                    role.app_id.clone().unwrap_or_default(),
                    role.title.clone().unwrap_or_default(),
                )
            })
            .unwrap_or_default()
    })
}

fn framed_constraints(mut hints: SizeConstraints, header: i32) -> SizeConstraints {
    for (_, h) in [&mut hints.min_size, &mut hints.max_size]
        .into_iter()
        .flatten()
    {
        if *h > 0. {
            *h += f64::from(header);
        }
    }
    hints
}

impl crate::state::CoreState {
    pub(crate) fn refresh_floating_constraints(&mut self, id: WindowId) {
        let Some(win) = self.windows.get(id) else {
            return;
        };
        let Some(ws) = self.layout.window_workspace(&id) else {
            return;
        };
        if let Some(info) = self
            .layout
            .workspaces
            .get_mut(ws)
            .and_then(|ws| ws.elements.get_mut(&id))
        {
            info.constraints = framed_constraints(
                read_size_constraints(&win.toplevel),
                win.header_height(WindowPlacement::Floating),
            );
        }
    }
}

fn read_size_constraints(surface: &ToplevelSurface) -> SizeConstraints {
    compositor::with_states(surface.wl_surface(), |states| {
        let mut guard = states.cached_state.get::<SurfaceCachedState>();
        let current = guard.current();
        let min_size = (current.min_size.w > 0 || current.min_size.h > 0)
            .then_some((f64::from(current.min_size.w), f64::from(current.min_size.h)));
        let max_size = (current.max_size.w > 0 || current.max_size.h > 0)
            .then_some((f64::from(current.max_size.w), f64::from(current.max_size.h)));
        SizeConstraints { min_size, max_size }
    })
}

#[expect(
    dead_code,
    reason = "Keeps XdgDecorationState import linked cleanly with WaylandProtocolStates"
)]
type DecorationGlobalMarker = XdgDecorationState;

#[cfg(test)]
mod placement_tests {
    use super::{LogicalRect, WindowAnchor, top_popup_rect};

    #[test]
    fn client_side_request_keeps_ssd_through_placement_switches() {
        use super::{
            DecorationMode, WindowPlacement, apply_xdg_placement_states, negotiated_decoration,
            xdg_toplevel,
        };
        let mode = negotiated_decoration(Some(DecorationMode::ClientSide));
        assert_eq!(mode, Some(DecorationMode::ServerSide));
        assert_eq!(negotiated_decoration(None), None);
        use soopr_config::schema::WindowTier;
        assert_eq!(crate::state::frame_mode(WindowTier::Workspace, None), mode);
        assert_eq!(crate::state::frame_mode(WindowTier::Popup, None), None);
        let mut pending = smithay::wayland::shell::xdg::ToplevelState::default();
        for (placement, height) in [
            (WindowPlacement::Tiled, 0),
            (WindowPlacement::Floating, crate::state::HEADER_HEIGHT),
            (WindowPlacement::Fullscreen { was_floating: true }, 0),
            (WindowPlacement::Tiled, 0),
        ] {
            apply_xdg_placement_states(&mut pending, placement, true, false, false);
            assert_eq!(crate::state::header_height(mode, placement), height);
            for edge in [
                xdg_toplevel::State::TiledLeft,
                xdg_toplevel::State::TiledTop,
                xdg_toplevel::State::TiledBottom,
                xdg_toplevel::State::TiledRight,
            ] {
                assert_eq!(
                    pending.states.contains(edge),
                    placement == WindowPlacement::Tiled
                );
            }
        }
    }

    #[test]
    fn search_expands_upward_above_dock_or_centers_lower() {
        let area = LogicalRect::new(100., 40., 1000., 700.);
        for height in [120., 400.] {
            let rect = super::search_panel_rect(area, (500., height), Some(650.));
            assert_eq!(rect.x, 350.);
            assert_eq!(rect.y + height, 640.);
        }
        let rect = super::search_panel_rect(area, (500., 200.), None);
        assert_eq!(rect.y, 350.);
    }

    #[test]
    fn resize_enforces_updated_client_minimum_with_ssd_inset() {
        use soopr_core::geometry::{ResizeEdge, SizeConstraints};
        let hints = super::framed_constraints(
            SizeConstraints {
                min_size: Some((360., 220.)),
                max_size: Some((900., 0.)),
            },
            28,
        );
        let rect = LogicalRect::new(100., 50., 640., 480.);
        assert_eq!(
            rect.apply_resize(ResizeEdge::TopLeft, 1000., 1000., hints, (64., 48.)),
            LogicalRect::new(380., 282., 360., 248.)
        );
        assert_eq!(hints.max_size, Some((900., 0.)));
    }

    #[test]
    fn popup_tier_requires_a_dialog_fixed_size_or_matching_rule() -> Result<(), String> {
        use super::{SizeConstraints, WindowTier, classify_tier};
        let cfg = soopr_config::parse_and_validate_str(
            "[[window_rule]]\nmatch_app_id = '^util$'\nmatch_title = 'Chooser'\ntier = 'popup'",
            std::path::Path::new("soopr.toml"),
        )
        .map_err(|err| err.to_string())?
        .placement_rules;
        let classify =
            |app, title, child, constraints| classify_tier(&cfg, app, title, child, constraints);
        let normal = SizeConstraints::default();
        assert_eq!(
            classify("editor", "File", false, normal),
            WindowTier::Workspace
        );
        assert_eq!(classify("editor", "File", true, normal), WindowTier::Popup);
        assert_eq!(
            classify("util", "Chooser", false, normal),
            WindowTier::Popup
        );
        assert_eq!(
            classify("util", "Main", false, normal),
            WindowTier::Workspace
        );
        for (size, tier) in [
            ((400., 240.), WindowTier::Popup),
            ((400., 0.), WindowTier::Workspace),
            ((0., 0.), WindowTier::Workspace),
        ] {
            assert_eq!(
                classify(
                    "app",
                    "",
                    false,
                    SizeConstraints {
                        min_size: Some(size),
                        max_size: Some(size)
                    }
                ),
                tier
            );
        }
        for app in [
            "soopr-clock",
            "soopr-power",
            "soopr-quick-settings",
            "soopr-settings",
            "soopr-wallpaper-picker",
            "polkit-gnome-authentication-agent-1",
        ] {
            assert_eq!(classify(app, "", false, normal), WindowTier::Popup);
        }
        assert_eq!(
            classify("app", "Open File", false, normal),
            WindowTier::Popup
        );
        Ok(())
    }

    #[test]
    fn clock_anchor_respects_layer_zone_and_output_origin() {
        for (x, y, width, height, bar) in [
            (0., 0., 1280., 720., 27.),
            (-1920., 0., 1920., 1080., 32.),
            (1920., -120., 3840., 2160., 40.),
        ] {
            let area = LogicalRect::new(x, y + bar, width, height - bar);
            let monitor = top_popup_rect(area, (860., 580.), WindowAnchor::TopLeft, x + width);
            assert_eq!((monitor.x, monitor.y), (x + 26., y + bar));
            for size in [(356., 396.), (268., 248.), (418., 512.)] {
                let rect = top_popup_rect(area, size, WindowAnchor::TopRight, x);
                assert_eq!(rect.x + rect.width, x + width - 26.);
                assert_eq!(rect.y, y + bar);
                assert!(rect.y + rect.height <= y + height);
            }
            for (pointer, expected) in [
                (x, x + 26.),
                (x + 300., x + 250.),
                (x + width, x + width - 126.),
            ] {
                let dock = top_popup_rect(area, (100., 48.), WindowAnchor::TopCursor, pointer);
                assert_eq!((dock.x, dock.y), (expected, y + bar));
            }
        }
    }
}
