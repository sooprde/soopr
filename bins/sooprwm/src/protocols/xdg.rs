use smithay::{
    backend::renderer::element::solid::SolidColorBuffer,
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy,
        find_popup_root_surface, get_popup_toplevel_coords,
    },
    input::{Seat, pointer::Focus},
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
        shell::xdg::{
            Configure, PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface,
            XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
            decoration::{XdgDecorationHandler, XdgDecorationState},
        },
    },
};
use soopr_core::{
    geometry::{LogicalRect, SizeConstraints},
    id::WindowId,
    layout::{ElementInfo, LayoutOp},
};

use crate::{
    input::KeyboardFocusTarget,
    state::{State, WindowCore, WindowMode},
};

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
            app_id,
            title,
            mode: WindowMode::Tiled,
            workspace: default_ws,
            is_mapped: false,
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
        let was_mapped = self
            .core
            .windows
            .remove(win_id)
            .is_some_and(|w| w.is_mapped);

        self.core.popups.cleanup();
        self.core.reap_children();

        if was_mapped {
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
            win.app_id = app_id;
        }
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(&win_id) = self.core.surface_to_window.get(&surface.wl_surface().id())
            && let Some(win) = self.core.windows.get_mut(win_id)
        {
            let (_, title) = read_toplevel_metadata(&surface);
            win.title = title;
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        // Initial configure for xdg_popup must wait until the client's first commit.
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
        let Some(&win_id) = self.core.surface_to_window.get(&root_surface.id()) else {
            return;
        };
        let Some(root_target) = self
            .core
            .windows
            .get(win_id)
            .map(|w| KeyboardFocusTarget::Toplevel(w.toplevel.clone()))
        else {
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

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        // Protocol requires replying with a configure even when tiling layout retains control.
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
        _output: Option<wl_output::WlOutput>,
    ) {
        // Fullscreen mode arrives in M2; always reply with configure per xdg-shell specification.
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        if surface.is_initial_configure_sent() {
            surface.send_configure();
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

impl State {
    /// Handles `wl_surface.commit` for an `xdg_toplevel` strictly obeying `xdg_wm_base` v7
    /// ack-before-commit semantics via `with_committed_state` (`last_acked`).
    pub fn handle_toplevel_commit(&mut self, win_id: WindowId) {
        let Some((toplevel, was_mapped)) = self
            .core
            .windows
            .get(win_id)
            .map(|w| (w.toplevel.clone(), w.is_mapped))
        else {
            return;
        };

        let (app_id, title) = read_toplevel_metadata(&toplevel);
        let constraints = read_size_constraints(&toplevel);

        // In Smithay xdg_wm_base v7, `with_committed_state` yields `Some(&ToplevelState)` from
        // `ToplevelCachedState.last_acked` if and only if the client has acked a configure AND
        // committed a non-null buffer.
        let committed_state_size = toplevel.with_committed_state(|state| state.map(|s| s.size));

        match committed_state_size {
            Some(acked_size) => {
                if let Some(win) = self.core.windows.get_mut(win_id) {
                    win.app_id = app_id;
                    win.title = title;
                    win.last_acked_size = acked_size;
                }

                if !was_mapped {
                    if let Some(win) = self.core.windows.get_mut(win_id) {
                        win.is_mapped = true;
                    }
                    self.core.layout.apply(LayoutOp::InsertTiled {
                        window: win_id,
                        info: ElementInfo {
                            constraints,
                            preferred_floating_size: None,
                        },
                        target_ws: None,
                    });
                    let assigned_ws = self.core.layout.window_workspace(&win_id);
                    if let Some(win) = self.core.windows.get_mut(win_id) {
                        win.workspace = assigned_ws;
                        tracing::info!(
                            ?win_id,
                            app_id = %win.app_id,
                            title = %win.title,
                            mode = ?win.mode,
                            workspace = ?win.workspace,
                            acked_size = ?win.last_acked_size,
                            "Mapped xdg_toplevel into Dwindle BSP layout"
                        );
                    }
                    self.sync_layout_and_focus();
                } else {
                    self.schedule_all_outputs_redraw();
                }
            }
            None => {
                if was_mapped {
                    if let Some(win) = self.core.windows.get_mut(win_id) {
                        win.is_mapped = false;
                        win.last_acked_size = None;
                    }
                    self.core
                        .layout
                        .apply(LayoutOp::RemoveWindow { window: win_id });
                    self.sync_layout_and_focus();
                }

                if !toplevel.is_initial_configure_sent() {
                    let predicted_size = self.core.layout.predict_insert_configure_size(None);
                    toplevel.with_pending_state(|pending| {
                        pending.size = Some(Size::from(predicted_size));
                        pending.decoration_mode = Some(DecorationMode::ServerSide);
                        pending.states.set(xdg_toplevel::State::TiledLeft);
                        pending.states.set(xdg_toplevel::State::TiledRight);
                        pending.states.set(xdg_toplevel::State::TiledTop);
                        pending.states.set(xdg_toplevel::State::TiledBottom);
                        pending.states.set(xdg_toplevel::State::Activated);
                    });
                    toplevel.send_configure();
                }
            }
        }
    }

    /// Synchronizes `Layout<WindowId>` tile geometries, `xdg_toplevel` pending states, and seat
    /// keyboard focus without redundant Wayland configure traffic.
    pub fn sync_layout_and_focus(&mut self) {
        let all_tiles = self.core.layout.all_positioned_tiles();
        let new_focus = self.core.layout.focused_window();

        for (_out_id, tile) in all_tiles {
            let Some(win) = self.core.windows.get_mut(tile.window) else {
                continue;
            };
            win.render_rect = tile.render_rect;

            let desired_size = Size::from(tile.configure_size);
            win.toplevel.with_pending_state(|pending| {
                pending.size = Some(desired_size);
                pending.decoration_mode = Some(DecorationMode::ServerSide);
                pending.states.set(xdg_toplevel::State::TiledLeft);
                pending.states.set(xdg_toplevel::State::TiledRight);
                pending.states.set(xdg_toplevel::State::TiledTop);
                pending.states.set(xdg_toplevel::State::TiledBottom);
                if tile.is_focused {
                    pending.states.set(xdg_toplevel::State::Activated);
                } else {
                    pending.states.unset(xdg_toplevel::State::Activated);
                }
            });

            if win.toplevel.is_initial_configure_sent() {
                let _ = win.toplevel.send_pending_configure();
            }
        }

        let desired_kb_target = new_focus
            .and_then(|id| self.core.windows.get(id))
            .map(|w| KeyboardFocusTarget::Toplevel(w.toplevel.clone()));

        let keyboard = self.core.keyboard.clone();
        if !keyboard.is_grabbed() && keyboard.current_focus() != desired_kb_target {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.set_focus(self, desired_kb_target, serial);
        }
        self.core.focused_window = new_focus;

        self.schedule_all_outputs_redraw();
    }

    /// Constrains an `xdg_popup` within the logical bounds of its parent window's output.
    pub fn unconstrain_popup(&self, popup: &PopupSurface) {
        let popup_kind = PopupKind::Xdg(popup.clone());
        let Ok(root) = find_popup_root_surface(&popup_kind) else {
            return;
        };
        let Some(&win_id) = self.core.surface_to_window.get(&root.id()) else {
            return;
        };
        let Some(win) = self.core.windows.get(win_id) else {
            return;
        };

        let out_rect = self
            .core
            .layout
            .window_workspace(&win_id)
            .and_then(|ws_id| {
                self.core
                    .layout
                    .monitors
                    .values()
                    .find(|m| m.active_workspace == ws_id)
                    .map(|m| m.logical_rect)
            })
            .or_else(|| {
                self.core
                    .layout
                    .monitors
                    .values()
                    .next()
                    .map(|m| m.logical_rect)
            });

        let Some(out_rect) = out_rect else {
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
        target.loc -= Point::from((
            win.render_rect.x.round() as i32,
            win.render_rect.y.round() as i32,
        ));

        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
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
