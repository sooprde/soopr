pub mod constraints;
pub mod grabs;
pub mod resize;
pub(crate) mod shake;
pub mod volume;

use std::{
    borrow::Cow,
    process::{Command, Stdio},
    sync::Arc,
};

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Device, DeviceCapability, Event,
        GestureBeginEvent, GestureEndEvent, GesturePinchUpdateEvent as _,
        GestureSwipeUpdateEvent as _, InputBackend, InputEvent, InputTime, KeyState,
        KeyboardKeyEvent, Keycode, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
        ProximityState, TabletToolButtonEvent, TabletToolDescriptor, TabletToolEvent,
        TabletToolProximityEvent, TabletToolTipEvent, TabletToolTipState, TouchEvent,
    },
    desktop::{
        LayerSurface as DesktopLayerSurface, PopupKind, PopupManager, WindowSurfaceType,
        layer_map_for_output, utils::under_from_surface_tree,
    },
    input::{
        Seat, SeatHandler, SeatState,
        dnd::{DndFocus, Source},
        keyboard::{
            FilterResult, KeyboardSource, KeyboardTarget, Keysym, KeysymHandle, LedState,
            ModifiersState, keysyms as xkb,
        },
        pointer::{
            AxisFrame, ButtonEvent, CursorImageStatus, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData,
            MotionEvent, PointerTarget, RelativeMotionEvent,
        },
        tablet::{
            Tablet, TabletDescriptor, TabletSeatHandler, TabletSeatTrait,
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
        input_method::InputMethodSeat,
        seat::WaylandFocus,
        selection::{
            data_device::{WlOfferData, set_data_device_focus},
            primary_selection::set_primary_focus,
        },
        session_lock::LockSurface,
        shell::{
            wlr_layer::{KeyboardInteractivity, Layer as WlrLayer},
            xdg::ToplevelSurface,
        },
        virtual_keyboard::{
            VirtualKeyboardBackend, VirtualKeyboardHandler, VirtualKeyboardSpecialEvent,
        },
        virtual_pointer::{VirtualPointerBackend, VirtualPointerHandler},
    },
};
use soopr_config::{
    BindAction, FollowMouseMode, KeyLookupQuery, ModifiersMask, load_and_validate_config,
};
use soopr_core::{
    geometry::{LogicalRect, ResizeEdge},
    id::{OutputId, WindowId},
    layout::{LayoutOp, TargetMode, WindowPlacement, WorkspaceTarget},
};
use soopr_ipc::SOOPR_SOCKET_ENV;

use crate::{
    backend::Backend,
    input::constraints::is_input_grab_escape_hatch,
    protocols::layer::{
        hit_test_desktop_layer, panel_namespace, surface_has_standard_or_fast_buffer,
    },
    render::window_geometry_offset,
    state::{HeaderAction, HeaderPress, State, header_buttons},
};

/// Ordered terminal candidates spawned by `Super+Return` (`02_WM_SPEC.md` §4.2 + M1/M2 contract).
const TERMINAL_CANDIDATES: &[&str] = &["kitty", "foot", "weston-terminal"];

/// Shell-free graphical file manager fallbacks used only if `soopr-files` is missing.
const FILE_MANAGER_FALLBACKS: &[&str] = &["dolphin", "thunar", "nautilus"];

/// Surface target eligible to hold Wayland keyboard focus.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyboardFocusTarget {
    Toplevel(ToplevelSurface),
    Layer(DesktopLayerSurface),
    Popup(PopupKind),
    Lock(LockSurface),
}

impl KeyboardFocusTarget {
    #[inline]
    #[must_use]
    pub fn wl_surface_ref(&self) -> &WlSurface {
        match self {
            Self::Toplevel(toplevel) => toplevel.wl_surface(),
            Self::Layer(layer) => layer.wl_surface(),
            Self::Popup(popup) => popup.wl_surface(),
            Self::Lock(lock) => lock.wl_surface(),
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

impl From<LockSurface> for KeyboardFocusTarget {
    fn from(lock: LockSurface) -> Self {
        Self::Lock(lock)
    }
}

impl IsAlive for KeyboardFocusTarget {
    #[inline]
    fn alive(&self) -> bool {
        match self {
            Self::Toplevel(toplevel) => toplevel.alive(),
            Self::Layer(layer) => layer.alive(),
            Self::Popup(popup) => popup.alive(),
            Self::Lock(lock) => lock.alive(),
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

impl SeatHandler for State {
    type KeyboardFocus = KeyboardFocusTarget;
    type PointerFocus = PointerFocusTarget;
    type TouchFocus = PointerFocusTarget;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.core.protocols.seat_state
    }

    fn led_state_changed(&mut self, _seat: &Seat<Self>, leds: LedState) {
        if let Backend::Tty(tty) = &mut self.backend {
            for device in &mut tty.input_devices {
                if device.has_capability(smithay::reexports::input::DeviceCapability::Keyboard) {
                    device.led_update(leds.into());
                }
            }
        }
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&Self::KeyboardFocus>) {
        self.cancel_media_repeat();
        let dh = &self.core.display_handle;
        let client = focused
            .and_then(WaylandFocus::wl_surface)
            .and_then(|surf| dh.get_client(surf.id()).ok());
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);

        // M3b: shortcut inhibitors and pointer constraints are strictly focus-gated.
        let kb_surface = focused
            .and_then(WaylandFocus::wl_surface)
            .map(Cow::into_owned);
        self.sync_shortcut_inhibitor_with_focus(kb_surface.as_ref());
        self.sync_pointer_constraint_with_keyboard_focus(kb_surface.as_ref());
        self.try_activate_pointer_constraint(kb_surface.as_ref());
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        if self.core.resize_edge.is_some() && !self.is_session_locked() {
            return;
        }
        self.core.cursor_status = image;
        self.notify_cursor_capture_activity();
        self.schedule_all_outputs_redraw();
    }
}

impl TabletSeatHandler for State {
    type ToolFocus = PointerFocusTarget;

    fn tablet_tool_image(&mut self, _tool: &TabletToolDescriptor, image: CursorImageStatus) {
        self.core.cursor_status = image;
        self.notify_cursor_capture_activity();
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

/// Extracts a Linux Virtual Terminal number (`1..=12`) from either XKB `XF86Switch_VT_1..12`
/// keysyms or an explicit `Ctrl+Alt+F1..F12` chord (`01_ARCHITECTURE.md` §4.1).
#[must_use]
pub fn extract_vt_switch_target(
    mods: &ModifiersState,
    modified_sym: Keysym,
    raw_sym: Keysym,
) -> Option<i32> {
    let mod_raw = modified_sym.raw();
    if (xkb::KEY_XF86Switch_VT_1..=xkb::KEY_XF86Switch_VT_12).contains(&mod_raw) {
        return i32::try_from(mod_raw - xkb::KEY_XF86Switch_VT_1 + 1).ok();
    }
    let sym_raw = raw_sym.raw();
    if (xkb::KEY_XF86Switch_VT_1..=xkb::KEY_XF86Switch_VT_12).contains(&sym_raw) {
        return i32::try_from(sym_raw - xkb::KEY_XF86Switch_VT_1 + 1).ok();
    }
    let mut mask = modifiers_to_mask(*mods);
    mask.shift = false;
    if mask == soopr_config::keybind::VT_MODS {
        if (xkb::KEY_F1..=xkb::KEY_F12).contains(&sym_raw) {
            return i32::try_from(sym_raw - xkb::KEY_F1 + 1).ok();
        }
        if (xkb::KEY_F1..=xkb::KEY_F12).contains(&mod_raw) {
            return i32::try_from(mod_raw - xkb::KEY_F1 + 1).ok();
        }
    }
    None
}

/// Clamps an arbitrary global logical point `target` onto the union of active monitor rectangles,
/// returning `(Some(output_id), clamped_pos)` or `None` when 0 monitors are active (Invariant #1).
#[must_use]
pub fn clamp_point_to_monitors(
    monitors: &[(OutputId, LogicalRect)],
    target: Point<f64, Logical>,
) -> Option<(OutputId, Point<f64, Logical>)> {
    if monitors.is_empty() {
        return None;
    }

    for &(out_id, rect) in monitors {
        if rect.contains_point(target.x, target.y) {
            return Some((out_id, target));
        }
    }

    let mut best: Option<(OutputId, Point<f64, Logical>, f64)> = None;
    for &(out_id, rect) in monitors {
        let max_x = (rect.x + rect.width - 1e-6).max(rect.x);
        let max_y = (rect.y + rect.height - 1e-6).max(rect.y);
        let cx = target.x.clamp(rect.x, max_x);
        let cy = target.y.clamp(rect.y, max_y);
        let dx = target.x - cx;
        let dy = target.y - cy;
        let dist_sq = dx.mul_add(dx, dy * dy);
        if best.is_none_or(|(_, _, prev_dist)| dist_sq < prev_dist) {
            best = Some((out_id, Point::from((cx, cy)), dist_sq));
        }
    }

    best.map(|(id, pt, _)| (id, pt))
}

#[derive(Debug)]
enum InterceptedKeyAction {
    Bind(BindAction),
    VtSwitch(i32),
    Hardware(&'static [&'static str]),
}

fn media_step(action: &BindAction) -> bool {
    let BindAction::Spawn(argv) = action else {
        return false;
    };
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let name = std::path::Path::new(program)
        .file_name()
        .and_then(|n| n.to_str());
    match name {
        Some("brightnessctl") => args.iter().any(|s| s == "set" || s == "s"),
        // Only repeat changes handled by the detent. Never synthesize
        // uncapped volume commands for arbitrary user-defined spawns.
        Some("wpctl") => volume::Press::from_wpctl(args, true)
            .is_some_and(|press| press.action != soopr_ipc::VolumeAction::Mute),
        _ => false,
    }
}

fn press_binding(
    map: &soopr_config::CompiledKeymap,
    query: KeyLookupQuery<'_>,
) -> Option<Option<BindAction>> {
    let action = map.match_key(query).or_else(|| {
        // Some firmware reports SysRq or KEY_SELECTIVE_SCREENSHOT without Print.
        matches!(query.raw_keysym, xkb::KEY_Sys_Req | 0x1008127a)
            .then(|| {
                map.match_key(KeyLookupQuery {
                    raw_keysym: xkb::KEY_Print,
                    ..query
                })
            })
            .flatten()
    })?;
    // Also guard user configs where screenshot was placed in a repeatable bind.
    Some(action.filter(|action| {
        !(query.is_repeat && matches!(action, BindAction::Spawn(argv)
            if argv.first().is_some_and(|program| std::path::Path::new(program).ends_with("soopr-screenshot"))))
    }))
}

// Never consult user-defined binds (including bindl, release and submaps)
// on the login seat. Only fixed hardware commands can run before login.
fn greeter_key(
    tty: bool,
    mods: &ModifiersState,
    sym: Keysym,
    raw: Keysym,
) -> Option<InterceptedKeyAction> {
    if tty && let Some(vt) = extract_vt_switch_target(mods, sym, raw) {
        return Some(InterceptedKeyAction::VtSwitch(vt));
    }
    if mods.logo || mods.alt || mods.ctrl {
        return None;
    }
    let argv: &'static [&str] = match raw.raw() {
        xkb::KEY_XF86MonBrightnessUp => &["/usr/bin/brightnessctl", "set", "5%+"],
        xkb::KEY_XF86MonBrightnessDown => &["/usr/bin/brightnessctl", "set", "5%-"],
        xkb::KEY_XF86AudioMute | xkb::KEY_F10 => &[
            "/usr/bin/wpctl",
            "set-mute",
            "@DEFAULT_AUDIO_SINK@",
            "toggle",
        ],
        xkb::KEY_XF86AudioLowerVolume | xkb::KEY_F11 => &[
            "/usr/bin/wpctl",
            "set-volume",
            "@DEFAULT_AUDIO_SINK@",
            "5%-",
        ],
        xkb::KEY_XF86AudioRaiseVolume | xkb::KEY_F12 => &[
            "/usr/bin/wpctl",
            "set-volume",
            "-l",
            "1.0",
            "@DEFAULT_AUDIO_SINK@",
            "5%+",
        ],
        _ => return None,
    };
    Some(InterceptedKeyAction::Hardware(argv))
}

fn scaled_axis_delta(
    input: &soopr_config::InputConfig,
    source: AxisSource,
    amount: Option<f64>,
    v120: Option<f64>,
    remainder: &mut f64,
) -> (f64, Option<i32>) {
    let factor = if source == AxisSource::Finger {
        input.scroll_factor_touchpad
    } else {
        input.scroll_factor
    };
    let (delta, units) = axis_delta(source, amount, v120);
    // v120 and axis describe the same movement. Carry fractional wheel units
    // instead of intermittently sending axis-only frames for fine detents.
    if let Some(units) = units {
        let scaled = f64::from(units) * factor + *remainder;
        let whole = scaled.round() as i32;
        *remainder = scaled - f64::from(whole);
        return (f64::from(whole) / 8., (whole != 0).then_some(whole));
    }
    (delta * factor, None)
}

fn axis_delta(source: AxisSource, amount: Option<f64>, v120: Option<f64>) -> (f64, Option<i32>) {
    // A wheel can report both representations of the same motion.
    if matches!(source, AxisSource::Wheel | AxisSource::WheelTilt)
        && let Some(units) = v120
            .filter(|v| v.is_finite())
            .map(|v| v.round() as i32)
            .filter(|v| *v != 0)
    {
        return (f64::from(units) * 15.0 / 120.0, Some(units));
    }
    let delta = amount.filter(|v| v.is_finite()).unwrap_or_default();
    match source {
        AxisSource::Finger | AxisSource::Continuous => (delta * 0.75, None),
        // Legacy wheels sometimes provide a raw angle without high-resolution units.
        AxisSource::Wheel => (delta.clamp(-15., 15.), None),
        _ => (delta, None),
    }
}

impl State {
    /// Processes bare-metal `libinput` (and virtual input) events across all seat capabilities:
    /// keyboard, relative/absolute pointer, touchpad 3/4-finger gestures, touchscreen, and tablet.
    pub fn process_input_event<B: InputBackend>(&mut self, event: InputEvent<B>) {
        if matches!(
            &event,
            InputEvent::Keyboard { .. }
                | InputEvent::PointerMotion { .. }
                | InputEvent::PointerMotionAbsolute { .. }
                | InputEvent::PointerButton { .. }
                | InputEvent::PointerAxis { .. }
                | InputEvent::GestureSwipeBegin { .. }
                | InputEvent::GestureSwipeUpdate { .. }
                | InputEvent::GestureSwipeEnd { .. }
                | InputEvent::GesturePinchBegin { .. }
                | InputEvent::GesturePinchUpdate { .. }
                | InputEvent::GesturePinchEnd { .. }
                | InputEvent::GestureHoldBegin { .. }
                | InputEvent::GestureHoldEnd { .. }
                | InputEvent::TouchDown { .. }
                | InputEvent::TouchMotion { .. }
                | InputEvent::TouchUp { .. }
                | InputEvent::TabletToolProximity { .. }
                | InputEvent::TabletToolAxis { .. }
                | InputEvent::TabletToolTip { .. }
                | InputEvent::TabletToolButton { .. }
        ) {
            self.notify_user_input_activity();
        }

        match event {
            InputEvent::DeviceAdded { device } => self.on_device_added::<B>(device),
            InputEvent::DeviceRemoved { device } => self.on_device_removed::<B>(device),
            InputEvent::Keyboard { event } => self.on_keyboard_key_internal::<B>(event, true),
            InputEvent::PointerMotion { event } => self.on_pointer_motion::<B>(event),
            InputEvent::PointerMotionAbsolute { event } => {
                if let Some(output_id) = self.preferred_absolute_input_output() {
                    self.on_pointer_motion_absolute::<B>(output_id, event);
                }
            }
            InputEvent::PointerButton { event } => {
                let pos = self.core.pointer.current_location();
                if let Some(output_id) = self.output_at_or_focused(pos) {
                    self.on_pointer_button::<B>(output_id, event);
                } else {
                    // 0-active-output safety: forward button release/press cleanly with zero `.unwrap()`.
                    let serial = SERIAL_COUNTER.next_serial();
                    let pointer = self.core.pointer.clone();
                    pointer.button(
                        self,
                        &ButtonEvent {
                            button: event.button_code(),
                            state: event.state(),
                            serial,
                            time: event.time(),
                        },
                    );
                    pointer.frame(self);
                }
            }
            InputEvent::PointerAxis { event } => self.on_pointer_axis::<B>(event),
            InputEvent::GestureSwipeBegin { event } => self.on_gesture_swipe_begin::<B>(event),
            InputEvent::GestureSwipeUpdate { event } => self.on_gesture_swipe_update::<B>(event),
            InputEvent::GestureSwipeEnd { event } => self.on_gesture_swipe_end::<B>(event),
            InputEvent::GesturePinchBegin { event } => self.on_gesture_pinch_begin::<B>(event),
            InputEvent::GesturePinchUpdate { event } => self.on_gesture_pinch_update::<B>(event),
            InputEvent::GesturePinchEnd { event } => self.on_gesture_pinch_end::<B>(event),
            InputEvent::GestureHoldBegin { event } => self.on_gesture_hold_begin::<B>(event),
            InputEvent::GestureHoldEnd { event } => self.on_gesture_hold_end::<B>(event),
            InputEvent::TouchDown { event } => self.on_touch_down::<B>(event),
            InputEvent::TouchMotion { event } => self.on_touch_motion::<B>(event),
            InputEvent::TouchUp { event } => self.on_touch_up::<B>(event),
            InputEvent::TouchFrame { event } => self.on_touch_frame::<B>(event),
            InputEvent::TouchCancel { event } => self.on_touch_cancel::<B>(event),
            InputEvent::TabletToolProximity { event } => self.on_tablet_tool_proximity::<B>(event),
            InputEvent::TabletToolAxis { event } => self.on_tablet_tool_axis::<B>(event),
            InputEvent::TabletToolTip { event } => self.on_tablet_tool_tip::<B>(event),
            InputEvent::TabletToolButton { event } => self.on_tablet_tool_button::<B>(event),
            _ => {}
        }
    }

    /// Processes windowed input events (keyboard XKB, pointer motion, buttons, scroll axis).
    pub fn process_input_event_windowed<B: InputBackend>(
        &mut self,
        output_id: OutputId,
        event: InputEvent<B>,
    ) {
        if matches!(
            &event,
            InputEvent::Keyboard { .. }
                | InputEvent::PointerMotionAbsolute { .. }
                | InputEvent::PointerButton { .. }
                | InputEvent::PointerAxis { .. }
        ) {
            self.notify_user_input_activity();
        }

        match event {
            InputEvent::Keyboard { event } => self.on_keyboard_key_internal::<B>(event, false),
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

    pub(crate) fn initialize_numlock(&mut self) {
        if self.core.config.input.numlock_by_default {
            self.enable_numlock();
        }
    }

    /// XKB's eight core modifiers have fixed indices (Shift, Lock, Control, Mod1..5).
    /// Change only locked Mod2. Smithay broadcasts the mask and invokes led_state_changed.
    pub(crate) fn enable_numlock(&mut self) {
        const MOD2: u32 = 1 << 4;
        let keyboard = self.core.keyboard.clone();
        let mods = keyboard.modifier_state().serialized;
        if mods.locked & MOD2 == 0 {
            keyboard.with_xkb_state(self, |mut context| {
                context.set_modifier_mask(
                    mods.depressed,
                    mods.latched,
                    mods.locked | MOD2,
                    mods.layout_effective,
                );
            });
        }
    }

    pub(crate) fn cancel_media_repeat(&mut self) {
        if let Some((_, token)) = self.core.media_repeat.take() {
            self.core.loop_handle.remove(token);
        }
    }

    // Intercepted presses never reach a Wayland client to start its own repeat.
    // Repeat the resolved action without re-injecting a physical key into XKB.
    fn start_media_repeat(&mut self, key: Keycode, action: BindAction) {
        use calloop::timer::{TimeoutAction, Timer};
        use std::time::Duration;
        let input = &self.core.config.input;
        if self.is_session_locked() || input.repeat_rate_hz <= 0 {
            return;
        }
        let delay = Duration::from_millis(input.repeat_delay_ms.max(0) as u64);
        // Cap at 12 steps/sec so the serialized mixer queries can keep up.
        let period = Duration::from_secs_f64(1. / f64::from(input.repeat_rate_hz.min(12)));
        match self.core.loop_handle.insert_source(
            Timer::from_duration(delay),
            move |_, (), state| {
                if state.is_session_locked() || state.compositor_shortcuts_inhibited() {
                    state.core.media_repeat = None;
                    return TimeoutAction::Drop;
                }
                // Never build a backlog of repeats that would outlive release.
                if !state.core.osd.media_busy() {
                    state.execute_key_action(action.clone(), true);
                }
                TimeoutAction::ToDuration(period)
            },
        ) {
            Ok(token) => self.core.media_repeat = Some((key, token)),
            Err(error) => tracing::warn!(%error, "Could not start media key repeat"),
        }
    }

    // wl_keyboard v4–9 clients run their own repeat timer. Advertise rate
    // zero before forwarding a shortcut, and restore the current settings
    // after release (or before a new text key if the modifier went up first).
    pub(crate) fn publish_keyboard_repeat(&self) {
        let input = &self.core.config.input;
        let rate = if self.core.shortcut_keys.is_empty() {
            input.repeat_rate_hz
        } else {
            0
        };
        self.core
            .keyboard
            .change_repeat_info(rate, input.repeat_delay_ms);
    }

    fn begin_client_key(&mut self, key: Keycode, mods: &ModifiersState, sym: Keysym) {
        if sym.is_modifier_key() {
            return;
        }
        let shortcut = (mods.ctrl || mods.logo || mods.alt)
            && !mods.iso_level3_shift
            && !mods.iso_level5_shift;
        let repeating = self.core.shortcut_keys.is_empty();
        if shortcut {
            self.core.shortcut_keys.push(key);
        } else {
            self.core.shortcut_keys.clear();
        }
        if repeating != self.core.shortcut_keys.is_empty() {
            self.publish_keyboard_repeat();
        }
    }

    fn end_client_key(&mut self, key: Keycode) {
        if !self.core.shortcut_keys.is_empty() {
            self.core.shortcut_keys.retain(|k| *k != key);
            if self.core.shortcut_keys.is_empty() {
                self.publish_keyboard_repeat();
            }
        }
    }

    fn release_keyboard_source(&mut self, source: KeyboardSource) {
        self.cancel_media_repeat();
        let keyboard = self.core.keyboard.clone();
        // Only the last holder changes seat state. Avoid release bindings
        // during teardown and never send an orphaned intercepted release.
        for key in keyboard.pressed_keys() {
            keyboard.input_from_source(
                source,
                self,
                key,
                KeyState::Released,
                SERIAL_COUNTER.next_serial(),
                InputTime::now(),
                |state, _, _| {
                    state.end_client_key(key);
                    if state.core.suppressed_keys.contains(&key) {
                        state.core.suppressed_keys.retain(|k| *k != key);
                        FilterResult::Intercept(())
                    } else {
                        FilterResult::Forward
                    }
                },
            );
        }
    }

    pub fn release_all_pressed_keys(&mut self) {
        for (_, source) in std::mem::take(&mut self.core.keyboard_sources) {
            self.release_keyboard_source(source);
        }
        self.release_keyboard_source(KeyboardSource::MAIN);
    }

    fn on_device_added<B: InputBackend>(&mut self, device: B::Device) {
        if device.has_capability(DeviceCapability::TabletTool) {
            self.core
                .seat
                .tablet_seat()
                .add_wp_tablet(&self.core.display_handle, &TabletDescriptor::from(&device));
        }
    }

    fn on_device_removed<B: InputBackend>(&mut self, device: B::Device) {
        if device.has_capability(DeviceCapability::Keyboard)
            && let Some(source) = self.core.keyboard_sources.remove(&device.id())
        {
            self.release_keyboard_source(source);
        }
        if device.has_capability(DeviceCapability::TabletTool) {
            let tablet_seat = self.core.seat.tablet_seat();
            tablet_seat.remove_tablet(&TabletDescriptor::from(&device));
            if tablet_seat.count_tablets() == 0 {
                tablet_seat.clear_tools();
            }
        }
    }

    fn on_keyboard_key_internal<B: InputBackend>(
        &mut self,
        evt: B::KeyboardKeyEvent,
        allow_vt_switch: bool,
    ) {
        let source = *self
            .core
            .keyboard_sources
            .entry(evt.device().id())
            .or_insert_with(KeyboardSource::new_auxiliary);
        self.handle_source_key(
            source,
            evt.key_code(),
            evt.state(),
            Event::time(&evt),
            allow_vt_switch,
        );
    }

    #[cfg(test)]
    pub(crate) fn handle_key(&mut self, key: Keycode, edge: KeyState, time: InputTime, tty: bool) {
        self.handle_source_key(KeyboardSource::MAIN, key, edge, time, tty);
    }

    fn handle_source_key(
        &mut self,
        source: KeyboardSource,
        keycode: Keycode,
        key_state: KeyState,
        time: InputTime,
        allow_vt_switch: bool,
    ) {
        let serial = SERIAL_COUNTER.next_serial();
        let keyboard = self.core.keyboard.clone();
        let is_tty = allow_vt_switch && matches!(self.backend, Backend::Tty(_));

        // Smithay filters duplicate downs and unmatched releases across
        // sources before invoking this callback or updating XKB twice.
        let matched_action: Option<InterceptedKeyAction> = keyboard
            .input_from_source(
                source,
                self,
                keycode,
                key_state,
                serial,
                time,
                |state, modifiers, handle| {
                    if let Some((held, _)) = state.core.media_repeat
                        && (key_state == KeyState::Pressed || held == keycode)
                    {
                        state.cancel_media_repeat();
                    }
                    let modified_sym = handle.modified_sym();
                    let raw_sym = handle.raw_syms().first().copied().unwrap_or(modified_sym);
                    // Evdev raw code is `xkb_keycode - 8`.
                    let raw_evdev = keycode.raw().saturating_sub(8);
                    // Always propagate both halves of KEY_NUMLOCK, even in a bind submap.
                    const KEY_NUMLOCK: u32 = 69;
                    if raw_evdev == KEY_NUMLOCK
                        || raw_sym == Keysym::Num_Lock
                        || modified_sym == Keysym::Num_Lock
                    {
                        return FilterResult::Forward;
                    }
                    let mods_mask = modifiers_to_mask(*modifiers);

                    match key_state {
                        KeyState::Pressed => {
                            if state.core.greeter.is_some() {
                                let Some(action) =
                                    greeter_key(is_tty, modifiers, modified_sym, raw_sym)
                                else {
                                    return FilterResult::Forward;
                                };
                                state.core.suppressed_keys.push(keycode);
                                return FilterResult::Intercept(Some(action));
                            }

                            if raw_sym == Keysym::Escape
                                && !state.is_session_locked()
                                && (state.dismiss_menu() || state.fade_preview())
                            {
                                state.core.suppressed_keys.push(keycode);
                                return FilterResult::Intercept(None);
                            }
                            // M3b escape hatch: always reaches the compositor while a client
                            // holds a pointer constraint or a shortcuts inhibitor.
                            if state.input_grab_active()
                                && (is_input_grab_escape_hatch(modifiers, modified_sym)
                                    || is_input_grab_escape_hatch(modifiers, raw_sym))
                            {
                                state.release_input_grabs();
                                state.core.suppressed_keys.push(keycode);
                                return FilterResult::Intercept(None);
                            }

                            // Bare-metal VT switching (`Ctrl+Alt+F1..F12` / `XF86Switch_VT_1..12`).
                            if is_tty
                                && !state.compositor_shortcuts_inhibited()
                                && let Some(vt_num) =
                                    extract_vt_switch_target(modifiers, modified_sym, raw_sym)
                            {
                                state.core.suppressed_keys.push(keycode);
                                return FilterResult::Intercept(Some(
                                    InterceptedKeyAction::VtSwitch(vt_num),
                                ));
                            }

                            // `keyboard-shortcuts-inhibit-v1`: focused client gets every key.
                            if state.compositor_shortcuts_inhibited() {
                                state.begin_client_key(keycode, modifiers, modified_sym);
                                return FilterResult::Forward;
                            }
                            let query = KeyLookupQuery {
                                submap: &state.core.active_submap,
                                mods: mods_mask,
                                modified_keysym: modified_sym.raw(),
                                raw_keysym: raw_sym.raw(),
                                raw_keycode: raw_evdev,
                                on_release: false,
                                is_repeat: false,
                                session_locked: state.is_session_locked(),
                            };

                            if let Some(maybe_act) = press_binding(&state.core.keymap, query) {
                                state.core.suppressed_keys.push(keycode);
                                if !modifiers.ctrl
                                    && !modifiers.alt
                                    && !modifiers.logo
                                    && maybe_act.as_ref().is_some_and(media_step)
                                    && let Some(Some(action)) = press_binding(
                                        &state.core.keymap,
                                        KeyLookupQuery {
                                            is_repeat: true,
                                            ..query
                                        },
                                    )
                                {
                                    state.start_media_repeat(keycode, action);
                                }
                                FilterResult::Intercept(maybe_act.map(InterceptedKeyAction::Bind))
                            } else {
                                state.begin_client_key(keycode, modifiers, modified_sym);
                                FilterResult::Forward
                            }
                        }
                        KeyState::Released => {
                            state.end_client_key(keycode);
                            let was_suppressed = state.core.suppressed_keys.contains(&keycode);
                            if was_suppressed {
                                state.core.suppressed_keys.retain(|&k| k != keycode);
                            }

                            if state.core.greeter.is_some()
                                || state.compositor_shortcuts_inhibited()
                            {
                                return if was_suppressed {
                                    FilterResult::Intercept(None)
                                } else {
                                    FilterResult::Forward
                                };
                            }

                            let query = KeyLookupQuery {
                                submap: &state.core.active_submap,
                                mods: mods_mask,
                                modified_keysym: modified_sym.raw(),
                                raw_keysym: raw_sym.raw(),
                                raw_keycode: raw_evdev,
                                on_release: true,
                                is_repeat: false,
                                session_locked: state.is_session_locked(),
                            };

                            if let Some(maybe_act) = state.core.keymap.match_key(query) {
                                FilterResult::Intercept(maybe_act.map(InterceptedKeyAction::Bind))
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

        match matched_action {
            Some(InterceptedKeyAction::Hardware(argv)) => {
                if let Some((program, args)) = argv.split_first() {
                    let mut cmd = Command::new(program);
                    cmd.args(args)
                        .env_remove("GREETD_SOCK")
                        .stdin(Stdio::null());
                    crate::xwayland::reset_child_signal_mask(&mut cmd);
                    if let Ok(child) = cmd.spawn() {
                        self.core.spawned_children.push(child);
                    }
                }
            }
            Some(InterceptedKeyAction::Bind(action)) => self.execute_bind_action(action),
            Some(InterceptedKeyAction::VtSwitch(vt_num)) => {
                if let Backend::Tty(ref mut tty) = self.backend {
                    tty.switch_vt(vt_num);
                }
            }
            None => {}
        }
    }

    pub fn execute_bind_action(&mut self, action: BindAction) {
        self.execute_key_action(action, false);
    }

    fn execute_key_action(&mut self, action: BindAction, is_repeat: bool) {
        if self.core.greeter.is_some() {
            return;
        }
        match action {
            BindAction::SpawnDefaultTerminal => self.spawn_default_terminal(),
            BindAction::Spawn(argv) => {
                if !self.media_bind(&argv, is_repeat) {
                    self.spawn_command(&argv);
                }
            }
            BindAction::CloseActive => {
                // An exclusive layer owns the keyboard while the underlying
                // workspace retains its focused window for restoration.
                if self.core.dismiss_launcher() {
                    return;
                }
                if let Some(id) = self.core.focused_window {
                    self.request_window_close(id);
                }
            }
            BindAction::ToggleFullscreen => {
                if let Some(win_id) = self
                    .core
                    .focused_window
                    .filter(|&id| self.core.is_workspace_window(id))
                {
                    self.core.layout.apply(LayoutOp::SetMode {
                        window: win_id,
                        mode: TargetMode::ToggleFullscreen,
                    });
                    self.sync_layout_and_focus();
                }
            }
            BindAction::ToggleSticky | BindAction::ToggleAlwaysOnTop => {
                let _ = self.toggle_window_flag(matches!(action, BindAction::ToggleSticky));
            }
            BindAction::ToggleFloating => {
                if let Some(id) = self.core.focused_window {
                    self.toggle_window_floating(id);
                }
            }
            BindAction::FocusNext => {
                let Some(ws) = self
                    .core
                    .active_workspace_id()
                    .and_then(|id| self.core.layout.workspaces.get(id))
                else {
                    return;
                };
                // Insertion order stays stable when floating windows are raised.
                let start = ws
                    .focused_window
                    .and_then(|id| ws.elements.get_index_of(&id))
                    .map_or(0, |i| i + 1);
                let next = ws
                    .elements
                    .keys()
                    .copied()
                    .cycle()
                    .skip(start)
                    .take(ws.elements.len())
                    .find(|&id| Some(id) != ws.focused_window && self.core.is_workspace_window(id));
                if let Some(id) = next {
                    let _ = self.activate_workspace_window(id);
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
                self.apply_workspace_layout_op_animated(LayoutOp::SwitchWorkspace {
                    output: None,
                    index,
                });
            }
            BindAction::MoveToWorkspace { index, follow } => {
                if let Some(win_id) = self.core.focused_window {
                    self.apply_workspace_layout_op_animated(LayoutOp::MoveWindowToWorkspace {
                        window: win_id,
                        target: WorkspaceTarget::Number(index),
                        follow,
                    });
                }
            }
            BindAction::ToggleSpecial(name) => {
                self.core.focused_on_demand_layer = None;
                self.apply_workspace_layout_op_animated(LayoutOp::ToggleSpecialWorkspace { name });
            }
            BindAction::MoveToSpecial { name, follow } => {
                if let Some(win_id) = self.core.focused_window {
                    self.apply_workspace_layout_op_animated(LayoutOp::MoveWindowToWorkspace {
                        window: win_id,
                        target: WorkspaceTarget::Special(name),
                        follow,
                    });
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

    /// Exports the compositor session to a child: Wayland socket, IPC socket and, when the lazy
    /// `xwayland-satellite` sockets are bound, `DISPLAY=:<N>` (no process runs until first use).
    /// Also defaults the child's working directory to `$HOME` so terminals and launcher/dock apps
    /// never start trapped inside a build/repository directory, and unblocks `SIGINT`/`SIGTERM`/`SIGCHLD`
    /// masked by `calloop::Signals` on the parent thread.
    pub(crate) fn apply_session_env(&self, cmd: &mut Command) {
        cmd.env("WAYLAND_DISPLAY", &self.core.wayland_socket_name)
            .env(
                "XCURSOR_SIZE",
                crate::render::cursor_size(self.core.config.theme.cursor_size).to_string(),
            )
            .env(SOOPR_SOCKET_ENV, &self.core.ipc.socket_path)
            .stdin(Stdio::null());
        if let Some(home) = user_home_dir() {
            cmd.current_dir(home);
        }
        if let Some(display) = self.core.xwayland_satellite.display_env() {
            cmd.env("DISPLAY", display);
        }
        // Ensure sibling binaries (`sooprtheme`, `sooprctl`) are always in child `PATH` even when
        // running uninstalled directly from `/mnt/soopr/target/release/sooprwm` inside a clean VM.
        if let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
        {
            let current_path = std::env::var_os("PATH").unwrap_or_default();
            let already_listed = std::env::split_paths(&current_path).any(|p| p == exe_dir);
            if !already_listed {
                let mut paths = Vec::with_capacity(16);
                paths.push(exe_dir.to_path_buf());
                paths.extend(std::env::split_paths(&current_path));
                if let Ok(joined) = std::env::join_paths(paths) {
                    cmd.env("PATH", joined);
                }
            }
        }
        crate::xwayland::reset_child_signal_mask(cmd);
    }

    pub fn spawn_command(&mut self, argv: &[String]) {
        // Older installations retain the original Super+N binding.
        if argv == ["swaync-client", "-t", "-sw"] {
            self.try_spawn_command(&["soopr-panel".into(), "swaync".into()], false);
            return;
        }
        if argv == ["soopr-files"] {
            let manager = self.core.config.default_apps.file_manager.clone();
            if FILE_MANAGER_FALLBACKS.contains(&manager.as_str())
                && self.try_spawn_command(&[manager], true)
            {
                return;
            }
            if self.try_spawn_command(argv, true) {
                return;
            }
            for &fallback in FILE_MANAGER_FALLBACKS {
                let candidate = [String::from(fallback)];
                if self.try_spawn_command(&candidate, true) {
                    return;
                }
            }
            tracing::warn!("Failed to spawn soopr-files or any fallback file manager");
            return;
        }
        self.try_spawn_command(argv, false);
    }

    pub(crate) fn try_spawn_command(&mut self, argv: &[String], optional: bool) -> bool {
        if self.core.greeter.is_some() {
            return false;
        }
        self.core.reap_children();
        let Some((program, args)) = argv.split_first() else {
            return false;
        };

        let resolved_program = if !program.contains('/')
            && let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
        {
            let sibling = exe_dir.join(program);
            if sibling.is_file() {
                sibling
            } else if crate::shell::icons::utility(program)
                && std::env::var_os("PATH").is_none_or(|paths| {
                    !std::env::split_paths(&paths).any(|dir| dir.join(program).is_file())
                })
                && let Some(repo_pkg) = exe_dir
                    .parent()
                    .and_then(std::path::Path::parent)
                    .map(|root| root.join("packaging").join(program))
                && repo_pkg.is_file()
            {
                repo_pkg
            } else {
                std::path::PathBuf::from(program)
            }
        } else {
            std::path::PathBuf::from(program)
        };

        let mut cmd = Command::new(&resolved_program);
        if resolved_program.ends_with("sooprtheme")
            && args.first().is_some_and(|arg| arg == "daemon")
        {
            cmd.env("SOOPR_SESSION_PID", std::process::id().to_string());
        }
        cmd.args(args);
        self.apply_session_env(&mut cmd);
        match cmd.spawn() {
            Ok(child) => {
                tracing::info!(
                    command = %program,
                    pid = child.id(),
                    WAYLAND_DISPLAY = %self.core.wayland_socket_name,
                    SOOPR_SOCKET = %self.core.ipc.socket_path.display(),
                    "Spawned client process"
                );
                self.core.spawned_children.push(child);
                true
            }
            Err(_) if optional => false,
            Err(err) => {
                tracing::warn!(
                    command = %program,
                    error = %err,
                    "Failed to spawn configured command"
                );
                false
            }
        }
    }

    fn spawn_default_terminal(&mut self) {
        self.core.reap_children();

        for &candidate in TERMINAL_CANDIDATES {
            let mut cmd = Command::new(candidate);
            self.apply_session_env(&mut cmd);
            match cmd.spawn() {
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

    fn update_edge(&mut self, id: OutputId, pos: Point<f64, Logical>) {
        if self.core.greeter.is_some() {
            return;
        }
        self.dock_motion(id, pos.x, pos.y);
        let Some(mon) = self.core.layout.monitors.get(&id) else {
            return;
        };
        let area = mon.logical_rect;
        let before = self.core.edge.output;
        let distance = area.x + area.width - pos.x;
        if before.is_none() && distance > 2. {
            return;
        }
        if self.is_session_locked()
            || self.core.pointer.is_grabbed()
            || self.core.keyboard.is_grabbed()
            || self.core.header_button.is_some()
            || self
                .core
                .focused_window
                .and_then(|w| self.core.windows.get(w))
                .is_some_and(crate::state::WindowCore::is_overlay)
        {
            self.core.edge.shown = false;
        } else {
            let top = self.core.outputs.get(id).map_or(40., |out| {
                f64::from(
                    smithay::desktop::layer_map_for_output(&out.output)
                        .non_exclusive_zone()
                        .loc
                        .y,
                )
                .max(40.)
            });
            self.core
                .edge
                .motion(id, distance, pos.y - area.y, area.height, top);
        }
        if let Some(prev) = before {
            self.schedule_output_redraw(prev);
        }
        if self.core.edge.shown && before != Some(id) {
            self.schedule_output_redraw(id);
        }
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

        let host_pos = evt.position_transformed(output_logical_size) + output_loc;
        let host_delta = self
            .core
            .last_host_pointer_pos
            .replace(host_pos)
            .map_or_else(Point::default, |prev| host_pos - prev);

        // M3b pointer constraints: `locked` only emits relative deltas, `confined` clamps.
        let Some(pos) = self.constrain_host_motion(output_id, host_pos, host_delta, evt.time())
        else {
            return;
        };
        self.update_edge(output_id, pos);
        self.resume_header_drag(pos);
        let serial = SERIAL_COUNTER.next_serial();
        let scene_hit = self.hit_test_decorated_scene(output_id, pos);
        self.update_hover(scene_hit.as_ref(), pos);

        // `input.follow_mouse` policy (`02_WM_SPEC.md` §3.2):
        // - While locked (`ext-session-lock-v1`), moving onto another monitor focuses its `LockSurface`.
        // - `Hover`: keyboard & layout focus follow genuine physical pointer motion across windows
        //   when no `OnDemand`/`Exclusive` layer surface is holding focus.
        // - `Click` / `Sloppy`: keyboard focus stays until an explicit click or keybind.
        if self.is_session_locked() {
            if self.core.layout.focused_output != Some(output_id) {
                self.core.layout.focused_output = Some(output_id);
                self.sync_layout_and_focus();
            }
        } else if self.follow_window_hover()
            && let Some((SceneHitOwner::Window(win_id), _)) = &scene_hit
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

        let under = scene_hit.and_then(|(_, focus)| focus);
        let pointer = self.core.pointer.clone();
        let focus_before = self.pointer_focus_surface().map(|s| s.id());
        pointer.motion(
            self,
            under.clone(),
            &MotionEvent {
                location: pos,
                serial,
                time: evt.time(),
            },
        );
        if host_delta.x != 0.0 || host_delta.y != 0.0 {
            pointer.relative_motion(
                self,
                under,
                &RelativeMotionEvent {
                    delta: host_delta,
                    delta_unaccel: host_delta,
                    time: evt.time(),
                },
            );
        }
        pointer.frame(self);
        self.notify_cursor_capture_activity();

        // Pointer entered a new surface: a pending lock/confine request may now be granted.
        if self.pointer_focus_surface().map(|s| s.id()) != focus_before {
            let kb_surface = self.keyboard_focus_surface();
            self.try_activate_pointer_constraint(kb_surface.as_ref());
        }

        // Winit hides the host cursor. Repaint named sprites on real motion
        // even after the final shake frame has stopped the animation timer.
        if !matches!(self.core.cursor_status, CursorImageStatus::Hidden)
            || self.core.dnd_icon.is_some()
            || matches!(self.backend, Backend::Tty(_))
        {
            self.schedule_output_redraw(output_id);
        }
    }

    fn collect_monitor_rects(&self) -> Vec<(OutputId, LogicalRect)> {
        self.core
            .layout
            .monitors
            .iter()
            .map(|(&id, m)| (id, m.logical_rect))
            .collect()
    }

    fn output_at_or_focused(&self, pos: Point<f64, Logical>) -> Option<OutputId> {
        let monitors = self.collect_monitor_rects();
        clamp_point_to_monitors(&monitors, pos)
            .map(|(id, _)| id)
            .or(self.core.layout.focused_output)
    }

    fn preferred_absolute_input_output(&self) -> Option<OutputId> {
        // Prefer built-in panel (`eDP-*` / `DSI-*`) for integrated touchscreens/digitizers,
        // falling back to focused output or first active output.
        self.core
            .outputs
            .iter()
            .find_map(|(id, rt)| {
                let name = rt.output.name();
                (name.starts_with("eDP") || name.starts_with("DSI")).then_some(id)
            })
            .or(self.core.layout.focused_output)
            .or_else(|| self.core.outputs.keys().next())
    }

    fn transform_absolute_on_output<B: InputBackend, E: AbsolutePositionEvent<B>>(
        &self,
        output_id: OutputId,
        evt: &E,
    ) -> Option<Point<f64, Logical>> {
        let out_rt = self.core.outputs.get(output_id)?;
        let mode = out_rt.output.current_mode()?;
        let scale = out_rt.output.current_scale().fractional_scale();
        let transform = out_rt.output.current_transform();
        let logical_size = transform
            .transform_size(mode.size)
            .to_f64()
            .to_logical(scale)
            .to_i32_round();
        let raw_size = transform.invert().transform_size(logical_size);
        let pt_in_output =
            transform.transform_point_in(evt.position_transformed(raw_size), &raw_size.to_f64());
        Some(pt_in_output + out_rt.output.current_location().to_f64())
    }

    fn on_pointer_motion<B: InputBackend>(&mut self, evt: B::PointerMotionEvent) {
        let delta = evt.delta();
        let delta_unaccel = evt.delta_unaccel();
        let pointer = self.core.pointer.clone();
        let prev_pos = pointer.current_location();
        let monitors = self.collect_monitor_rects();

        let prev_output = clamp_point_to_monitors(&monitors, prev_pos).map(|(id, _)| id);
        let Some((cand_output, clamped_target)) =
            clamp_point_to_monitors(&monitors, prev_pos + delta)
        else {
            // 0 outputs connected (e.g. headless/unplugged dock): forward relative motion safely.
            if delta.x != 0.0 || delta.y != 0.0 || delta_unaccel.x != 0.0 || delta_unaccel.y != 0.0
            {
                pointer.relative_motion(
                    self,
                    None,
                    &RelativeMotionEvent {
                        delta,
                        delta_unaccel,
                        time: evt.time(),
                    },
                );
                pointer.frame(self);
            }
            return;
        };

        let constraint_output = prev_output.unwrap_or(cand_output);
        let Some(pos) = self.constrain_pointer_motion(
            constraint_output,
            clamped_target,
            delta,
            delta_unaccel,
            evt.time(),
        ) else {
            return;
        };

        let output_id = clamp_point_to_monitors(&monitors, pos).map_or(cand_output, |(id, _)| id);
        self.update_edge(output_id, pos);
        self.resume_header_drag(pos);
        let serial = SERIAL_COUNTER.next_serial();
        let scene_hit = self.hit_test_decorated_scene(output_id, pos);
        self.update_hover(scene_hit.as_ref(), pos);

        if self.is_session_locked() {
            if self.core.layout.focused_output != Some(output_id) {
                self.core.layout.focused_output = Some(output_id);
                self.sync_layout_and_focus();
            }
        } else if self.follow_window_hover()
            && let Some((SceneHitOwner::Window(win_id), _)) = &scene_hit
            && self.core.focused_on_demand_layer.is_none()
            && !self.core.pointer.is_grabbed()
            && !self.core.keyboard.is_grabbed()
            && self.core.focused_window != Some(*win_id)
        {
            if let Some(ws_id) = self.core.layout.window_workspace(win_id)
                && let Some(ws) = self.core.layout.workspaces.get_mut(ws_id)
            {
                ws.focused_window = Some(*win_id);
            }
            self.core.layout.focused_output = Some(output_id);
            self.sync_layout_and_focus();
        } else if !self.core.pointer.is_grabbed()
            && self.core.layout.focused_output != Some(output_id)
            && prev_output != Some(output_id)
        {
            self.core.layout.focused_output = Some(output_id);
        }

        let under = scene_hit.and_then(|(_, focus)| focus);
        let focus_before = self.pointer_focus_surface().map(|s| s.id());
        pointer.motion(
            self,
            under.clone(),
            &MotionEvent {
                location: pos,
                serial,
                time: evt.time(),
            },
        );
        if delta.x != 0.0 || delta.y != 0.0 || delta_unaccel.x != 0.0 || delta_unaccel.y != 0.0 {
            pointer.relative_motion(
                self,
                under,
                &RelativeMotionEvent {
                    delta,
                    delta_unaccel,
                    time: evt.time(),
                },
            );
        }
        pointer.frame(self);
        self.notify_cursor_capture_activity();

        if self.pointer_focus_surface().map(|s| s.id()) != focus_before {
            let kb_surface = self.keyboard_focus_surface();
            self.try_activate_pointer_constraint(kb_surface.as_ref());
        }

        if matches!(self.backend, Backend::Tty(_))
            || matches!(self.core.cursor_status, CursorImageStatus::Surface(_))
            || self.core.dnd_icon.is_some()
        {
            self.schedule_output_redraw(output_id);
            if let Some(prev_out) = prev_output
                && prev_out != output_id
            {
                self.schedule_output_redraw(prev_out);
            }
        }
    }

    fn on_gesture_swipe_begin<B: InputBackend>(&mut self, evt: B::GestureSwipeBeginEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.core.pointer.clone();
        pointer.gesture_swipe_begin(
            self,
            &GestureSwipeBeginEvent {
                serial,
                time: evt.time(),
                fingers: evt.fingers(),
            },
        );
    }

    fn on_gesture_swipe_update<B: InputBackend>(&mut self, evt: B::GestureSwipeUpdateEvent) {
        let pointer = self.core.pointer.clone();
        pointer.gesture_swipe_update(
            self,
            &GestureSwipeUpdateEvent {
                time: evt.time(),
                delta: evt.delta(),
            },
        );
    }

    fn on_gesture_swipe_end<B: InputBackend>(&mut self, evt: B::GestureSwipeEndEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.core.pointer.clone();
        pointer.gesture_swipe_end(
            self,
            &GestureSwipeEndEvent {
                serial,
                time: evt.time(),
                cancelled: evt.cancelled(),
            },
        );
    }

    fn on_gesture_pinch_begin<B: InputBackend>(&mut self, evt: B::GesturePinchBeginEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.core.pointer.clone();
        pointer.gesture_pinch_begin(
            self,
            &GesturePinchBeginEvent {
                serial,
                time: evt.time(),
                fingers: evt.fingers(),
            },
        );
    }

    fn on_gesture_pinch_update<B: InputBackend>(&mut self, evt: B::GesturePinchUpdateEvent) {
        let pointer = self.core.pointer.clone();
        pointer.gesture_pinch_update(
            self,
            &GesturePinchUpdateEvent {
                time: evt.time(),
                delta: evt.delta(),
                scale: evt.scale(),
                rotation: evt.rotation(),
            },
        );
    }

    fn on_gesture_pinch_end<B: InputBackend>(&mut self, evt: B::GesturePinchEndEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.core.pointer.clone();
        pointer.gesture_pinch_end(
            self,
            &GesturePinchEndEvent {
                serial,
                time: evt.time(),
                cancelled: evt.cancelled(),
            },
        );
    }

    fn on_gesture_hold_begin<B: InputBackend>(&mut self, evt: B::GestureHoldBeginEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.core.pointer.clone();
        pointer.gesture_hold_begin(
            self,
            &GestureHoldBeginEvent {
                serial,
                time: evt.time(),
                fingers: evt.fingers(),
            },
        );
    }

    fn on_gesture_hold_end<B: InputBackend>(&mut self, evt: B::GestureHoldEndEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.core.pointer.clone();
        pointer.gesture_hold_end(
            self,
            &GestureHoldEndEvent {
                serial,
                time: evt.time(),
                cancelled: evt.cancelled(),
            },
        );
    }

    fn focus_scene_target_on_press(&mut self, output_id: OutputId, pos: Point<f64, Logical>) {
        if self.core.pointer.is_grabbed() || self.core.keyboard.is_grabbed() {
            return;
        }
        let hit = self.hit_test_decorated_scene(output_id, pos);
        self.focus_pressed_owner(output_id, hit.map(|(owner, _)| owner));
    }

    fn focus_pressed_owner(&mut self, output_id: OutputId, owner: Option<SceneHitOwner>) {
        if self.is_session_locked() {
            self.core.layout.focused_output = Some(output_id);
            self.sync_layout_and_focus();
            return;
        }
        match owner {
            Some(
                SceneHitOwner::Window(win_id)
                | SceneHitOwner::Header(win_id, _)
                | SceneHitOwner::Resize(win_id, _),
            ) => {
                self.core.focused_on_demand_layer = None;
                self.core
                    .layout
                    .apply(LayoutOp::FocusWindow { window: win_id });
            }
            // The trigger runs on release. Clearing focus on press would let
            // GTK dismiss the owner before a second click can toggle it off.
            Some(SceneHitOwner::Layer(layer))
                if panel_namespace(layer.namespace()) == "waybar"
                    && self
                        .core
                        .focused_window
                        .and_then(|id| self.core.windows.get(id))
                        .is_some_and(|w| w.top_anchor.is_some()) =>
            {
                return;
            }
            Some(SceneHitOwner::Layer(layer))
                if layer.cached_state().keyboard_interactivity
                    == KeyboardInteractivity::OnDemand
                    && self.is_layer_eligible_for_on_demand_focus(&layer) =>
            {
                self.core.focused_on_demand_layer = Some(layer);
            }
            Some(SceneHitOwner::Lock | SceneHitOwner::Dock(_)) => return,
            other => {
                let layer = match other {
                    Some(SceneHitOwner::Layer(layer)) => {
                        let state = layer.cached_state();
                        Some((state.layer, state.keyboard_interactivity))
                    }
                    _ => None,
                };
                if !clears_toplevel_focus(layer) {
                    return;
                }
                // Clear layout focus too, so the next sync unsets xdg Activated
                // and does not immediately restore the old keyboard target.
                self.core.focused_on_demand_layer = None;
                if let Some(id) = self.core.layout.focused_window()
                    && let Some(ws_id) = self.core.layout.window_workspace(&id)
                    && let Some(ws) = self.core.layout.workspaces.get_mut(ws_id)
                {
                    ws.focused_window = None;
                }
            }
        }
        self.sync_layout_and_focus();
    }

    fn on_touch_down<B: InputBackend>(&mut self, evt: B::TouchDownEvent) {
        let Some(output_id) = self.preferred_absolute_input_output() else {
            return;
        };
        let Some(touch_loc) = self.transform_absolute_on_output(output_id, &evt) else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        self.focus_scene_target_on_press(output_id, touch_loc);

        let under = self
            .hit_test_scene_on_output(output_id, touch_loc)
            .map(|(_, target, loc)| (target, loc));
        let touch = self.core.touch.clone();
        touch.down(
            self,
            under,
            &DownEvent {
                slot: evt.slot(),
                location: touch_loc,
                serial,
                time: evt.time(),
            },
        );
    }

    fn on_touch_motion<B: InputBackend>(&mut self, evt: B::TouchMotionEvent) {
        let Some(output_id) = self.preferred_absolute_input_output() else {
            return;
        };
        let Some(touch_loc) = self.transform_absolute_on_output(output_id, &evt) else {
            return;
        };
        let under = self
            .hit_test_scene_on_output(output_id, touch_loc)
            .map(|(_, target, loc)| (target, loc));
        let touch = self.core.touch.clone();
        touch.motion(
            self,
            under,
            &TouchMotionEvent {
                slot: evt.slot(),
                location: touch_loc,
                time: evt.time(),
            },
        );
    }

    fn on_touch_up<B: InputBackend>(&mut self, evt: B::TouchUpEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let touch = self.core.touch.clone();
        touch.up(
            self,
            &UpEvent {
                slot: evt.slot(),
                serial,
                time: evt.time(),
            },
        );
    }

    fn on_touch_frame<B: InputBackend>(&mut self, _evt: B::TouchFrameEvent) {
        let touch = self.core.touch.clone();
        touch.frame(self);
    }

    fn on_touch_cancel<B: InputBackend>(&mut self, _evt: B::TouchCancelEvent) {
        let touch = self.core.touch.clone();
        touch.cancel(self);
    }

    fn on_tablet_tool_proximity<B: InputBackend>(&mut self, evt: B::TabletToolProximityEvent) {
        let Some(output_id) = self.preferred_absolute_input_output() else {
            return;
        };
        let Some(pointer_location) = self.transform_absolute_on_output(output_id, &evt) else {
            return;
        };

        let dh = self.core.display_handle.clone();
        let tablet_seat = self.core.seat.tablet_seat();
        let tool_desc = evt.tool();
        let tablet = tablet_seat.get_tablet(&TabletDescriptor::from(&evt.device()));
        let tool = tablet_seat
            .get_tool(&tool_desc)
            .unwrap_or_else(|| tablet_seat.add_wp_tool(self, &dh, &tool_desc));

        let under = self
            .hit_test_scene_on_output(output_id, pointer_location)
            .map(|(_, target, loc)| (target, loc));
        let pointer = self.core.pointer.clone();
        pointer.motion(
            self,
            under.clone(),
            &MotionEvent {
                location: pointer_location,
                serial: SERIAL_COUNTER.next_serial(),
                time: evt.time(),
            },
        );
        pointer.frame(self);

        if let Some(tablet) = tablet {
            let frame = tool::AxisFrame {
                pressure: evt.pressure_has_changed().then(|| evt.pressure()),
                distance: evt.distance_has_changed().then(|| evt.distance()),
                tilt: evt.tilt_has_changed().then(|| evt.tilt()),
                rotation: evt.rotation_has_changed().then(|| evt.rotation()),
                slider: evt.slider_has_changed().then(|| evt.slider_position()),
                wheel: evt
                    .wheel_has_changed()
                    .then(|| (evt.wheel_delta(), evt.wheel_delta_discrete())),
            };

            match evt.state() {
                ProximityState::In => {
                    tool.proximity_in(
                        self,
                        under,
                        tablet,
                        &tool::ProximityInEvent {
                            location: pointer_location,
                            axis: Some(frame),
                            serial: SERIAL_COUNTER.next_serial(),
                            time: evt.time(),
                        },
                    );
                }
                ProximityState::Out => {
                    tool.proximity_out(
                        self,
                        &tool::ProximityOutEvent {
                            serial: SERIAL_COUNTER.next_serial(),
                            time: evt.time(),
                        },
                    );
                }
            }
            tool.frame(self, evt.time());
        }

        if matches!(self.backend, Backend::Tty(_)) {
            self.schedule_output_redraw(output_id);
        }
    }

    fn on_tablet_tool_axis<B: InputBackend>(&mut self, evt: B::TabletToolAxisEvent) {
        let Some(output_id) = self.preferred_absolute_input_output() else {
            return;
        };
        let Some(pointer_location) = self.transform_absolute_on_output(output_id, &evt) else {
            return;
        };

        let tablet_seat = self.core.seat.tablet_seat();
        let tool = tablet_seat.get_tool(&evt.tool());
        let under = self
            .hit_test_scene_on_output(output_id, pointer_location)
            .map(|(_, target, loc)| (target, loc));
        let time = evt.time();
        let pointer = self.core.pointer.clone();
        pointer.motion(
            self,
            under.clone(),
            &MotionEvent {
                location: pointer_location,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );

        if let Some(tool) = tool {
            let frame = tool::AxisFrame {
                pressure: evt.pressure_has_changed().then(|| evt.pressure()),
                distance: evt.distance_has_changed().then(|| evt.distance()),
                tilt: evt.tilt_has_changed().then(|| evt.tilt()),
                rotation: evt.rotation_has_changed().then(|| evt.rotation()),
                slider: evt.slider_has_changed().then(|| evt.slider_position()),
                wheel: evt
                    .wheel_has_changed()
                    .then(|| (evt.wheel_delta(), evt.wheel_delta_discrete())),
            };
            tool.axis(self, frame);
            tool.motion(
                self,
                under,
                &tool::MotionEvent {
                    location: pointer_location,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
            tool.frame(self, time);
        }

        pointer.frame(self);
        if matches!(self.backend, Backend::Tty(_)) {
            self.schedule_output_redraw(output_id);
        }
    }

    fn on_tablet_tool_tip<B: InputBackend>(&mut self, evt: B::TabletToolTipEvent) {
        let Some(tool) = self.core.seat.tablet_seat().get_tool(&evt.tool()) else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        match evt.tip_state() {
            TabletToolTipState::Down => {
                tool.down(
                    self,
                    &tool::DownEvent {
                        serial,
                        time: evt.time(),
                    },
                );
                let pos = self.core.pointer.current_location();
                if let Some(output_id) = self.output_at_or_focused(pos) {
                    self.focus_scene_target_on_press(output_id, pos);
                }
            }
            TabletToolTipState::Up => {
                tool.up(
                    self,
                    &tool::UpEvent {
                        serial,
                        time: evt.time(),
                    },
                );
            }
        }
        tool.frame(self, evt.time());
    }

    fn on_tablet_tool_button<B: InputBackend>(&mut self, evt: B::TabletToolButtonEvent) {
        let Some(tool) = self.core.seat.tablet_seat().get_tool(&evt.tool()) else {
            return;
        };
        tool.button(
            self,
            &tool::ButtonEvent {
                serial: SERIAL_COUNTER.next_serial(),
                button: evt.button(),
                state: evt.button_state(),
                time: evt.time(),
            },
        );
        tool.frame(self, evt.time());
    }

    fn follow_window_hover(&self) -> bool {
        // Keep search and bar panels active while the pointer crosses other windows.
        self.core.config.input.follow_mouse == FollowMouseMode::Hover
            && !self
                .core
                .focused_window
                .and_then(|id| self.core.windows.get(id))
                .is_some_and(|w| {
                    (w.top_anchor.is_some() || crate::protocols::xdg::is_search_panel(&w.app_id))
                        && w.tier == soopr_config::schema::WindowTier::Popup
                })
    }

    fn update_hover(&mut self, hit: Option<&SceneHit>, pos: Point<f64, Logical>) {
        // Waybar custom modules have no enter/leave hook. The first target
        // spans 28px below 6px panel padding and a 2px margin (left.css).
        let logo = match hit {
            Some((SceneHitOwner::Layer(layer), Some((target, origin))))
                if self.core.config.appearance.bar_position == soopr_config::BarPosition::Left
                    && panel_namespace(layer.namespace()) == "waybar"
                    && layer.wl_surface() == &target.0
                    && (8.0..36.0).contains(&(pos.y - origin.y)) =>
            {
                Some(target.0.id())
            }
            _ => None,
        };
        if logo != self.core.logo_hover {
            self.core.logo_hover = logo;
            if self.core.logo_hover.is_some() {
                self.refresh_logo();
            }
        }
        if !self.core.pointer.is_grabbed() {
            let edge = match hit {
                Some((SceneHitOwner::Resize(_, edge), _)) => Some(*edge),
                _ => None,
            };
            self.set_resize_cursor(edge);
        }
        let hover = match hit {
            Some((SceneHitOwner::Header(id, action), _)) if !self.core.pointer.is_grabbed() => {
                Some((*id, *action))
            }
            _ => None,
        };
        if self.core.header_hover != hover {
            self.core.header_hover = hover;
            self.schedule_all_outputs_redraw();
        }
    }

    pub fn refresh_pointer_target(&mut self) {
        let pointer = self.core.pointer.clone();
        if pointer.is_grabbed() {
            return;
        }
        let location = pointer.current_location();
        let hit = self
            .output_at_or_focused(location)
            .and_then(|output| self.hit_test_decorated_scene(output, location));
        self.update_hover(hit.as_ref(), location);
        pointer.motion(
            self,
            hit.and_then(|(_, focus)| focus),
            &MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::now(),
            },
        );
        pointer.frame(self);
    }

    pub(crate) fn activate_header_button(&mut self, id: WindowId, action: HeaderAction) {
        match action {
            HeaderAction::Minimize => {
                let _ = self.minimize_window(id);
            }
            HeaderAction::ToggleMaximize => {
                let maximized = self
                    .core
                    .windows
                    .get(id)
                    .is_some_and(|win| win.is_maximized);
                self.set_floating_maximized(id, !maximized);
                self.refresh_pointer_target();
            }
            HeaderAction::Close => {
                self.request_window_close(id);
            }
            HeaderAction::Drag => {}
        }
    }

    pub(crate) fn resume_header_drag(&mut self, pos: Point<f64, Logical>) {
        let Some(HeaderPress::PendingDrag(id, serial)) = self.core.header_button else {
            return;
        };
        let pointer = self.core.pointer.clone();
        if !pointer.has_grab(serial) || self.is_session_locked() {
            self.core.header_button = None;
            return;
        }
        let Some(start) = pointer.grab_start_data() else {
            return;
        };
        let delta = pos - start.location;
        if delta.x.hypot(delta.y) < 4. {
            return;
        }
        self.core.header_button = None;
        self.core.last_header_click = None;
        self.restore_snap(id, Some((start.location.x, start.location.y)));
        self.start_pointer_move_grab(id, start, serial);
    }

    fn on_pointer_button<B: InputBackend>(
        &mut self,
        output_id: OutputId,
        evt: B::PointerButtonEvent,
    ) {
        self.handle_pointer_button(output_id, evt.button_code(), evt.state(), evt.time());
    }

    pub(crate) fn handle_pointer_button(
        &mut self,
        output_id: OutputId,
        button: u32,
        btn_state: ButtonState,
        time: InputTime,
    ) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.core.pointer.clone();

        let previous_click = if btn_state == ButtonState::Pressed {
            self.core.last_header_click.take()
        } else {
            None
        };
        let resizing = self.core.resize_edge.is_some();
        if btn_state == ButtonState::Released {
            match self.core.header_button {
                Some(HeaderPress::PendingDrag(..)) if button == 0x110 => {
                    self.core.header_button = None
                }
                Some(HeaderPress::Control(pressed)) if pressed == button => {
                    self.core.header_button = None;
                    self.refresh_pointer_target();
                    return;
                }
                _ => {}
            }
        }
        if btn_state == ButtonState::Pressed
            && !pointer.is_grabbed()
            && !self.core.keyboard.is_grabbed()
        {
            let pos = pointer.current_location();
            if button == 0x110
                && !self.is_session_locked()
                && let Some(mon) = self.core.layout.monitors.get(&output_id)
                && self.core.edge.hit(
                    output_id,
                    mon.logical_rect.x + mon.logical_rect.width - pos.x,
                    pos.y - mon.logical_rect.y,
                )
            {
                self.core.header_button = Some(HeaderPress::Control(button));
                self.core.edge.shown = false;
                self.dismiss_preview();
                self.schedule_output_redraw(output_id);
                self.spawn_command(&["soopr-launcher".to_owned()]);
                return;
            }
            let scene_hit = self.hit_test_decorated_scene(output_id, pos);
            self.update_hover(scene_hit.as_ref(), pos);

            if let Some((SceneHitOwner::Dock(hit), _)) = scene_hit {
                if !matches!(
                    hit,
                    crate::shell::dock::Hit::Preview(..) | crate::shell::dock::Hit::Scroll(_)
                ) && let Some(id) = self.core.focused_window
                    && self
                        .core
                        .windows
                        .get(id)
                        .is_some_and(|w| crate::protocols::xdg::is_monitor(&w.app_id))
                {
                    self.request_window_close(id);
                }
                self.core.header_button = Some(HeaderPress::Control(button));
                self.dock_click(output_id, button, hit);
                return;
            }
            self.fade_preview();
            // A panel can map or move under a stationary pointer. Use the current
            // hit (including layer subsurfaces) for both the press and implicit grab.
            let panel = match &scene_hit {
                Some((SceneHitOwner::Window(id), _)) => self
                    .core
                    .windows
                    .get(*id)
                    .is_some_and(|w| crate::protocols::xdg::is_search_panel(&w.app_id)),
                Some((SceneHitOwner::Layer(layer), _)) => {
                    crate::protocols::xdg::is_search_panel(layer.namespace())
                }
                _ => false,
            };
            if !panel && !self.is_session_locked() && self.dismiss_menu() {
                self.core.header_button = Some(HeaderPress::Control(button));
                return;
            }
            if let Some((SceneHitOwner::Resize(id, edge), _)) = scene_hit {
                let binding = self.core.keymap.match_mouse(
                    &self.core.active_submap,
                    modifiers_to_mask(self.core.keyboard.modifier_state()),
                    button,
                    false,
                );
                if button == 0x110 || matches!(binding, Some(BindAction::ResizeWindow)) {
                    self.focus_pressed_owner(output_id, Some(SceneHitOwner::Window(id)));
                    pointer.motion(
                        self,
                        None,
                        &MotionEvent {
                            location: pos,
                            serial,
                            time,
                        },
                    );
                    pointer.button(
                        self,
                        &ButtonEvent {
                            button,
                            state: btn_state,
                            serial,
                            time,
                        },
                    );
                    pointer.frame(self);
                    let start = GrabStartData {
                        focus: None,
                        button,
                        location: pos,
                    };
                    if matches!(binding, Some(BindAction::MoveWindow)) {
                        self.set_resize_cursor(None);
                        self.start_pointer_move_grab(id, start, serial);
                    } else {
                        self.start_pointer_resize_grab(id, start, Some(edge), serial);
                    }
                    return;
                }
            }
            if let Some((SceneHitOwner::Header(id, action), _)) = scene_hit {
                const BTN_LEFT: u32 = 0x110;
                self.core.header_button = Some(HeaderPress::Control(button));
                if button != BTN_LEFT {
                    return;
                }
                self.focus_pressed_owner(output_id, Some(SceneHitOwner::Window(id)));
                if action == HeaderAction::Drag {
                    let click = crate::state::HeaderClick {
                        window: id,
                        pos,
                        time_ms: time.millis(),
                    };
                    if click.follows(previous_click) {
                        self.activate_header_button(id, HeaderAction::ToggleMaximize);
                        return;
                    }
                    self.core.last_header_click = Some(click);
                    // Wait for real movement so click jitter cannot alter the saved rect.
                    self.core.header_button = Some(HeaderPress::PendingDrag(id, serial));
                    pointer.motion(
                        self,
                        None,
                        &MotionEvent {
                            location: pos,
                            serial,
                            time,
                        },
                    );
                    pointer.button(
                        self,
                        &ButtonEvent {
                            button,
                            state: btn_state,
                            serial,
                            time,
                        },
                    );
                    pointer.frame(self);
                } else {
                    self.activate_header_button(id, action);
                }
                return;
            }
            if let Some((SceneHitOwner::Window(win_id), Some((target, surf_loc)))) = &scene_hit {
                let win_id = *win_id;
                // Check `[[bindm]]` (`Super + LeftClick` move, `Super + RightClick` resize) first so
                // compositor grabs intercept the press cleanly without leaking clicks to the client!
                let mods_mask = modifiers_to_mask(self.core.keyboard.modifier_state());
                if let Some(mouse_action) = self.core.keymap.match_mouse(
                    &self.core.active_submap,
                    mods_mask,
                    button,
                    self.is_session_locked(),
                ) {
                    let start_data = GrabStartData {
                        focus: Some((target.clone(), *surf_loc)),
                        button,
                        location: pos,
                    };
                    pointer.button(
                        self,
                        &ButtonEvent {
                            button,
                            state: btn_state,
                            serial,
                            time,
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
            }
            if let Some((owner, Some(focus))) = &scene_hit
                && (panel || matches!(owner, SceneHitOwner::Layer(_)))
            {
                pointer.motion(
                    self,
                    Some(focus.clone()),
                    &MotionEvent {
                        location: pos,
                        serial,
                        time,
                    },
                );
            }
            self.focus_pressed_owner(output_id, scene_hit.map(|(owner, _)| owner));
        }

        pointer.button(
            self,
            &ButtonEvent {
                button,
                state: btn_state,
                serial,
                time,
            },
        );
        pointer.frame(self);
        // Leave time for a second Waybar trigger to toggle the same panel.
        // An unrelated bar click must still dismiss it, even without a focus change.
        if btn_state == ButtonState::Released
            && let Some(id) = self.core.focused_window
            && self
                .core
                .windows
                .get(id)
                .is_some_and(|w| crate::protocols::xdg::is_monitor(&w.app_id))
            && matches!(self.hit_test_decorated_scene(output_id, pointer.current_location()),
                Some((SceneHitOwner::Layer(layer), _)) if panel_namespace(layer.namespace()) == "waybar")
        {
            use calloop::timer::{TimeoutAction, Timer};
            let _ = self.core.loop_handle.insert_source(
                Timer::from_duration(std::time::Duration::from_millis(300)),
                move |_, (), state| {
                    if state.core.focused_window == Some(id) {
                        state.request_window_close(id);
                    }
                    TimeoutAction::Drop
                },
            );
        }
        if btn_state == ButtonState::Released && resizing {
            self.refresh_pointer_target();
        }
    }

    fn on_pointer_axis<B: InputBackend>(&mut self, evt: B::PointerAxisEvent) {
        let source = evt.source();
        let mut frame = AxisFrame::new(evt.time()).source(source);
        for axis in [Axis::Horizontal, Axis::Vertical] {
            let amount = evt.amount(axis);
            let v120 = evt.amount_v120(axis);
            let (value, units) = scaled_axis_delta(
                &self.core.config.input,
                source,
                amount,
                v120,
                match axis {
                    Axis::Horizontal => &mut self.core.wheel_remainder.0,
                    Axis::Vertical => &mut self.core.wheel_remainder.1,
                },
            );
            if amount.is_some() || v120.is_some() {
                tracing::debug!(target: "sooprwm::scroll", ?source, ?axis, ?amount, ?v120, value, ?units, direction = ?evt.relative_direction(axis), "pointer axis");
            }
            if value != 0.0 {
                frame = frame
                    .relative_direction(axis, evt.relative_direction(axis))
                    .value(axis, value);
                if let Some(units) = units {
                    frame = frame.v120(axis, units);
                }
            } else if matches!(source, AxisSource::Finger | AxisSource::Continuous)
                && amount == Some(0.0)
            {
                frame = frame.stop(axis);
            }
        }

        if frame.axis == (0., 0.) && frame.stop == (false, false) {
            return;
        }
        let pointer = self.core.pointer.clone();
        let pos = pointer.current_location();
        if !self.is_session_locked()
            && !pointer.is_grabbed()
            && !self.core.keyboard.is_grabbed()
            && let Some(output) = self.core.dock.output
            && self.core.dock.preview.contains((pos.x, pos.y))
        {
            let (dx, dy) = frame.axis;
            if self
                .core
                .dock
                .preview
                .scroll(if dx.abs() > dy.abs() { dx } else { dy })
            {
                self.schedule_output_redraw(output);
            }
            return;
        }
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
        let (owner, focus) = self.hit_test_decorated_scene(output_id, pos)?;
        let (target, loc) = focus?;
        Some((owner, target, loc))
    }

    fn hit_test_decorated_scene(
        &self,
        output_id: OutputId,
        pos: Point<f64, Logical>,
    ) -> Option<SceneHit> {
        // M5b Fail-Closed `ext-session-lock-v1` Input Isolation (`02_WM_SPEC.md` §3.2 #1):
        // Only the active `LockSurface` on `output_id` may receive pointer/touch/tablet focus!
        if self.is_session_locked() {
            let out_rt = self.core.outputs.get(output_id)?;
            let lock_surf = out_rt.lock_surface.as_ref()?;
            if !lock_surf.alive()
                || !self
                    .core
                    .session_lock
                    .matches_lock(lock_surf.ext_session_lock())
                || !crate::protocols::session::surface_has_committed_buffer(lock_surf.wl_surface())
            {
                return None;
            }
            let out_loc = out_rt.output.current_location();
            let popups: Vec<_> = PopupManager::popups_for_surface(lock_surf.wl_surface()).collect();
            for (popup, popup_rel_loc) in popups.into_iter().rev() {
                if !popup.alive() {
                    continue;
                }
                let pgeo = popup.geometry();
                let popup_origin = Point::<i32, Logical>::from((
                    out_loc.x + popup_rel_loc.x - pgeo.loc.x,
                    out_loc.y + popup_rel_loc.y - pgeo.loc.y,
                ));
                if let Some((surf, surf_loc)) = under_from_surface_tree(
                    popup.wl_surface(),
                    pos,
                    popup_origin,
                    WindowSurfaceType::ALL,
                ) {
                    return Some((
                        SceneHitOwner::Lock,
                        Some((PointerFocusTarget(surf), surf_loc.to_f64())),
                    ));
                }
            }
            let (surf, surf_loc) = under_from_surface_tree(
                lock_surf.wl_surface(),
                pos,
                out_loc,
                WindowSurfaceType::ALL,
            )?;
            return Some((
                SceneHitOwner::Lock,
                Some((PointerFocusTarget(surf), surf_loc.to_f64())),
            ));
        }

        let mut visible = self.core.layout.visible_windows_for_output(output_id);
        let tiers =
            crate::workspace::prepare_scene(&self.core.layout, &self.core.windows, &mut visible);
        let has_fullscreen = tiers.workspace.iter().any(|w| {
            !w.is_in_special_workspace && matches!(w.placement, WindowPlacement::Fullscreen { .. })
        });

        let output_opt = self.core.outputs.get(output_id).map(|rt| rt.output.clone());

        let output_right = self
            .core
            .layout
            .monitors
            .get(&output_id)
            .map_or(f64::INFINITY, |mon| {
                mon.logical_rect.x + mon.logical_rect.width
            });
        if !tiers.overlays.is_empty() {
            return self
                .hit_test_window_group(tiers.overlays, true, pos, output_right)
                .or_else(|| self.hit_test_window_group(tiers.overlays, false, pos, output_right));
        }

        // 1. `Layer::Overlay` (always frontmost client layer).
        if let Some(ref output) = output_opt
            && let Some(hit) = hit_test_wlr_layer_level(output, WlrLayer::Overlay, false, pos)
        {
            return Some(hit);
        }

        if !self.core.pointer.is_grabbed()
            && !self.core.keyboard.is_grabbed()
            && let Some(hit) = self.core.dock.hit(output_id, pos.x, pos.y)
        {
            return Some((SceneHitOwner::Dock(hit), None));
        }

        // 2. `Layer::Top` (Waybar is hidden behind fullscreen windows unless a `Top` surface holds `Exclusive`).
        if let Some(ref output) = output_opt
            && let Some(hit) = hit_test_wlr_layer_level(output, WlrLayer::Top, has_fullscreen, pos)
        {
            return Some(hit);
        }

        for tier in [tiers.popups, tiers.workspace] {
            for special in [true, false] {
                if let Some(hit) = self.hit_test_window_group(tier, special, pos, output_right) {
                    return Some(hit);
                }
            }
        }

        // 5. `Layer::Bottom` & `Layer::Background` (occluded when a regular window is fullscreen).
        if !has_fullscreen && let Some(ref output) = output_opt {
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
        output_right: f64,
    ) -> Option<SceneHit> {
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
                    item.render_rect.y.round() as i32
                        + win.header_height(item.placement)
                        + popup_rel_loc.y
                        - popup_geo.loc.y,
                ));
                if let Some((surf, surf_loc)) = under_from_surface_tree(
                    popup.wl_surface(),
                    pos,
                    popup_origin,
                    WindowSurfaceType::ALL,
                ) {
                    return Some((
                        SceneHitOwner::Window(item.window),
                        Some((PointerFocusTarget(surf), surf_loc.to_f64())),
                    ));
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
            let header = win.header_height(item.placement);
            let header_action = header_hit(
                crate::state::visible_header(item.render_rect, output_right),
                header,
                pos,
            );
            // Give SSD buttons and popups priority over the invisible border.
            if item.placement == WindowPlacement::Floating
                && win.tier == soopr_config::schema::WindowTier::Workspace
                && matches!(header_action, None | Some(HeaderAction::Drag))
                && let Some(edge) = resize::edge_at(
                    item.render_rect,
                    (pos.x, pos.y),
                    self.core.config.floating.edge_resize_zone_px,
                )
            {
                return Some((SceneHitOwner::Resize(item.window, edge), None));
            }
            if let Some(action) = header_action {
                return Some((SceneHitOwner::Header(item.window, action), None));
            }
            let win_geo_loc = window_geometry_offset(wl_surface);
            let surf_origin = Point::<i32, Logical>::from((
                item.render_rect.x.round() as i32 - win_geo_loc.x,
                item.render_rect.y.round() as i32 + header - win_geo_loc.y,
            ));
            if let Some((surf, surf_loc)) =
                under_from_surface_tree(wl_surface, pos, surf_origin, WindowSurfaceType::ALL)
            {
                return Some((
                    SceneHitOwner::Window(item.window),
                    Some((PointerFocusTarget(surf), surf_loc.to_f64())),
                ));
            }
        }

        None
    }
}

fn clears_toplevel_focus(layer: Option<(WlrLayer, KeyboardInteractivity)>) -> bool {
    matches!(
        layer,
        None | Some((
            WlrLayer::Background | WlrLayer::Bottom,
            KeyboardInteractivity::OnDemand
        )) | Some((_, KeyboardInteractivity::None))
    )
}

fn header_hit(rect: LogicalRect, height: i32, pos: Point<f64, Logical>) -> Option<HeaderAction> {
    let x = pos.x - rect.x;
    let y = pos.y - rect.y;
    if x < 0. || x >= rect.width || y < 0. || y >= f64::from(height) {
        return None;
    }
    let radius = crate::state::header_button_radius(rect.width);
    for (action, cx) in header_buttons(rect.width) {
        if (x - cx).hypot(y - f64::from(height) / 2.) <= radius {
            return Some(action);
        }
    }
    Some(HeaderAction::Drag)
}

// Server decorations participate in stacking but never forward events to a wl_surface.
type SceneHit = (
    SceneHitOwner,
    Option<(PointerFocusTarget, Point<f64, Logical>)>,
);

enum SceneHitOwner {
    Dock(crate::shell::dock::Hit),
    Resize(WindowId, ResizeEdge),
    Header(WindowId, HeaderAction),
    Window(WindowId),
    Layer(DesktopLayerSurface),
    Lock,
}

fn hit_test_wlr_layer_level(
    output: &smithay::output::Output,
    level: WlrLayer,
    only_exclusive: bool,
    pos: Point<f64, Logical>,
) -> Option<SceneHit> {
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

    for (layer, mut local_loc) in candidates {
        if layer.namespace() == "swaync-control-center" {
            let bar = {
                let map = layer_map_for_output(output);
                map.layers()
                    .find(|l| panel_namespace(l.namespace()) == "waybar")
                    .cloned()
            };
            if let Some(bar) = bar {
                let rect = crate::protocols::layer::main_layer_surface_logical_rect(output, &bar);
                if rect.height > rect.width {
                    local_loc.x = (rect.x + rect.width) as i32 - output.current_location().x;
                }
            }
        }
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
                Some((PointerFocusTarget(surf), global_surf_origin)),
            ));
        }
    }

    None
}

impl VirtualKeyboardHandler for State {
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
        let keyboard = self.core.keyboard.clone();
        match event {
            InputEvent::DeviceAdded { device }
            | InputEvent::Special(VirtualKeyboardSpecialEvent::KeymapChanged { device }) => {
                if let Some(keymap) = device.keymap()
                    && let Err(err) = keyboard.set_keymap_from_keymap_file(self, keymap)
                {
                    tracing::warn!(error = ?err, "Failed to apply zwp_virtual_keyboard_v1 keymap");
                }
            }
            InputEvent::Keyboard { event } => {
                self.notify_user_input_activity();
                let device = event.device();
                let grab_client = self.core.seat.input_method().keyboard_grab_client();
                if grab_client.is_some() && grab_client == device.client() {
                    // Forward IME virtual keyboard bypass directly to focused surface to avoid infinite grab loop.
                    keyboard.input_forward_bypassing_grab(
                        self,
                        event.key_code(),
                        event.state(),
                        SERIAL_COUNTER.next_serial(),
                        Event::time(&event),
                        true,
                    );
                } else {
                    self.on_keyboard_key_internal::<VirtualKeyboardBackend>(event, false);
                }
            }
            InputEvent::DeviceRemoved { device } => {
                self.on_device_removed::<VirtualKeyboardBackend>(device)
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            }) => {
                keyboard.with_xkb_state(self, |mut context| {
                    context.set_modifier_mask(mods_depressed, mods_latched, mods_locked, group);
                });
            }
            _ => {}
        }
    }
}

impl VirtualPointerHandler for State {
    fn process_virtual_pointer_event(&mut self, event: InputEvent<VirtualPointerBackend>) {
        match event {
            InputEvent::PointerMotionAbsolute { event } => {
                self.notify_user_input_activity();
                let requested_output_id = event.device().output().and_then(|target_out| {
                    self.core
                        .outputs
                        .iter()
                        .find_map(|(id, rt)| (rt.output == target_out).then_some(id))
                });
                if let Some(output_id) =
                    requested_output_id.or_else(|| self.preferred_absolute_input_output())
                {
                    self.on_pointer_motion_absolute::<VirtualPointerBackend>(output_id, event);
                }
            }
            other => self.process_input_event(other),
        }
    }
}

/// Resolves `$HOME` when set to a non-empty existing directory.
#[must_use]
pub(crate) fn user_home_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir())
}

#[cfg(test)]
mod tests {
    #[test]
    fn shortcut_sources_disconnect_and_layout_modifiers() -> Result<(), String> {
        use super::{InputTime, KeyState, KeyboardSource, Keycode, Keysym, ModifiersState, State};
        let (_, _, mut state) = State::new_headless_for_test()?;
        let key = Keycode::new(55);
        let first = KeyboardSource::new_auxiliary();
        let second = KeyboardSource::new_auxiliary();
        for source in [first, second] {
            for code in [Keycode::new(37), key, key] {
                state.handle_source_key(source, code, KeyState::Pressed, InputTime::now(), true);
            }
        }
        state.release_keyboard_source(first);
        assert_eq!(state.core.shortcut_keys, [key]);
        assert!(state.core.keyboard.modifier_state().ctrl);
        state.release_keyboard_source(second);
        assert!(state.core.keyboard.pressed_keys().is_empty());
        assert!(state.core.shortcut_keys.is_empty());
        assert!(!state.core.keyboard.modifier_state().ctrl);
        state.handle_source_key(
            KeyboardSource::new_auxiliary(),
            key,
            KeyState::Pressed,
            InputTime::now(),
            true,
        );
        assert!(state.core.keyboard.pressed_keys().contains(&key));
        for mods in [
            ModifiersState {
                shift: true,
                ..Default::default()
            },
            ModifiersState {
                alt: true,
                iso_level3_shift: true,
                ..Default::default()
            },
            ModifiersState {
                iso_level5_shift: true,
                ..Default::default()
            },
        ] {
            state.begin_client_key(key, &mods, Keysym::a);
            assert!(state.core.shortcut_keys.is_empty());
        }
        Ok(())
    }

    #[test]
    fn brightness_repeat_cancels_on_other_press_and_seat_reset()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{InputTime, KeyState, Keycode, State};
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let config = include_str!("../../../../defaults/soopr.toml")
            .replace("\"brightnessctl\"", "\"/dev/null/brightnessctl\"");
        state.core.keymap = soopr_config::schema::parse_and_validate_str(
            &config,
            std::path::Path::new("soopr.toml"),
        )?
        .keymap;
        for code in [224, 225] {
            state.handle_key(
                Keycode::new(code + 8),
                KeyState::Pressed,
                InputTime::now(),
                false,
            );
            assert!(state.core.media_repeat.is_some());
            if code == 224 {
                state.handle_key(Keycode::new(38), KeyState::Pressed, InputTime::now(), false);
                assert!(state.core.media_repeat.is_none());
            }
            // Both session lock and VT pause release the seat via this path.
            state.release_all_pressed_keys();
            assert!(state.core.media_repeat.is_none());
        }
        Ok(())
    }

    #[test]
    fn screenshot_keys_toggle_once_per_press() -> Result<(), soopr_config::schema::ConfigError> {
        use soopr_config::{BindAction, KeyLookupQuery, ModifiersMask};
        let cfg =
            soopr_config::schema::parse_and_validate_str("", std::path::Path::new("soopr.toml"))?;
        for (sym, mode) in [
            (xkb::KEY_s, "region"),
            (xkb::KEY_Print, "full"),
            (xkb::KEY_Sys_Req, "full"),
            (0x1008127a, "full"),
        ] {
            let mut query = KeyLookupQuery {
                submap: "default",
                mods: ModifiersMask {
                    logo: mode == "region",
                    shift: mode == "region",
                    ..Default::default()
                },
                modified_keysym: sym,
                raw_keysym: sym,
                raw_keycode: 0,
                on_release: false,
                is_repeat: false,
                session_locked: false,
            };
            assert_eq!(
                super::press_binding(&cfg.keymap, query),
                Some(Some(BindAction::Spawn(vec![
                    "soopr-screenshot".into(),
                    mode.into()
                ])))
            );
            if sym == xkb::KEY_Print {
                query.mods.shift = true;
                assert_eq!(
                    super::press_binding(&cfg.keymap, query),
                    Some(Some(BindAction::Spawn(vec![
                        "soopr-record".into(),
                        "toggle".into()
                    ])))
                );
            }
            query.is_repeat = true;
            assert_eq!(super::press_binding(&cfg.keymap, query), Some(None));
        }
        Ok(())
    }

    #[test]
    fn seat_numlock_toggle_leds_and_login_keypad() -> Result<(), String> {
        use super::{FilterResult, InputTime, KeyState, Keycode, LedState, SERIAL_COUNTER, State};
        use smithay::reexports::input::Led;
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let keyboard = state.core.keyboard.clone();
        let tap = |state: &mut State, code: u32| {
            let mut sym = Keysym::NoSymbol;
            for edge in [KeyState::Pressed, KeyState::Released] {
                keyboard.input(
                    state,
                    Keycode::new(code + 8),
                    edge,
                    SERIAL_COUNTER.next_serial(),
                    InputTime::now(),
                    |_, mods, key| {
                        if edge == KeyState::Pressed {
                            sym = key.modified_sym();
                            assert!(super::greeter_key(true, mods, sym, sym).is_none());
                        }
                        FilterResult::Forward::<()>
                    },
                );
            }
            sym
        };
        std::sync::Arc::make_mut(&mut state.core.config)
            .input
            .numlock_by_default = false;
        state.initialize_numlock();
        assert!(!keyboard.modifier_state().num_lock);
        std::sync::Arc::make_mut(&mut state.core.config)
            .input
            .numlock_by_default = true;
        state.initialize_numlock();
        for (n, code) in [82, 79, 80, 81, 75, 76, 77, 71, 72, 73]
            .into_iter()
            .enumerate()
        {
            assert_eq!(tap(&mut state, code).raw(), xkb::KEY_KP_0 + n as u32);
        }
        assert_eq!(tap(&mut state, 96), Keysym::KP_Enter);
        for on in [false, true, false] {
            assert_eq!(tap(&mut state, 69), Keysym::Num_Lock);
            assert_eq!(keyboard.modifier_state().num_lock, on);
            assert_eq!(keyboard.modifier_state().serialized.locked & 16 != 0, on);
            assert_eq!(Led::from(keyboard.led_state()).contains(Led::NUMLOCK), on);
            assert_eq!(
                tap(&mut state, 79),
                if on { Keysym::KP_1 } else { Keysym::KP_End }
            );
        }
        tap(&mut state, 58);
        state.initialize_numlock();
        assert_eq!(
            Led::from(keyboard.led_state()),
            Led::CAPSLOCK | Led::NUMLOCK
        );
        assert_eq!(
            Led::from(LedState {
                scroll: Some(true),
                ..Default::default()
            }),
            Led::SCROLLLOCK
        );
        Ok(())
    }

    #[test]
    fn only_floating_ssd_intercepts_header_and_all_controls() {
        use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
        use super::{header_hit, HeaderAction, WindowPlacement};
        use crate::state::header_height;

        let rect = soopr_core::geometry::LogicalRect::new(100., 200., 400., 300.);
        let height = header_height(Some(Mode::ServerSide), WindowPlacement::Floating);
        assert_eq!(height, 28);
        for (x, action) in [
            (112., HeaderAction::Drag),
            (434., HeaderAction::Minimize),
            (459., HeaderAction::ToggleMaximize),
            (484., HeaderAction::Close),
        ] {
            let pos = (x, 214.).into();
            assert_eq!(header_hit(rect, height, pos), Some(action));
            for decoration in [None, Some(Mode::ClientSide)] {
                assert_eq!(
                    header_hit(
                        rect,
                        header_height(decoration, WindowPlacement::Floating),
                        pos
                    ),
                    None
                );
            }
        }
        for scale in [1.0_f64, 1.2, 1.25, 1.5] {
            for (action, cx) in super::header_buttons(rect.width) {
                let x = rect.x + cx;
                let physical = |v: f64| (v * scale).round() / scale;
                assert_eq!(
                    header_hit(rect, height, (physical(x), physical(214.)).into()),
                    Some(action)
                );
                assert_eq!(
                    header_hit(rect, height, (x + 9.5, 214.).into()),
                    Some(action)
                );
                assert_eq!(
                    header_hit(rect, height, (x + 9.51, 214.).into()),
                    Some(HeaderAction::Drag)
                );
            }
        }
        let clipped = crate::state::visible_header(rect, 440.);
        for (x, action) in [
            (374., HeaderAction::Minimize),
            (399., HeaderAction::ToggleMaximize),
            (424., HeaderAction::Close),
        ] {
            assert_eq!(header_hit(clipped, height, (x, 214.).into()), Some(action));
        }
        assert_eq!(header_hit(rect, height, (484., 228.).into()), None);
        assert_eq!(header_hit(rect, height, (99., 214.).into()), None);
        for placement in [
            WindowPlacement::Tiled,
            WindowPlacement::Fullscreen { was_floating: true },
        ] {
            assert_eq!(header_height(Some(Mode::ServerSide), placement), 0);
        }
    }

    #[test]
    fn desktop_press_releases_toplevel_focus() {
        use super::{KeyboardInteractivity as Key, WlrLayer as Layer, clears_toplevel_focus};
        assert!(clears_toplevel_focus(None));
        assert!(clears_toplevel_focus(Some((Layer::Background, Key::None))));
        assert!(!clears_toplevel_focus(Some((
            Layer::Overlay,
            Key::Exclusive
        ))));
        assert!(!clears_toplevel_focus(Some((Layer::Top, Key::OnDemand))));
    }

    use std::{os::unix::process::ExitStatusExt, process::Command, time::Duration};

    use slotmap::SlotMap;
    use smithay::{
        input::keyboard::{Keysym, ModifiersState, keysyms as xkb},
        reexports::rustix::process::{Signal as RustixSignal, kill_process},
        utils::Point,
    };
    use soopr_core::{geometry::LogicalRect, id::OutputId};

    use super::{clamp_point_to_monitors, extract_vt_switch_target};

    #[test]
    fn fine_wheel_preserves_distance_across_reversals() {
        let input = soopr_config::InputConfig {
            scroll_factor: 0.25,
            ..Default::default()
        };
        let mut remainder = 0.;
        for sign in [1., -1., 1.] {
            let mut total = 0.;
            for _ in 0..120 {
                let (value, units) = super::scaled_axis_delta(
                    &input,
                    super::AxisSource::Wheel,
                    Some(sign),
                    Some(sign),
                    &mut remainder,
                );
                assert!(value * sign >= 0.);
                assert_eq!(value * 8., f64::from(units.unwrap_or_default()));
                total += value;
            }
            assert_eq!(total, sign * 3.75);
        }
    }

    #[test]
    fn wheel_axis_uses_one_delta_per_detent() {
        use super::{AxisSource, axis_delta, scaled_axis_delta};
        let input = soopr_config::InputConfig {
            scroll_factor: 0.5,
            scroll_factor_touchpad: 2.,
            ..Default::default()
        };
        assert_eq!(
            scaled_axis_delta(&input, AxisSource::Wheel, None, Some(-120.), &mut 0.),
            (-7.5, Some(-60))
        );
        assert_eq!(
            scaled_axis_delta(&input, AxisSource::Finger, Some(4.), None, &mut 0.),
            (6., None)
        );
        assert_eq!(
            axis_delta(AxisSource::Finger, Some(0.), Some(120.)),
            (0., None)
        );
        assert_eq!(
            axis_delta(AxisSource::Wheel, Some(-120.), None),
            (-15., None)
        );
        assert_eq!(
            axis_delta(AxisSource::Wheel, Some(120.0), Some(120.0)),
            (15.0, Some(120))
        );
        assert_eq!(
            axis_delta(AxisSource::Wheel, None, Some(-30.0)),
            (-3.75, Some(-30))
        );
        assert_eq!(
            axis_delta(AxisSource::Finger, Some(2.5), Some(120.0)),
            (1.875, None)
        );
        assert_eq!(
            axis_delta(AxisSource::Continuous, Some(4.0), None),
            (3.0, None)
        );
    }

    #[test]
    fn login_never_dispatches_desktop_keys() {
        for mods in [
            ModifiersState::default(),
            ModifiersState {
                logo: true,
                ..Default::default()
            },
        ] {
            for key in [
                xkb::KEY_Return,
                xkb::KEY_space,
                xkb::KEY_d,
                xkb::KEY_e,
                xkb::KEY_1,
                xkb::KEY_Print,
                xkb::KEY_XF86PowerOff,
            ] {
                assert!(
                    super::greeter_key(true, &mods, Keysym::new(key), Keysym::new(key)).is_none()
                );
            }
        }
    }

    #[test]
    fn login_preserves_hardware_and_emergency_vt_priority() {
        let mods = ModifiersState {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        for key in xkb::KEY_F1..=xkb::KEY_F12 {
            let sym = Keysym::new(key);
            assert!(matches!(super::greeter_key(true, &mods, sym, sym),
                Some(super::InterceptedKeyAction::VtSwitch(n)) if n as u32 == key - xkb::KEY_F1 + 1));
            assert!(super::greeter_key(false, &mods, sym, sym).is_none());
        }
        for key in [
            xkb::KEY_XF86MonBrightnessUp,
            xkb::KEY_XF86AudioLowerVolume,
            xkb::KEY_XF86AudioMute,
        ] {
            let sym = Keysym::new(key);
            assert!(matches!(
                super::greeter_key(true, &ModifiersState::default(), sym, sym),
                Some(super::InterceptedKeyAction::Hardware(_))
            ));
        }
    }

    #[test]
    fn vt_switch_extraction_handles_xf86_and_ctrl_alt_fn() {
        let plain = ModifiersState::default();
        assert_eq!(
            extract_vt_switch_target(&plain, Keysym::new(xkb::KEY_XF86Switch_VT_3), Keysym::F3),
            Some(3)
        );
        assert_eq!(
            extract_vt_switch_target(&plain, Keysym::new(xkb::KEY_XF86Switch_VT_12), Keysym::F12),
            Some(12)
        );

        let ctrl_alt = ModifiersState {
            ctrl: true,
            alt: true,
            ..ModifiersState::default()
        };
        assert_eq!(
            extract_vt_switch_target(&ctrl_alt, Keysym::F1, Keysym::F1),
            Some(1)
        );
        assert_eq!(
            extract_vt_switch_target(&ctrl_alt, Keysym::F7, Keysym::F7),
            Some(7)
        );

        // Super+Ctrl+Alt+F3 or Alt+F4 must NOT trigger VT switch.
        let with_logo = ModifiersState {
            ctrl: true,
            alt: true,
            logo: true,
            ..ModifiersState::default()
        };
        assert_eq!(
            extract_vt_switch_target(&with_logo, Keysym::F3, Keysym::F3),
            None
        );
        let alt_only = ModifiersState {
            alt: true,
            ..ModifiersState::default()
        };
        assert_eq!(
            extract_vt_switch_target(&alt_only, Keysym::F4, Keysym::F4),
            None
        );
    }

    #[test]
    fn clamp_point_to_monitors_handles_zero_and_multi_monitor_layouts() {
        assert_eq!(
            clamp_point_to_monitors(&[], Point::from((50.0, 50.0))),
            None
        );

        let mut sm: SlotMap<OutputId, ()> = SlotMap::with_key();
        let left = sm.insert(());
        let right = sm.insert(());
        let monitors = [
            (left, LogicalRect::new(0.0, 0.0, 1920.0, 1080.0)),
            (right, LogicalRect::new(1920.0, 0.0, 2560.0, 1440.0)),
        ];

        assert_eq!(
            clamp_point_to_monitors(&monitors, Point::from((1925.0, 500.0))),
            Some((right, Point::from((1925.0, 500.0))))
        );
        let (clamped_id, clamped_pt) =
            clamp_point_to_monitors(&monitors, Point::from((-40.0, -20.0)))
                .unwrap_or((right, Point::default()));
        assert_eq!(clamped_id, left);
        assert_eq!(clamped_pt, Point::from((0.0, 0.0)));
    }

    #[test]
    fn reset_child_signal_mask_unblocks_sigterm_inherited_from_parent() -> Result<(), String> {
        // Spawn a dedicated OS thread so blocking SIGTERM does not perturb sibling test threads.
        std::thread::spawn(|| -> Result<(), String> {
            // SAFETY: Valid `sigset_t` initialized via `sigemptyset`/`sigaddset` and applied only
            // to this ephemeral test thread via `pthread_sigmask`.
            unsafe {
                let mut mask: libc::sigset_t = std::mem::zeroed();
                if libc::sigemptyset(&mut mask) != 0 {
                    return Err(String::from("sigemptyset failed"));
                }
                if libc::sigaddset(&mut mask, libc::SIGTERM) != 0 {
                    return Err(String::from("sigaddset(SIGTERM) failed"));
                }
                if libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) != 0 {
                    return Err(String::from("pthread_sigmask(SIG_BLOCK) failed"));
                }
            }

            let mut cmd = Command::new("sleep");
            cmd.arg("30");
            crate::xwayland::reset_child_signal_mask(&mut cmd);

            let mut child = cmd
                .spawn()
                .map_err(|e| format!("failed to spawn `sleep 30`: {e}"))?;
            // Give the child a brief window to pass `execve("sleep")` with the reset signal mask.
            std::thread::sleep(Duration::from_millis(25));

            let raw_pid = i32::try_from(child.id()).map_err(|e| e.to_string())?;
            let Some(pid) = smithay::reexports::rustix::process::Pid::from_raw(raw_pid) else {
                let _ = child.kill();
                let _ = child.wait();
                return Err(String::from("invalid child PID"));
            };

            if let Err(err) = kill_process(pid, RustixSignal::TERM) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("kill_process(SIGTERM) failed: {err}"));
            }

            let status = child
                .wait()
                .map_err(|e| format!("failed waiting on child: {e}"))?;
            assert_eq!(
                status.signal(),
                Some(libc::SIGTERM),
                "child with reset_child_signal_mask must terminate immediately on SIGTERM"
            );
            Ok(())
        })
        .join()
        .map_err(|_| String::from("worker thread panicked"))?
    }

    #[test]
    fn spawned_commands_default_working_directory_to_home() -> Result<(), Box<dyn std::error::Error>>
    {
        use super::{SERIAL_COUNTER, user_home_dir};
        use crate::State;

        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let home = user_home_dir().ok_or("HOME must be set to an existing directory")?;
        let canonical_home = std::fs::canonicalize(&home)?;

        let mut cmd = Command::new("sh");
        state.apply_session_env(&mut cmd);
        assert_eq!(cmd.get_current_dir(), Some(home.as_path()));

        let out_file = std::env::temp_dir().join(format!(
            "soopr-spawn-cwd-{}-{}.txt",
            std::process::id(),
            u32::from(SERIAL_COUNTER.next_serial())
        ));
        let script = format!("pwd -P > '{}'", out_file.display());
        assert!(state.try_spawn_command(&["sh".into(), "-c".into(), script], false));

        for _ in 0..40 {
            state.core.reap_children();
            if state.core.spawned_children.is_empty() && out_file.is_file() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        let recorded = std::fs::read_to_string(&out_file)?;
        let _ = std::fs::remove_file(&out_file);
        assert_eq!(
            std::path::Path::new(recorded.trim()),
            canonical_home.as_path()
        );
        Ok(())
    }
}
