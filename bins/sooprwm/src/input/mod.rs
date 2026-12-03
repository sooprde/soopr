use std::{
    borrow::Cow,
    process::{Command, Stdio},
    sync::Arc,
};

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
        InputTime, KeyState, KeyboardKeyEvent, Keycode, PointerAxisEvent, PointerButtonEvent,
    },
    desktop::{PopupKind, PopupManager, WindowSurfaceType, utils::under_from_surface_tree},
    input::{
        Seat, SeatHandler, SeatState,
        dnd::{DndFocus, Source},
        keyboard::{FilterResult, KeyboardTarget, Keysym, KeysymHandle, ModifiersState},
        pointer::{
            AxisFrame, ButtonEvent, CursorImageStatus, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent,
            PointerTarget, RelativeMotionEvent,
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
        shell::xdg::ToplevelSurface,
    },
};
use soopr_core::{
    id::{OutputId, WindowId},
    layout::{Direction, LayoutOp},
};

use crate::{render::window_geometry_offset, state::State};

/// Ordered terminal candidates spawned by `Super+Return` (`02_WM_SPEC.md` §4.2 + M1 contract).
const TERMINAL_CANDIDATES: &[&str] = &["kitty", "foot", "weston-terminal"];
/// Logical pixel step for keyboard active-split resize (`Super+Ctrl+H/J/K/L` or arrows).
const KEYBOARD_RESIZE_STEP: f64 = 40.0;

/// Surface target eligible to hold Wayland keyboard focus.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyboardFocusTarget {
    Toplevel(ToplevelSurface),
    Popup(PopupKind),
}

impl KeyboardFocusTarget {
    #[inline]
    #[must_use]
    pub fn wl_surface_ref(&self) -> &WlSurface {
        match self {
            Self::Toplevel(toplevel) => toplevel.wl_surface(),
            Self::Popup(popup) => popup.wl_surface(),
        }
    }
}

impl From<ToplevelSurface> for KeyboardFocusTarget {
    fn from(toplevel: ToplevelSurface) -> Self {
        Self::Toplevel(toplevel)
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

/// Surface target eligible to hold Wayland pointer, touch, and DnD focus.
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

#[derive(Debug, Clone, Copy)]
enum KeyAction {
    None,
    SpawnTerminal,
    CloseActive,
    FocusDirection(Direction),
    SwapDirection(Direction),
    ResizeActive { dx: f64, dy: f64 },
}

fn match_keybind(
    modifiers: ModifiersState,
    keysym: Keysym,
    already_suppressed: bool,
) -> Option<KeyAction> {
    if !modifiers.logo || modifiers.alt {
        return None;
    }

    // `binde` (repeatable): active split resize with Super+Ctrl+<H/J/K/L or Arrow>
    if modifiers.ctrl && !modifiers.shift {
        return match keysym {
            Keysym::h | Keysym::H | Keysym::Left => Some(KeyAction::ResizeActive {
                dx: -KEYBOARD_RESIZE_STEP,
                dy: 0.0,
            }),
            Keysym::l | Keysym::L | Keysym::Right => Some(KeyAction::ResizeActive {
                dx: KEYBOARD_RESIZE_STEP,
                dy: 0.0,
            }),
            Keysym::k | Keysym::K | Keysym::Up => Some(KeyAction::ResizeActive {
                dx: 0.0,
                dy: -KEYBOARD_RESIZE_STEP,
            }),
            Keysym::j | Keysym::J | Keysym::Down => Some(KeyAction::ResizeActive {
                dx: 0.0,
                dy: KEYBOARD_RESIZE_STEP,
            }),
            _ => None,
        };
    }

    // All non-repeatable `bind` actions ignore key-repeat while held.
    if already_suppressed {
        return Some(KeyAction::None);
    }

    if modifiers.shift && !modifiers.ctrl {
        return match keysym {
            Keysym::h | Keysym::H | Keysym::Left => Some(KeyAction::SwapDirection(Direction::Left)),
            Keysym::l | Keysym::L | Keysym::Right => {
                Some(KeyAction::SwapDirection(Direction::Right))
            }
            Keysym::k | Keysym::K | Keysym::Up => Some(KeyAction::SwapDirection(Direction::Up)),
            Keysym::j | Keysym::J | Keysym::Down => Some(KeyAction::SwapDirection(Direction::Down)),
            _ => None,
        };
    }

    if !modifiers.shift && !modifiers.ctrl {
        return match keysym {
            Keysym::Return | Keysym::KP_Enter => Some(KeyAction::SpawnTerminal),
            Keysym::q | Keysym::Q => Some(KeyAction::CloseActive),
            Keysym::h | Keysym::H | Keysym::Left => {
                Some(KeyAction::FocusDirection(Direction::Left))
            }
            Keysym::l | Keysym::L | Keysym::Right => {
                Some(KeyAction::FocusDirection(Direction::Right))
            }
            Keysym::k | Keysym::K | Keysym::Up => Some(KeyAction::FocusDirection(Direction::Up)),
            Keysym::j | Keysym::J | Keysym::Down => {
                Some(KeyAction::FocusDirection(Direction::Down))
            }
            _ => None,
        };
    }

    None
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

        let action = keyboard
            .input(
                self,
                keycode,
                key_state,
                serial,
                time,
                |state, modifiers, handle| {
                    let keysym = handle.modified_sym();
                    match key_state {
                        KeyState::Pressed => {
                            let already_suppressed = state.core.suppressed_keys.contains(&keycode);
                            if let Some(act) = match_keybind(*modifiers, keysym, already_suppressed)
                            {
                                if !already_suppressed {
                                    state.core.suppressed_keys.push(keycode);
                                }
                                FilterResult::Intercept(act)
                            } else {
                                FilterResult::Forward
                            }
                        }
                        KeyState::Released => {
                            if state.core.suppressed_keys.contains(&keycode) {
                                state.core.suppressed_keys.retain(|&k| k != keycode);
                                FilterResult::Intercept(KeyAction::None)
                            } else {
                                FilterResult::Forward
                            }
                        }
                    }
                },
            )
            .unwrap_or(KeyAction::None);

        self.execute_key_action(action);
    }

    fn execute_key_action(&mut self, action: KeyAction) {
        match action {
            KeyAction::None => {}
            KeyAction::SpawnTerminal => self.spawn_terminal(),
            KeyAction::CloseActive => {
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
            KeyAction::FocusDirection(dir) => {
                self.core.layout.apply(LayoutOp::FocusDirection(dir));
                self.sync_layout_and_focus();
            }
            KeyAction::SwapDirection(dir) => {
                self.core.layout.apply(LayoutOp::SwapDirection(dir));
                self.sync_layout_and_focus();
            }
            KeyAction::ResizeActive { dx, dy } => {
                self.core.layout.apply(LayoutOp::ResizeActive { dx, dy });
                self.sync_layout_and_focus();
            }
        }
    }

    fn spawn_terminal(&mut self) {
        self.core.reap_children();

        for &candidate in TERMINAL_CANDIDATES {
            match Command::new(candidate)
                .env("WAYLAND_DISPLAY", &self.core.wayland_socket_name)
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
        let hit = self.surface_under_on_output(output_id, pos);

        // `input.follow_mouse = "hover"` default (`02_WM_SPEC.md` §3.2): focus tracks genuine
        // physical pointer motion when neither pointer nor keyboard holds an active grab.
        if let Some((win_id, _, _)) = &hit
            && !self.core.pointer.is_grabbed()
            && !self.core.keyboard.is_grabbed()
            && self.core.focused_window != Some(*win_id)
        {
            self.core
                .layout
                .apply(LayoutOp::FocusWindow { window: *win_id });
            self.sync_layout_and_focus();
        }

        let under = hit.map(|(_, target, surf_loc)| (target, surf_loc));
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
            if let Some((win_id, _, _)) = self.surface_under_on_output(output_id, pos) {
                self.core
                    .layout
                    .apply(LayoutOp::FocusWindow { window: win_id });
                self.sync_layout_and_focus();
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

    /// Hit-tests popups first (front-to-back), then tiled window surface trees on `output_id`.
    #[must_use]
    pub fn surface_under_on_output(
        &self,
        output_id: OutputId,
        pos: Point<f64, Logical>,
    ) -> Option<(WindowId, PointerFocusTarget, Point<f64, Logical>)> {
        let tiles = self.core.layout.tiles_for_output(output_id);

        // 1. Check popups above all tiled windows first.
        for tile in &tiles {
            let Some(win) = self.core.windows.get(tile.window) else {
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
                    tile.render_rect.x.round() as i32 + popup_rel_loc.x - popup_geo.loc.x,
                    tile.render_rect.y.round() as i32 + popup_rel_loc.y - popup_geo.loc.y,
                ));
                if let Some((surf, surf_loc)) = under_from_surface_tree(
                    popup.wl_surface(),
                    pos,
                    popup_origin,
                    WindowSurfaceType::ALL,
                ) {
                    return Some((tile.window, PointerFocusTarget(surf), surf_loc.to_f64()));
                }
            }
        }

        // 2. Check tiled window surface trees.
        for tile in &tiles {
            let Some(win) = self.core.windows.get(tile.window) else {
                continue;
            };
            if !win.is_mapped || !win.toplevel.alive() {
                continue;
            }
            let wl_surface = win.toplevel.wl_surface();
            let win_geo_loc = window_geometry_offset(wl_surface);
            let surf_origin = Point::<i32, Logical>::from((
                tile.render_rect.x.round() as i32 - win_geo_loc.x,
                tile.render_rect.y.round() as i32 - win_geo_loc.y,
            ));
            if let Some((surf, surf_loc)) =
                under_from_surface_tree(wl_surface, pos, surf_origin, WindowSurfaceType::ALL)
            {
                return Some((tile.window, PointerFocusTarget(surf), surf_loc.to_f64()));
            }
        }

        None
    }
}
