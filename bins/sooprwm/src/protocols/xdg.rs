use std::time::Duration;

use smithay::{
    backend::renderer::element::solid::SolidColorBuffer,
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
use soopr_core::{
    geometry::{LogicalRect, ResizeEdge, SizeConstraints},
    id::{WindowId, WorkspaceId},
    layout::{ElementInfo, LayoutOp, TargetMode, WindowPlacement, WorkspaceTarget},
    rules::{DynamicRuleOverrides, InitialRuleMode},
};

use crate::{
    input::KeyboardFocusTarget,
    protocols::layer::main_layer_surface_logical_rect,
    state::{State, WindowCore, WindowMode},
};

/// Maximum age (`10 seconds`) accepted for `xdg-activation-v1` tokens (`01_ARCHITECTURE.md` §5.2).
const MAX_ACTIVATION_TOKEN_AGE: Duration = Duration::from_secs(10);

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
            foreign_toplevel_handle: None,
            app_id,
            title,
            mode: WindowMode::Tiled,
            workspace: default_ws,
            is_mapped: false,
            is_urgent: false,
            is_modal_dialog: false,
            pending_fullscreen_request: false,
            is_resizing: false,
            render_rect: LogicalRect::default(),
            last_acked_size: None,
            border_strips: std::array::from_fn(|_| SolidColorBuffer::default()),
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
        let removed_win = self.core.windows.remove(win_id);
        if let Some(ref w) = removed_win
            && let Some(ref ft_handle) = w.foreign_toplevel_handle
        {
            self.core
                .protocols
                .foreign_toplevel_list_state
                .remove_toplevel(ft_handle);
        }
        let was_mapped = removed_win.is_some_and(|w| w.is_mapped);

        self.core.popups.cleanup();
        self.core.reap_children();

        if was_mapped {
            self.core.ipc.mark_window_closed(win_id);
            self.core
                .layout
                .apply(LayoutOp::RemoveWindow { window: win_id });
            self.sync_layout_and_focus();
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
                if let Some(ref ft) = win.foreign_toplevel_handle {
                    ft.send_app_id(&win.app_id);
                    ft.send_done();
                }
            }
            let dyn_rules = self.core.rules.evaluate_dynamic(&win.app_id, &win.title);
            if dyn_rules == DynamicRuleOverrides::default() {
                self.core.rule_overrides.remove(win_id);
            } else {
                self.core.rule_overrides.insert(win_id, dyn_rules);
            }
            self.core.ipc.mark_window_changed(win_id);
            self.schedule_all_outputs_redraw();
        }
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(&win_id) = self.core.surface_to_window.get(&surface.wl_surface().id())
            && let Some(win) = self.core.windows.get_mut(win_id)
        {
            let (_, title) = read_toplevel_metadata(&surface);
            if win.title != title {
                win.title = title;
                if let Some(ref ft) = win.foreign_toplevel_handle {
                    ft.send_title(&win.title);
                    ft.send_done();
                }
            }
            let dyn_rules = self.core.rules.evaluate_dynamic(&win.app_id, &win.title);
            if dyn_rules == DynamicRuleOverrides::default() {
                self.core.rule_overrides.remove(win_id);
            } else {
                self.core.rule_overrides.insert(win_id, dyn_rules);
            }
            self.core.ipc.mark_window_changed(win_id);
            self.schedule_all_outputs_redraw();
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        if let Err(err) = self.core.popups.track_popup(PopupKind::from(surface)) {
            tracing::warn!(error = %err, "Failed to track new xdg_popup in PopupManager");
        }
    }

    fn popup_destroyed(&mut self, _surface: PopupSurface) {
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
        let core_edges = map_xdg_resize_edge(edges);
        self.start_pointer_resize_grab(win_id, start_data, Some(core_edges), serial);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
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

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ServerSide);
        });
        if toplevel.is_initial_configure_sent() {
            let _ = toplevel.send_pending_configure();
        }
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ServerSide);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ServerSide);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }

    fn decoration_destroyed(&mut self, _toplevel: ToplevelSurface) {}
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
            self.schedule_all_outputs_redraw();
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
            self.schedule_all_outputs_redraw();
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
        let Some((toplevel, was_mapped, is_modal, pending_fs)) =
            self.core.windows.get(win_id).map(|w| {
                (
                    w.toplevel.clone(),
                    w.is_mapped,
                    w.is_modal_dialog,
                    w.pending_fullscreen_request,
                )
            })
        else {
            return;
        };

        let (app_id, title) = read_toplevel_metadata(&toplevel);
        let constraints = read_size_constraints(&toplevel);
        let has_parent = toplevel.parent().is_some();
        let is_fixed_size = match (constraints.min_size, constraints.max_size) {
            (Some((min_w, min_h)), Some((max_w, max_h))) => {
                (min_w - max_w).abs() < 1.0 && (min_h - max_h).abs() < 1.0
            }
            _ => false,
        };

        let committed_state_size = toplevel.with_committed_state(|state| state.map(|s| s.size));

        match committed_state_size {
            Some(acked_size) => {
                let dyn_rules = self.core.rules.evaluate_dynamic(&app_id, &title);
                if dyn_rules == DynamicRuleOverrides::default() {
                    self.core.rule_overrides.remove(win_id);
                } else {
                    self.core.rule_overrides.insert(win_id, dyn_rules);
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

                    let static_outcome = self.core.rules.evaluate_static(&app_id, &title);
                    let target_ws = self.resolve_rule_target_workspace(
                        static_outcome.workspace.as_ref(),
                        static_outcome.monitor.as_deref(),
                    );
                    let elem_info = ElementInfo {
                        constraints,
                        preferred_floating_size: static_outcome.size,
                    };

                    let resolved_initial_mode = if pending_fs {
                        InitialRuleMode::Fullscreen
                    } else if let Some(rule_mode) = static_outcome.initial_mode {
                        rule_mode
                    } else if is_modal || has_parent || is_fixed_size {
                        InitialRuleMode::Floating
                    } else {
                        InitialRuleMode::Tiled
                    };

                    if let Some(win) = self.core.windows.get_mut(win_id) {
                        win.is_mapped = true;
                        win.pending_fullscreen_request = false;
                        win.foreign_toplevel_handle = Some(ft_handle);
                    }
                    self.core.focused_on_demand_layer = None;

                    match resolved_initial_mode {
                        InitialRuleMode::Tiled => {
                            self.core.layout.apply(LayoutOp::InsertTiled {
                                window: win_id,
                                info: elem_info,
                                target_ws,
                            });
                        }
                        InitialRuleMode::Floating => {
                            let explicit_rect = static_outcome
                                .size
                                .map(|(w, h)| LogicalRect::new(0.0, 0.0, w, h));
                            let should_center =
                                static_outcome.center || is_modal || has_parent || is_fixed_size;
                            self.core.layout.apply(LayoutOp::InsertFloating {
                                window: win_id,
                                info: elem_info,
                                rect: explicit_rect,
                                center: should_center,
                                target_ws,
                            });
                        }
                        InitialRuleMode::Fullscreen => {
                            self.core.layout.apply(LayoutOp::InsertFullscreen {
                                window: win_id,
                                info: elem_info,
                                was_floating: is_modal || has_parent || is_fixed_size,
                                target_ws,
                            });
                        }
                    }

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
                    self.sync_layout_and_focus();
                } else {
                    self.schedule_all_outputs_redraw();
                }
            }
            None => {
                if was_mapped {
                    let removed_ft = self.core.windows.get_mut(win_id).and_then(|win| {
                        win.is_mapped = false;
                        win.last_acked_size = None;
                        win.foreign_toplevel_handle.take()
                    });
                    if let Some(ft) = removed_ft {
                        self.core
                            .protocols
                            .foreign_toplevel_list_state
                            .remove_toplevel(&ft);
                    }
                    self.core.ipc.mark_window_closed(win_id);
                    self.core
                        .layout
                        .apply(LayoutOp::RemoveWindow { window: win_id });
                    self.sync_layout_and_focus();
                }

                if !toplevel.is_initial_configure_sent() {
                    let static_outcome = self.core.rules.evaluate_static(&app_id, &title);
                    let target_ws = self.resolve_rule_target_workspace(
                        static_outcome.workspace.as_ref(),
                        static_outcome.monitor.as_deref(),
                    );
                    let elem_info = ElementInfo {
                        constraints,
                        preferred_floating_size: static_outcome.size,
                    };

                    let initial_mode = if pending_fs {
                        InitialRuleMode::Fullscreen
                    } else if let Some(rule_mode) = static_outcome.initial_mode {
                        rule_mode
                    } else if is_modal || has_parent || is_fixed_size {
                        InitialRuleMode::Floating
                    } else {
                        InitialRuleMode::Tiled
                    };

                    let predicted_size = match initial_mode {
                        InitialRuleMode::Tiled => {
                            self.core.layout.predict_insert_configure_size(target_ws)
                        }
                        InitialRuleMode::Floating => {
                            self.core.layout.predict_floating_configure_size(
                                elem_info,
                                static_outcome.size,
                                static_outcome.center || is_modal || has_parent || is_fixed_size,
                                target_ws,
                            )
                        }
                        InitialRuleMode::Fullscreen => self
                            .core
                            .layout
                            .predict_fullscreen_configure_size(target_ws),
                    };

                    toplevel.with_pending_state(|pending| {
                        pending.size = Some(Size::from(predicted_size));
                        pending.decoration_mode = Some(DecorationMode::ServerSide);
                        apply_xdg_placement_states(
                            pending,
                            match initial_mode {
                                InitialRuleMode::Tiled => WindowPlacement::Tiled,
                                InitialRuleMode::Floating => WindowPlacement::Floating,
                                InitialRuleMode::Fullscreen => WindowPlacement::Fullscreen {
                                    was_floating: false,
                                },
                            },
                            true,
                            false,
                        );
                    });
                    toplevel.send_configure();
                }
            }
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
        let all_active = self.core.layout.all_active_windows_for_configure();
        let new_focus = self.core.layout.focused_window();

        // Keep `workspace` and `mode` accurate even for windows on hidden/detached workspaces.
        let tracked_ids: Vec<WindowId> = self.core.windows.keys().collect();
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

        for (_out_id, item) in all_active {
            let mut geo_changed = false;
            {
                let Some(win) = self.core.windows.get_mut(item.window) else {
                    continue;
                };
                let next_mode = WindowMode::from(item.placement);
                if win.render_rect != item.render_rect || win.mode != next_mode {
                    geo_changed = true;
                }
                win.render_rect = item.render_rect;
                win.mode = next_mode;
                let is_resizing = win.is_resizing;

                let desired_size = Size::from(item.configure_size);
                win.toplevel.with_pending_state(|pending| {
                    pending.size = Some(desired_size);
                    pending.decoration_mode = Some(DecorationMode::ServerSide);
                    apply_xdg_placement_states(
                        pending,
                        item.placement,
                        item.is_focused && self.core.focused_on_demand_layer.is_none(),
                        is_resizing,
                    );
                });

                if win.toplevel.is_initial_configure_sent() {
                    let _ = win.toplevel.send_pending_configure();
                }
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

        self.schedule_all_outputs_redraw();
    }

    /// Constrains an `xdg_popup` within the logical bounds of its parent window's or layer-shell
    /// surface's output.
    pub fn unconstrain_popup(&self, popup: &PopupSurface) {
        let popup_kind = PopupKind::Xdg(popup.clone());
        let Ok(root) = find_popup_root_surface(&popup_kind) else {
            return;
        };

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
                            win.render_rect.y.round() as i32,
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
        });
    }
}

fn apply_xdg_placement_states(
    pending: &mut smithay::wayland::shell::xdg::ToplevelState,
    placement: WindowPlacement,
    is_focused: bool,
    is_resizing: bool,
) {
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
