pub mod grabs;

use std::{
    borrow::Cow,
    process::{Command, Stdio},
    sync::Arc,
};

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
        InputTime, KeyState, KeyboardKeyEvent, Keycode, PointerAxisEvent, PointerButtonEvent,
        TabletToolDescriptor,
    },
    desktop::{
        LayerSurface as DesktopLayerSurface, PopupKind, PopupManager, WindowSurfaceType,
        layer_map_for_output, utils::under_from_surface_tree,
    },
    input::{
        Seat, SeatHandler, SeatState,
        dnd::{DndFocus, Source},
        keyboard::{FilterResult, KeyboardTarget, KeysymHandle, ModifiersState},
        pointer::{
            AxisFrame, ButtonEvent, CursorImageStatus, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData,
            MotionEvent, PointerTarget, RelativeMotionEvent,
        },
        tablet::{
            Tablet, TabletSeatHandler,
            tool::{self, TabletToolTarget},
        },
        touch::{
            DownEvent, FrameMarker, MotionEvent as TouchMotionEvent, OrientationEvent, ShapeEvent,
            TouchTarget, UpEvent,
        },
    },
    reexports::wayland_server::{DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Serial},
    wayland::{
        pointer_constraints::PointerConstraintsHandler,
        seat::WaylandFocus,
        selection::{
            data_device::{WlOfferData, set_data_device_focus},
            primary_selection::set_primary_focus,
        },
        shell::{
            wlr_layer::{KeyboardInteractivity, Layer as WlrLayer},
            xdg::ToplevelSurface,
        },
    },
};
use soopr_config::{
    BindAction, FollowMouseMode, KeyLookupQuery, ModifiersMask, load_and_validate_config,
};
use soopr_core::{
    id::{OutputId, WindowId},
    layout::{LayoutOp, TargetMode, WindowPlacement, WorkspaceTarget},
};
use soopr_ipc::SOOPR_SOCKET_ENV;

use crate::{
    protocols::layer::{hit_test_desktop_layer, surface_has_standard_or_fast_buffer},
    render::window_geometry_offset,
    state::State,
};

/// Ordered terminal candidates spawned by `Super+Return` (`02_WM_SPEC.md` §4.2 + M1/M2 contract).
const TERMINAL_CANDIDATES: &[&str] = &["kitty", "foot", "weston-terminal"];

/// Surface target eligible to hold Wayland keyboard focus.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyboardFocusTarget {
    Toplevel(ToplevelSurface),
    Layer(DesktopLayerSurface),
    Popup(PopupKind),
}

impl KeyboardFocusTarget {
    #[inline]
    #[must_use]
    pub fn wl_surface_ref(&self) -> &WlSurface {
        match self {
            Self::Toplevel(toplevel) => toplevel.wl_surface(),
            Self::Layer(layer) => layer.wl_surface(),
            Self::Popup(popup) => popup.wl_surface(),
        }
    }
}

impl From<ToplevelSurface> for KeyboardFocusTarget {
    fn from(toplevel: ToplevelSurface) -> Self {
        Self::Toplevel(toplevel)
    }
}

impl From<DesktopLayerSurface> for KeyboardFocusTarget {
    fn from(layer: DesktopLayerSurface) -> Self {
        Self::Layer(layer)
    }
}

impl From<PopupKind> for KeyboardFocusTarget {
    fn from(popup: PopupKind) -> Self {
        Self::Popup(popup)
    }
}

impl IsAlive for KeyboardFocusTarget {
    #[inline]
    fn alive(&self) -> bool {
        match self {
            Self::Toplevel(toplevel) => toplevel.alive(),
            Self::Layer(layer) => layer.alive(),
            Self::Popup(popup) => popup.alive(),
        }
    }
}

impl WaylandFocus for KeyboardFocusTarget {
    #[inline]
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        Some(Cow::Borrowed(self.wl_surface_ref()))
    }
}

impl KeyboardTarget<State> for KeyboardFocusTarget {
    fn enter(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        KeyboardTarget::enter(self.wl_surface_ref(), seat, data, keys, serial);
    }

    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial) {
        KeyboardTarget::leave(self.wl_surface_ref(), seat, data, serial);
    }

    fn key(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: InputTime,
    ) {
        KeyboardTarget::key(self.wl_surface_ref(), seat, data, key, state, serial, time);
    }

    fn modifiers(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        KeyboardTarget::modifiers(self.wl_surface_ref(), seat, data, modifiers, serial);
    }
}

/// Surface target eligible to hold Wayland pointer, touch, tablet-tool, and DnD focus.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerFocusTarget(pub WlSurface);

impl From<WlSurface> for PointerFocusTarget {
    #[inline]
    fn from(surface: WlSurface) -> Self {
        Self(surface)
    }
}

impl From<&WlSurface> for PointerFocusTarget {
    #[inline]
    fn from(surface: &WlSurface) -> Self {
        Self(surface.clone())
    }
}

impl From<PopupKind> for PointerFocusTarget {
    #[inline]
    fn from(popup: PopupKind) -> Self {
        Self(popup.wl_surface().clone())
    }
}

impl From<KeyboardFocusTarget> for PointerFocusTarget {
    #[inline]
    fn from(target: KeyboardFocusTarget) -> Self {
        Self(target.wl_surface_ref().clone())
    }
}

impl IsAlive for PointerFocusTarget {
    #[inline]
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

impl WaylandFocus for PointerFocusTarget {
    #[inline]
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        Some(Cow::Borrowed(&self.0))
    }
}

impl PointerTarget<State> for PointerFocusTarget {
    fn enter(&self, seat: &Seat<State>, data: &mut State, event: &MotionEvent) {
        PointerTarget::enter(&self.0, seat, data, event);
    }

    fn motion(&self, seat: &Seat<State>, data: &mut State, event: &MotionEvent) {
        PointerTarget::motion(&self.0, seat, data, event);
    }

    fn relative_motion(&self, seat: &Seat<State>, data: &mut State, event: &RelativeMotionEvent) {
        PointerTarget::relative_motion(&self.0, seat, data, event);
    }

    fn button(&self, seat: &Seat<State>, data: &mut State, event: &ButtonEvent) {
        PointerTarget::button(&self.0, seat, data, event);
    }

    fn axis(&self, seat: &Seat<State>, data: &mut State, frame: AxisFrame) {
        PointerTarget::axis(&self.0, seat, data, frame);
    }

    fn frame(&self, seat: &Seat<State>, data: &mut State) {
        PointerTarget::frame(&self.0, seat, data);
    }

    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial, time: InputTime) {
        PointerTarget::leave(&self.0, seat, data, serial, time);
    }

    fn gesture_swipe_begin(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        event: &GestureSwipeBeginEvent,
    ) {
        PointerTarget::gesture_swipe_begin(&self.0, seat, data, event);
    }

    fn gesture_swipe_update(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        event: &GestureSwipeUpdateEvent,
    ) {
        PointerTarget::gesture_swipe_update(&self.0, seat, data, event);
    }

    fn gesture_swipe_end(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        event: &GestureSwipeEndEvent,
    ) {
        PointerTarget::gesture_swipe_end(&self.0, seat, data, event);
    }

    fn gesture_pinch_begin(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        event: &GesturePinchBeginEvent,
    ) {
        PointerTarget::gesture_pinch_begin(&self.0, seat, data, event);
    }

    fn gesture_pinch_update(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        event: &GesturePinchUpdateEvent,
    ) {
        PointerTarget::gesture_pinch_update(&self.0, seat, data, event);
    }

    fn gesture_pinch_end(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        event: &GesturePinchEndEvent,
    ) {
        PointerTarget::gesture_pinch_end(&self.0, seat, data, event);
    }

    fn gesture_hold_begin(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        event: &GestureHoldBeginEvent,
    ) {
        PointerTarget::gesture_hold_begin(&self.0, seat, data, event);
    }

    fn gesture_hold_end(&self, seat: &Seat<State>, data: &mut State, event: &GestureHoldEndEvent) {
        PointerTarget::gesture_hold_end(&self.0, seat, data, event);
    }
}

impl TouchTarget<State> for PointerFocusTarget {
    fn down(&self, seat: &Seat<State>, data: &mut State, event: &DownEvent) {
        TouchTarget::down(&self.0, seat, data, event);
    }

    fn up(&self, seat: &Seat<State>, data: &mut State, event: &UpEvent) {
        TouchTarget::up(&self.0, seat, data, event);
    }

    fn motion(&self, seat: &Seat<State>, data: &mut State, event: &TouchMotionEvent) {
        TouchTarget::motion(&self.0, seat, data, event);
    }

    fn frame(&self, seat: &Seat<State>, data: &mut State, marker: FrameMarker) {
        TouchTarget::frame(&self.0, seat, data, marker);
    }

    fn cancel(&self, seat: &Seat<State>, data: &mut State, marker: FrameMarker) {
        TouchTarget::cancel(&self.0, seat, data, marker);
    }

    fn shape(&self, seat: &Seat<State>, data: &mut State, event: &ShapeEvent) {
        TouchTarget::shape(&self.0, seat, data, event);
    }

    fn orientation(&self, seat: &Seat<State>, data: &mut State, event: &OrientationEvent) {
        TouchTarget::orientation(&self.0, seat, data, event);
    }

    fn last_frame(&self, seat: &Seat<State>, data: &mut State) -> Option<FrameMarker> {
        TouchTarget::last_frame(&self.0, seat, data)
    }
}

impl TabletToolTarget<State> for PointerFocusTarget {
    fn proximity_in(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &TabletToolDescriptor,
        tablet: &Tablet,
        serial: Serial,
    ) {
        TabletToolTarget::proximity_in(&self.0, seat, data, tool, tablet, serial);
    }

    fn proximity_out(&self, seat: &Seat<State>, data: &mut State, tool: &TabletToolDescriptor) {
        TabletToolTarget::proximity_out(&self.0, seat, data, tool);
    }

    fn down(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &TabletToolDescriptor,
        event: &tool::DownEvent,
    ) {
        TabletToolTarget::down(&self.0, seat, data, tool, event);
    }

    fn up(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &TabletToolDescriptor,
        event: &tool::UpEvent,
    ) {
        TabletToolTarget::up(&self.0, seat, data, tool, event);
    }

    fn motion(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &TabletToolDescriptor,
        event: &tool::MotionEvent,
    ) {
        TabletToolTarget::motion(&self.0, seat, data, tool, event);
    }

    fn axis(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &TabletToolDescriptor,
        frame: tool::AxisFrame,
    ) {
        TabletToolTarget::axis(&self.0, seat, data, tool, frame);
    }

    fn button(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &TabletToolDescriptor,
        event: &tool::ButtonEvent,
    ) {
        TabletToolTarget::button(&self.0, seat, data, tool, event);
    }

    fn frame(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        tool: &TabletToolDescriptor,
        time: InputTime,
    ) {
        TabletToolTarget::frame(&self.0, seat, data, tool, time);
    }
}

impl DndFocus<State> for PointerFocusTarget {
    type OfferData<S>
        = WlOfferData<S>
    where
        S: Source;

    fn enter<S: Source>(
        &self,
        data: &mut State,
        dh: &DisplayHandle,
        source: Arc<S>,
        seat: &Seat<State>,
        location: Point<f64, Logical>,
        serial: &Serial,
    ) -> Option<Self::OfferData<S>> {
        DndFocus::enter(&self.0, data, dh, source, seat, location, serial)
    }

    fn motion<S: Source>(
        &self,
        data: &mut State,
        offer: Option<&mut Self::OfferData<S>>,
        seat: &Seat<State>,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        DndFocus::motion(&self.0, data, offer, seat, location, time);
    }

    fn leave<S: Source>(
        &self,
        data: &mut State,
        offer: Option<&mut Self::OfferData<S>>,
        seat: &Seat<State>,
    ) {
        DndFocus::leave(&self.0, data, offer, seat);
    }

    fn drop<S: Source>(
        &self,
        data: &mut State,
        offer: Option<&mut Self::OfferData<S>>,
        seat: &Seat<State>,
    ) {
        DndFocus::drop(&self.0, data, offer, seat);
    }
}

/// Required by Smithay's `impl PointerTarget<State> for WlSurface`; full global advertised in M3b.
impl PointerConstraintsHandler for State {}

impl SeatHandler for State {
    type KeyboardFocus = KeyboardFocusTarget;
    type PointerFocus = PointerFocusTarget;
    type TouchFocus = PointerFocusTarget;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.core.protocols.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&Self::KeyboardFocus>) {
        let dh = &self.core.display_handle;
        let client = focused
            .and_then(WaylandFocus::wl_surface)
            .and_then(|surf| dh.get_client(surf.id()).ok());
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.core.cursor_status = image;
        self.schedule_all_outputs_redraw();
    }
}

impl TabletSeatHandler for State {
    type ToolFocus = PointerFocusTarget;

    fn tablet_tool_image(&mut self, _tool: &TabletToolDescriptor, image: CursorImageStatus) {
        self.core.cursor_status = image;
        self.schedule_all_outputs_redraw();
    }
}

#[inline]
const fn modifiers_to_mask(m: ModifiersState) -> ModifiersMask {
    ModifiersMask {
        ctrl: m.ctrl,
        alt: m.alt,
        shift: m.shift,
        logo: m.logo,
    }
}

impl State {
    /// Processes windowed input events (keyboard XKB, pointer motion, buttons, scroll axis).
    pub fn process_input_event_windowed<B: InputBackend>(
        &mut self,
        output_id: OutputId,
        event: InputEvent<B>,
    ) {
        match event {
            InputEvent::Keyboard { event } => self.on_keyboard_key::<B>(event),
            InputEvent::PointerMotionAbsolute { event } => {
                self.on_pointer_motion_absolute::<B>(output_id, event);
            }
            InputEvent::PointerButton { event } => {
                self.on_pointer_button::<B>(output_id, event);
            }
            InputEvent::PointerAxis { event } => {
                self.on_pointer_axis::<B>(event);
            }
            _ => {}
        }
    }

    /// Releases any currently depressed keys on the seat when host window focus is lost.
    pub fn release_all_pressed_keys(&mut self) {
        let keyboard = self.core.keyboard.clone();
        for keycode in keyboard.pressed_keys() {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.input(
                self,
                keycode,
                KeyState::Released,
                serial,
                InputTime::now(),
                |_, _, _| FilterResult::Forward::<()>,
            );
        }
        self.core.suppressed_keys.clear();
    }

    fn on_keyboard_key<B: InputBackend>(&mut self, evt: B::KeyboardKeyEvent) {
        let keycode: Keycode = evt.key_code();
        let key_state = evt.state();
        let serial = SERIAL_COUNTER.next_serial();
        let time = Event::time(&evt);
        let keyboard = self.core.keyboard.clone();

        let matched_action: Option<BindAction> = keyboard
            .input(
                self,
                keycode,
                key_state,
                serial,
                time,
                |state, modifiers, handle| {
                    let modified_sym = handle.modified_sym();
                    let raw_sym = handle
                        .raw_syms()
                        .first()
                        .copied()
                        .unwrap_or(modified_sym);
                    // Evdev raw code is `xkb_keycode - 8`.
                    let raw_evdev = keycode.raw().saturating_sub(8);
                    let mods_mask = modifiers_to_mask(*modifiers);

                    match key_state {
                        KeyState::Pressed => {
                            let is_repeat = state.core.suppressed_keys.contains(&keycode);
                            let query = KeyLookupQuery {
                                submap: &state.core.active_submap,
                                mods: mods_mask,
                                modified_keysym: modified_sym.raw(),
                                raw_keysym: raw_sym.raw(),
                                raw_keycode: raw_evdev,
                                on_release: false,
                                is_repeat,
                                session_locked: false,
                            };

                            if let Some(maybe_act) = state.core.keymap.match_key(query) {
                                if !is_repeat {
                                    state.core.suppressed_keys.push(keycode);
                                }
                                FilterResult::Intercept(maybe_act)
                            } else {
                                FilterResult::Forward
                            }
                        }
                        KeyState::Released => {
                            let was_suppressed = state.core.suppressed_keys.contains(&keycode);
                            if was_suppressed {
                                state.core.suppressed_keys.retain(|&k| k != keycode);
                            }

                            let query = KeyLookupQuery {
                                submap: &state.core.active_submap,
                                mods: mods_mask,
                                modified_keysym: modified_sym.raw(),
                                raw_keysym: raw_sym.raw(),
                                raw_keycode: raw_evdev,
                                on_release: true,
                                is_repeat: false,
                                session_locked: false,
                            };

                            if let Some(maybe_act) = state.core.keymap.match_key(query) {
                                FilterResult::Intercept(maybe_act)
                            } else if was_suppressed {
                                FilterResult::Intercept(None)
                            } else {
                                FilterResult::Forward
                            }
                        }
                    }
                },
            )
            .flatten();

        if let Some(action) = matched_action {
            self.execute_bind_action(action);
        }
    }

    pub fn execute_bind_action(&mut self, action: BindAction) {
        match action {
            BindAction::SpawnDefaultTerminal => self.spawn_default_terminal(),
            BindAction::Spawn(argv) => self.spawn_command(&argv),
            BindAction::CloseActive => {
                if let Some(win_id) = self.core.focused_window
                    && let Some(win) = self.core.windows.get(win_id)
                {
                    tracing::info!(
                        app_id = %win.app_id,
                        title = %win.title,
                        "Sending xdg_toplevel.close to focused window"
                    );
                    win.toplevel.send_close();
                }
            }
            BindAction::ToggleFullscreen => {
                if let Some(win_id) = self.core.focused_window {
                    self.core.layout.apply(LayoutOp::SetMode {
                        window: win_id,
                        mode: TargetMode::ToggleFullscreen,
                    });
                    self.sync_layout_and_focus();
                }
            }
            BindAction::ToggleFloating => {
                if let Some(win_id) = self.core.focused_window {
                    self.core.layout.apply(LayoutOp::SetMode {
                        window: win_id,
                        mode: TargetMode::ToggleFloating,
                    });
                    self.sync_layout_and_focus();
                }
            }
            BindAction::Focus(dir) => {
                self.core.focused_on_demand_layer = None;
                self.core.layout.apply(LayoutOp::FocusDirection(dir));
                self.sync_layout_and_focus();
            }
            BindAction::Swap(dir) => {
                self.core.layout.apply(LayoutOp::SwapDirection(dir));
                self.sync_layout_and_focus();
            }
            BindAction::Resize { dx, dy } => {
                self.core.layout.apply(LayoutOp::ResizeActive { dx, dy });
                self.sync_layout_and_focus();
            }
            BindAction::Workspace(index) => {
                self.core.focused_on_demand_layer = None;
                self.core
                    .layout
                    .apply(LayoutOp::SwitchWorkspace { output: None, index });
                self.sync_layout_and_focus();
            }
            BindAction::MoveToWorkspace { index, follow } => {
                if let Some(win_id) = self.core.focused_window {
                    self.core.layout.apply(LayoutOp::MoveWindowToWorkspace {
                        window: win_id,
                        target: WorkspaceTarget::Number(index),
                        follow,
                    });
                    self.sync_layout_and_focus();
                }
            }
            BindAction::ToggleSpecial(name) => {
                self.core.focused_on_demand_layer = None;
                self.core
                    .layout
                    .apply(LayoutOp::ToggleSpecialWorkspace { name });
                self.sync_layout_and_focus();
            }
            BindAction::MoveToSpecial { name, follow } => {
                if let Some(win_id) = self.core.focused_window {
                    self.core.layout.apply(LayoutOp::MoveWindowToWorkspace {
                        window: win_id,
                        target: WorkspaceTarget::Special(name),
                        follow,
                    });
                    self.sync_layout_and_focus();
                }
            }
            BindAction::Submap(new_submap) => {
                let norm = if new_submap.trim().is_empty() {
                    String::from("default")
                } else {
                    String::from(new_submap.trim())
                };
                tracing::info!(submap = %norm, "Switched active keybind submap");
                self.core.active_submap.clone_from(&norm);
                self.core.ipc.mark_submap_changed(norm);
            }
            BindAction::ReloadConfig => match load_and_validate_config(&self.core.config_path) {
                Ok(validated) => {
                    self.core.ephemeral_config_toml = None;
                    self.apply_validated_config(validated);
                    self.core.ipc.mark_config_reloaded();
                    tracing::info!(
                        path = %self.core.config_path.display(),
                        "Reloaded configuration via keybind"
                    );
                }
                Err(err) => {
                    self.core.ipc.mark_config_reload_failed(err.to_string());
                    tracing::warn!(
                        line = ?err.line(),
                        column = ?err.column(),
                        error = %err,
                        "Manual config reload rejected; keeping active configuration"
                    );
                }
            },
            BindAction::Exit => {
                tracing::info!("Exit keybind triggered; stopping compositor");
                self.core.loop_signal.stop();
            }
            BindAction::MoveWindow | BindAction::ResizeWindow => {
                // Mouse-driven actions handled on pointer button press (`[[bindm]]`).
            }
        }
    }

    pub fn spawn_command(&mut self, argv: &[String]) {
        self.core.reap_children();
        let Some((program, args)) = argv.split_first() else {
            return;
        };

        match Command::new(program)
            .args(args)
            .env("WAYLAND_DISPLAY", &self.core.wayland_socket_name)
            .env(SOOPR_SOCKET_ENV, &self.core.ipc.socket_path)
            .stdin(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                tracing::info!(
                    command = %program,
                    pid = child.id(),
                    WAYLAND_DISPLAY = %self.core.wayland_socket_name,
                    SOOPR_SOCKET = %self.core.ipc.socket_path.display(),
                    "Spawned client process"
                );
                self.core.spawned_children.push(child);
            }
            Err(err) => {
                tracing::warn!(
                    command = %program,
                    error = %err,
                    "Failed to spawn configured command"
                );
            }
        }
    }

    fn spawn_default_terminal(&mut self) {
        self.core.reap_children();

        for &candidate in TERMINAL_CANDIDATES {
            match Command::new(candidate)
                .env("WAYLAND_DISPLAY", &self.core.wayland_socket_name)
                .env(SOOPR_SOCKET_ENV, &self.core.ipc.socket_path)
                .stdin(Stdio::null())
                .spawn()
            {
                Ok(child) => {
                    tracing::info!(
                        terminal = candidate,
                        pid = child.id(),
                        WAYLAND_DISPLAY = %self.core.wayland_socket_name,
                        "Spawned terminal emulator"
                    );
                    self.core.spawned_children.push(child);
                    return;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    tracing::debug!(
                        terminal = candidate,
                        "Terminal binary not installed; trying fallback"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        terminal = candidate,
                        error = %err,
                        "Failed to spawn terminal candidate; trying fallback"
                    );
                }
            }
        }

        tracing::error!(
            candidates = ?TERMINAL_CANDIDATES,
            "Unable to spawn terminal: none of kitty, foot, or weston-terminal could be launched"
        );
    }

    fn on_pointer_motion_absolute<B: InputBackend>(
        &mut self,
        output_id: OutputId,
        evt: B::PointerMotionAbsoluteEvent,
    ) {
        let Some((output_loc, output_logical_size)) =
            self.core.outputs.get(output_id).and_then(|out_rt| {
                let mode = out_rt.output.current_mode()?;
                let scale = out_rt.output.current_scale().fractional_scale();
                let logical_size = out_rt
                    .output
                    .current_transform()
                    .transform_size(mode.size)
                    .to_f64()
                    .to_logical(scale)
                    .to_i32_round();
                Some((out_rt.output.current_location().to_f64(), logical_size))
            })
        else {
            return;
        };

        let pos = evt.position_transformed(output_logical_size) + output_loc;
        let serial = SERIAL_COUNTER.next_serial();
        let scene_hit = self.hit_test_scene_on_output(output_id, pos);

        // `input.follow_mouse` policy (`02_WM_SPEC.md` §3.2):
        // - `Hover`: keyboard & layout focus follow genuine physical pointer motion across windows
        //   when no `OnDemand`/`Exclusive` layer surface is holding focus.
        // - `Click` / `Sloppy`: keyboard focus stays until an explicit click or keybind.
        if self.core.config.input.follow_mouse == FollowMouseMode::Hover
            && let Some((SceneHitOwner::Window(win_id), _, _)) = &scene_hit
            && self.core.focused_on_demand_layer.is_none()
            && !self.core.pointer.is_grabbed()
            && !self.core.keyboard.is_grabbed()
            && self.core.focused_window != Some(*win_id)
        {
            // Update focused window without reordering floating Z-stack on passive hover.
            if let Some(ws_id) = self.core.layout.window_workspace(win_id)
                && let Some(ws) = self.core.layout.workspaces.get_mut(ws_id)
            {
                ws.focused_window = Some(*win_id);
            }
            self.core.layout.focused_output = Some(output_id);
            self.sync_layout_and_focus();
        }

        let under = scene_hit.map(|(_, target, surf_loc)| (target, surf_loc));
        let pointer = self.core.pointer.clone();
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pos,
                serial,
                time: evt.time(),
            },
        );
        pointer.frame(self);

        if matches!(self.core.cursor_status, CursorImageStatus::Surface(_))
            || self.core.dnd_icon.is_some()
        {
            self.schedule_output_redraw(output_id);
        }
    }

    fn on_pointer_button<B: InputBackend>(
        &mut self,
        output_id: OutputId,
        evt: B::PointerButtonEvent,
    ) {
        let serial = SERIAL_COUNTER.next_serial();
        let button = evt.button_code();
        let btn_state = evt.state();
        let pointer = self.core.pointer.clone();

        if btn_state == ButtonState::Pressed
            && !pointer.is_grabbed()
            && !self.core.keyboard.is_grabbed()
        {
            let pos = pointer.current_location();
            let scene_hit = self.hit_test_scene_on_output(output_id, pos);

            match scene_hit {
                Some((SceneHitOwner::Window(win_id), target, surf_loc)) => {
                    // Check `[[bindm]]` (`Super + LeftClick` move, `Super + RightClick` resize) first so
                    // compositor grabs intercept the press cleanly without leaking clicks to the client!
                    let mods_mask = modifiers_to_mask(self.core.keyboard.modifier_state());
                    if let Some(mouse_action) = self.core.keymap.match_mouse(
                        &self.core.active_submap,
                        mods_mask,
                        button,
                        false,
                    ) {
                        let start_data = GrabStartData {
                            focus: Some((target, surf_loc)),
                            button,
                            location: pos,
                        };
                        pointer.button(
                            self,
                            &ButtonEvent {
                                button,
                                state: btn_state,
                                serial,
                                time: evt.time(),
                            },
                        );
                        pointer.frame(self);

                        self.core.focused_on_demand_layer = None;
                        match mouse_action {
                            BindAction::MoveWindow => {
                                self.start_pointer_move_grab(win_id, start_data, serial);
                                return;
                            }
                            BindAction::ResizeWindow => {
                                self.start_pointer_resize_grab(win_id, start_data, None, serial);
                                return;
                            }
                            other => {
                                self.execute_bind_action(other);
                                return;
                            }
                        }
                    }

                    // Clicking a regular window releases any `OnDemand` layer focus (`02_WM_SPEC.md` §3.2 item 5)
                    // and focuses/raises the clicked window.
                    self.core.focused_on_demand_layer = None;
                    self.core
                        .layout
                        .apply(LayoutOp::FocusWindow { window: win_id });
                    self.sync_layout_and_focus();
                }
                Some((SceneHitOwner::Layer(layer), _, _))
                    if layer.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::OnDemand
                        && self.is_layer_eligible_for_on_demand_focus(&layer) =>
                {
                    self.core.focused_on_demand_layer = Some(layer);
                    self.sync_layout_and_focus();
                }
                _ => {}
            }
        }

        pointer.button(
            self,
            &ButtonEvent {
                button,
                state: btn_state,
                serial,
                time: evt.time(),
            },
        );
        pointer.frame(self);
    }

    fn on_pointer_axis<B: InputBackend>(&mut self, evt: B::PointerAxisEvent) {
        let horizontal_amount = evt
            .amount(Axis::Horizontal)
            .unwrap_or_else(|| evt.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.0);
        let vertical_amount = evt
            .amount(Axis::Vertical)
            .unwrap_or_else(|| evt.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.0);
        let horizontal_discrete = evt.amount_v120(Axis::Horizontal);
        let vertical_discrete = evt.amount_v120(Axis::Vertical);

        let mut frame = AxisFrame::new(evt.time()).source(evt.source());
        if horizontal_amount != 0.0 {
            frame = frame
                .relative_direction(Axis::Horizontal, evt.relative_direction(Axis::Horizontal));
            frame = frame.value(Axis::Horizontal, horizontal_amount);
            if let Some(discrete) = horizontal_discrete {
                frame = frame.v120(Axis::Horizontal, discrete as i32);
            }
        }
        if vertical_amount != 0.0 {
            frame =
                frame.relative_direction(Axis::Vertical, evt.relative_direction(Axis::Vertical));
            frame = frame.value(Axis::Vertical, vertical_amount);
            if let Some(discrete) = vertical_discrete {
                frame = frame.v120(Axis::Vertical, discrete as i32);
            }
        }
        if evt.source() == AxisSource::Finger {
            if evt.amount(Axis::Horizontal) == Some(0.0) {
                frame = frame.stop(Axis::Horizontal);
            }
            if evt.amount(Axis::Vertical) == Some(0.0) {
                frame = frame.stop(Axis::Vertical);
            }
        }

        let pointer = self.core.pointer.clone();
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// Hit-tests the complete scene on `output_id` in exact **front-to-back** Z-order:
    /// `Layer::Overlay` -> `Layer::Top` -> `SpecialWorkspace` -> `RegularWorkspace` ->
    /// `Layer::Bottom` -> `Layer::Background`.
    #[must_use]
    fn hit_test_scene_on_output(
        &self,
        output_id: OutputId,
        pos: Point<f64, Logical>,
    ) -> Option<(SceneHitOwner, PointerFocusTarget, Point<f64, Logical>)> {
        let visible = self.core.layout.visible_windows_for_output(output_id);
        let has_fullscreen = visible.iter().any(|w| {
            !w.is_in_special_workspace && matches!(w.placement, WindowPlacement::Fullscreen { .. })
        });

        let output_opt = self.core.outputs.get(output_id).map(|rt| rt.output.clone());

        // 1. `Layer::Overlay` (always frontmost).
        if let Some(ref output) = output_opt
            && let Some(hit) = hit_test_wlr_layer_level(output, WlrLayer::Overlay, false, pos)
        {
            return Some(hit);
        }

        // 2. `Layer::Top` (Waybar is hidden behind fullscreen windows unless a `Top` surface holds `Exclusive`).
        if let Some(ref output) = output_opt
            && let Some(hit) =
                hit_test_wlr_layer_level(output, WlrLayer::Top, has_fullscreen, pos)
        {
            return Some(hit);
        }

        // 3. `SpecialWorkspace` popups & windows.
        if let Some((win_id, target, loc)) = self.hit_test_window_group(&visible, true, pos) {
            return Some((SceneHitOwner::Window(win_id), target, loc));
        }

        // 4. `RegularWorkspace` popups & windows.
        if let Some((win_id, target, loc)) = self.hit_test_window_group(&visible, false, pos) {
            return Some((SceneHitOwner::Window(win_id), target, loc));
        }

        // 5. `Layer::Bottom` & `Layer::Background` (occluded when a regular window is fullscreen).
        if !has_fullscreen
            && let Some(ref output) = output_opt
        {
            if let Some(hit) = hit_test_wlr_layer_level(output, WlrLayer::Bottom, false, pos) {
                return Some(hit);
            }
            if let Some(hit) = hit_test_wlr_layer_level(output, WlrLayer::Background, false, pos) {
                return Some(hit);
            }
        }

        None
    }

    fn hit_test_window_group(
        &self,
        visible: &[soopr_core::layout::PositionedWindow<WindowId>],
        special_pass: bool,
        pos: Point<f64, Logical>,
    ) -> Option<(WindowId, PointerFocusTarget, Point<f64, Logical>)> {
        // First pass: popups belonging to windows in this group (front-to-back).
        for item in visible {
            if item.is_in_special_workspace != special_pass {
                continue;
            }
            let Some(win) = self.core.windows.get(item.window) else {
                continue;
            };
            if !win.is_mapped || !win.toplevel.alive() {
                continue;
            }
            let wl_surface = win.toplevel.wl_surface();
            let popups: Vec<_> = PopupManager::popups_for_surface(wl_surface).collect();
            for (popup, popup_rel_loc) in popups.into_iter().rev() {
                if !popup.alive() {
                    continue;
                }
                let popup_geo = popup.geometry();
                let popup_origin = Point::<i32, Logical>::from((
                    item.render_rect.x.round() as i32 + popup_rel_loc.x - popup_geo.loc.x,
                    item.render_rect.y.round() as i32 + popup_rel_loc.y - popup_geo.loc.y,
                ));
                if let Some((surf, surf_loc)) = under_from_surface_tree(
                    popup.wl_surface(),
                    pos,
                    popup_origin,
                    WindowSurfaceType::ALL,
                ) {
                    return Some((item.window, PointerFocusTarget(surf), surf_loc.to_f64()));
                }
            }
        }

        // Second pass: window surface trees in front-to-back order.
        for item in visible {
            if item.is_in_special_workspace != special_pass {
                continue;
            }
            let Some(win) = self.core.windows.get(item.window) else {
                continue;
            };
            if !win.is_mapped || !win.toplevel.alive() {
                continue;
            }
            let wl_surface = win.toplevel.wl_surface();
            let win_geo_loc = window_geometry_offset(wl_surface);
            let surf_origin = Point::<i32, Logical>::from((
                item.render_rect.x.round() as i32 - win_geo_loc.x,
                item.render_rect.y.round() as i32 - win_geo_loc.y,
            ));
            if let Some((surf, surf_loc)) =
                under_from_surface_tree(wl_surface, pos, surf_origin, WindowSurfaceType::ALL)
            {
                return Some((item.window, PointerFocusTarget(surf), surf_loc.to_f64()));
            }
        }

        None
    }
}

enum SceneHitOwner {
    Window(WindowId),
    Layer(DesktopLayerSurface),
}

fn hit_test_wlr_layer_level(
    output: &smithay::output::Output,
    level: WlrLayer,
    only_exclusive: bool,
    pos: Point<f64, Logical>,
) -> Option<(SceneHitOwner, PointerFocusTarget, Point<f64, Logical>)> {
    let candidates: Vec<(DesktopLayerSurface, Point<i32, Logical>)> = {
        let map = layer_map_for_output(output);
        let list: Vec<_> = map
            .layers_on(level)
            .rev()
            .map(|l| {
                let loc = map
                    .layer_geometry(l)
                    .map(|g| g.loc - l.geometry().loc)
                    .unwrap_or_default();
                (l.clone(), loc)
            })
            .collect();
        // Architectural Invariant #3: Drop `LayerMap` guard before traversing surface trees!
        drop(map);
        list
    };

    for (layer, local_loc) in candidates {
        if !layer.alive() || !surface_has_standard_or_fast_buffer(layer.wl_surface()) {
            continue;
        }
        if only_exclusive
            && layer.cached_state().keyboard_interactivity != KeyboardInteractivity::Exclusive
        {
            continue;
        }
        if let Some((surf, global_surf_origin)) =
            hit_test_desktop_layer(output, &layer, local_loc, pos)
        {
            return Some((
                SceneHitOwner::Layer(layer),
                PointerFocusTarget(surf),
                global_surf_origin,
            ));
        }
    }

    None
}
