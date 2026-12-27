//! M3b seat extensions: pointer constraints (lock/confine), relative pointer deltas, pointer warp,
//! keyboard-shortcuts-inhibit (focus-gated, with a compositor escape hatch), text-input-v3 and
//! input-method-v2 popup tracking.

use std::borrow::Cow;

use smithay::{
    backend::input::InputTime,
    desktop::{PopupKind, PopupManager, utils::bbox_from_surface_tree},
    input::{
        keyboard::{Keysym, ModifiersState},
        pointer::{MotionEvent, PointerHandle, RelativeMotionEvent},
    },
    reexports::wayland_server::{
        Resource,
        protocol::{wl_pointer::WlPointer, wl_surface::WlSurface},
    },
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size},
    wayland::{
        compositor::RegionAttributes,
        input_method::{InputMethodHandler, PopupSurface},
        keyboard_shortcuts_inhibit::{
            KeyboardShortcutsInhibitHandler, KeyboardShortcutsInhibitState,
            KeyboardShortcutsInhibitor, KeyboardShortcutsInhibitorSeat,
        },
        pointer_constraints::{
            ConstraintRemove, PointerConstraint, PointerConstraintsHandler, with_pointer_constraint,
        },
        pointer_warp::PointerWarpHandler,
        seat::WaylandFocus,
        text_input::TextInputActivation,
    },
};
use soopr_core::id::OutputId;

use crate::{render::window_geometry_offset, state::State};

/// Compositor escape hatch: `Super+Shift+Escape` always reaches the compositor, releasing any
/// active pointer lock/confinement and keyboard-shortcuts inhibitor on the focused client.
#[must_use]
pub fn is_input_grab_escape_hatch(mods: &ModifiersState, sym: Keysym) -> bool {
    super::modifiers_to_mask(*mods) == soopr_config::keybind::GRAB_ESCAPE_MODS
        && sym == Keysym::Escape
}

/// Resolves a motion that is blocked/clamped by a pointer constraint.
///
/// `contains` tells whether a compositor-space point lies inside the allowed region.
/// Tries the full move first, then slides along each axis, then stays put.
pub fn confine_motion(
    current: Point<f64, Logical>,
    target: Point<f64, Logical>,
    contains: &dyn Fn(Point<f64, Logical>) -> bool,
) -> Point<f64, Logical> {
    if contains(target) {
        return target;
    }
    let slide_x = Point::from((target.x, current.y));
    if contains(slide_x) {
        return slide_x;
    }
    let slide_y = Point::from((current.x, target.y));
    if contains(slide_y) {
        return slide_y;
    }
    current
}

/// Active constraint kind on the pointer-focused surface.
#[derive(Debug, Clone)]
pub enum ActiveConstraint {
    Locked,
    Confined(Option<RegionAttributes>),
}

impl State {
    /// Wayland surface that currently owns keyboard focus, if any.
    pub fn keyboard_focus_surface(&self) -> Option<WlSurface> {
        self.core
            .keyboard
            .current_focus()
            .and_then(|focus| focus.wl_surface().map(Cow::into_owned))
    }

    /// Wayland surface that currently owns pointer focus, if any.
    pub fn pointer_focus_surface(&self) -> Option<WlSurface> {
        self.core
            .pointer
            .current_focus()
            .and_then(|focus| focus.wl_surface().map(Cow::into_owned))
    }

    /// Compositor-space origin of a mapped toplevel's main surface.
    pub fn toplevel_surface_origin(&self, surface: &WlSurface) -> Option<Point<f64, Logical>> {
        let win_id = self.core.surface_to_window.get(&surface.id())?;
        let win = self.core.windows.get(*win_id)?;
        let geo = window_geometry_offset(surface);
        let header = win.header_height(self.core.layout.window_placement(win_id)?);
        Some(Point::from((
            win.render_rect.x.round() - f64::from(geo.x),
            win.render_rect.y.round() + f64::from(header) - f64::from(geo.y),
        )))
    }

    /// Returns the *active* constraint on the pointer-focused surface, if any.
    pub fn active_pointer_constraint(&self) -> Option<ActiveConstraint> {
        let surface = self.pointer_focus_surface()?;
        with_pointer_constraint(&surface, &self.core.pointer, |constraint| {
            let constraint = constraint?;
            if !constraint.is_active() {
                return None;
            }
            match &*constraint {
                PointerConstraint::Locked(_) => Some(ActiveConstraint::Locked),
                PointerConstraint::Confined(confined) => {
                    Some(ActiveConstraint::Confined(confined.region().cloned()))
                }
            }
        })
    }

    /// Activates a pending constraint on the pointer-focused surface when the surface's client
    /// also holds keyboard focus (`kb_surface`) and the pointer lies inside the region.
    ///
    /// Called on `new_constraint`, on pointer focus change and on keyboard focus change.
    pub fn try_activate_pointer_constraint(&mut self, kb_surface: Option<&WlSurface>) {
        let Some(surface) = self.pointer_focus_surface() else {
            return;
        };
        if !kb_surface.is_some_and(|kb| kb.id().same_client_as(&surface.id())) {
            return;
        }
        let pointer = self.core.pointer.clone();
        let pointer_pos = pointer.current_location();
        let origin = self.toplevel_surface_origin(&surface);
        with_pointer_constraint(&surface, &pointer, |constraint| {
            let Some(constraint) = constraint else {
                return;
            };
            if constraint.is_active() {
                return;
            }
            let region = match &*constraint {
                PointerConstraint::Locked(locked) => locked.region(),
                PointerConstraint::Confined(confined) => confined.region(),
            };
            let inside = match (region, origin) {
                (Some(region), Some(origin)) => {
                    region.contains((pointer_pos - origin).to_i32_floor())
                }
                _ => true,
            };
            if inside {
                constraint.activate();
                self.core.shake.cancel();
            }
        });
    }

    /// Deactivates an active constraint when keyboard focus left the constrained client.
    pub fn sync_pointer_constraint_with_keyboard_focus(&mut self, kb_surface: Option<&WlSurface>) {
        let Some(surface) = self.pointer_focus_surface() else {
            return;
        };
        let keeps_focus = kb_surface.is_some_and(|kb| kb.id().same_client_as(&surface.id()));
        if keeps_focus {
            return;
        }
        with_pointer_constraint(&surface, &self.core.pointer, |constraint| {
            if let Some(constraint) = constraint
                && constraint.is_active()
            {
                constraint.deactivate();
            }
        });
    }

    /// Keeps exactly one shortcut inhibitor active: the one belonging to the focused surface.
    pub fn sync_shortcut_inhibitor_with_focus(&mut self, kb_surface: Option<&WlSurface>) {
        if let Some(previous) = self.core.active_shortcut_inhibitor.take() {
            previous.inactivate();
        }
        if let Some(surface) = kb_surface
            && let Some(inhibitor) = self
                .core
                .seat
                .keyboard_shortcuts_inhibitor_for_surface(surface)
        {
            inhibitor.activate();
            self.core.active_shortcut_inhibitor = Some(inhibitor);
        }
    }

    /// `true` when compositor key bindings must be bypassed for the focused client.
    pub fn compositor_shortcuts_inhibited(&self) -> bool {
        self.core.seat.keyboard_shortcuts_inhibited()
    }

    /// `true` while a client holds a pointer constraint or keyboard-shortcuts inhibitor.
    pub fn input_grab_active(&self) -> bool {
        self.compositor_shortcuts_inhibited() || self.active_pointer_constraint().is_some()
    }

    /// Escape hatch: releases keyboard-shortcuts inhibitor and pointer lock/confinement.
    pub fn release_input_grabs(&mut self) {
        if let Some(inhibitor) = self.core.active_shortcut_inhibitor.take() {
            inhibitor.inactivate();
        }
        if let Some(surface) = self.pointer_focus_surface() {
            with_pointer_constraint(&surface, &self.core.pointer, |constraint| {
                if let Some(constraint) = constraint
                    && constraint.is_active()
                {
                    constraint.deactivate();
                }
            });
        }
        tracing::info!(
            "Input grab escape hatch used: released pointer constraint and shortcut inhibitor"
        );
    }

    /// Delivers relative motion (and optionally absolute motion) for a host pointer event.
    ///
    /// Returns the position the logical pointer should take, or `None` when the pointer is locked
    /// (only relative deltas are delivered).
    pub fn constrain_host_motion(
        &mut self,
        output_id: OutputId,
        target: Point<f64, Logical>,
        delta: Point<f64, Logical>,
        time: InputTime,
    ) -> Option<Point<f64, Logical>> {
        self.constrain_pointer_motion(output_id, target, delta, delta, time)
    }

    /// Delivers relative motion with distinct accelerated (`delta`) and unaccelerated
    /// (`delta_unaccel`) vectors (`libinput` hardware mice/touchpads) while enforcing active
    /// `zwp_locked_pointer_v1` / `zwp_confined_pointer_v1` constraints.
    pub fn constrain_pointer_motion(
        &mut self,
        output_id: OutputId,
        target: Point<f64, Logical>,
        delta: Point<f64, Logical>,
        delta_unaccel: Point<f64, Logical>,
        time: InputTime,
    ) -> Option<Point<f64, Logical>> {
        let constraint = self.active_pointer_constraint();
        self.core.clock.sync_live();
        self.core.shake.motion(
            self.core.clock.now(),
            delta.x,
            delta.y,
            self.core.config.input.shake_cursor && !self.core.session_lock.is_locked(),
            constraint.is_some(),
        );
        let Some(constraint) = constraint else {
            return Some(target);
        };
        let pointer = self.core.pointer.clone();
        let current = pointer.current_location();
        match constraint {
            ActiveConstraint::Locked => {
                if delta.x != 0.0
                    || delta.y != 0.0
                    || delta_unaccel.x != 0.0
                    || delta_unaccel.y != 0.0
                {
                    let focus = self
                        .hit_test_scene_on_output(output_id, current)
                        .map(|(_, target, loc)| (target, loc));
                    pointer.relative_motion(
                        self,
                        focus,
                        &RelativeMotionEvent {
                            delta,
                            delta_unaccel,
                            time,
                        },
                    );
                    pointer.frame(self);
                }
                None
            }
            ActiveConstraint::Confined(region) => {
                let surface = self.pointer_focus_surface()?;
                let origin = self
                    .toplevel_surface_origin(&surface)
                    .or_else(|| {
                        self.hit_test_scene_on_output(output_id, current)
                            .map(|(_, _, loc)| loc)
                    })
                    .unwrap_or(current);
                let bbox: Rectangle<i32, Logical> = bbox_from_surface_tree(&surface, (0, 0));
                let contains = |p: Point<f64, Logical>| {
                    let local = (p - origin).to_i32_floor::<i32>();
                    match &region {
                        Some(region) => region.contains(local),
                        None => bbox.contains(local),
                    }
                };
                Some(confine_motion(current, target, &contains))
            }
        }
    }

    /// Moves the logical pointer to `pos` (compositor space) emitting a regular motion event.
    pub fn warp_logical_pointer(&mut self, pos: Point<f64, Logical>) {
        let Some(output_id) = self.core.layout.focused_output else {
            return;
        };
        let under = self
            .hit_test_scene_on_output(output_id, pos)
            .map(|(_, target, loc)| (target, loc));
        let pointer = self.core.pointer.clone();
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pos,
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::now(),
            },
        );
        pointer.frame(self);
        self.core.last_host_pointer_pos = None;
    }
}

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, _surface: &WlSurface, _pointer: &PointerHandle<Self>) {
        let kb_surface = self.keyboard_focus_surface();
        self.try_activate_pointer_constraint(kb_surface.as_ref());
    }

    fn remove_constraint(
        &mut self,
        surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        constraint_remove: ConstraintRemove,
    ) {
        // Always empty the hint *before* handling the removal: warping the pointer below can
        // leave/enter surfaces and re-enter this handler for a one-shot lock (recursion).
        let Some((hint_surface, hint)) = self.core.cursor_position_hint.take() else {
            return;
        };
        if let ConstraintRemove::Destroyed(PointerConstraint::Locked(_)) = constraint_remove
            && hint_surface == *surface
            && let Some(origin) = self.toplevel_surface_origin(&hint_surface)
        {
            self.warp_logical_pointer(origin + hint);
        }
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        let active = with_pointer_constraint(surface, pointer, |constraint| {
            constraint.is_some_and(|c| c.is_active())
        });
        if active {
            self.core.cursor_position_hint = Some((surface.clone(), location));
        }
    }
}

impl PointerWarpHandler for State {
    fn warp_pointer(
        &mut self,
        surface: WlSurface,
        _pointer: WlPointer,
        pos: Point<f64, Logical>,
        serial: Serial,
    ) {
        let pointer = self.core.pointer.clone();
        // Reject unless the surface has pointer focus, the serial is not from the future and the
        // pointer is not locked.
        if self.pointer_focus_surface().as_ref() != Some(&surface) {
            return;
        }
        if !pointer
            .last_enter()
            .is_some_and(|last| last.is_no_older_than(&serial))
        {
            return;
        }
        if matches!(
            self.active_pointer_constraint(),
            Some(ActiveConstraint::Locked)
        ) {
            return;
        }
        // Reject positions outside the surface.
        let bbox: Rectangle<i32, Logical> = bbox_from_surface_tree(&surface, (0, 0));
        if !bbox.contains(pos.to_i32_floor::<i32>()) {
            return;
        }
        let origin = self
            .toplevel_surface_origin(&surface)
            .unwrap_or_else(|| pointer.current_location() - pos);
        self.warp_logical_pointer(origin + pos);
    }
}

impl KeyboardShortcutsInhibitHandler for State {
    fn keyboard_shortcuts_inhibit_state(&mut self) -> &mut KeyboardShortcutsInhibitState {
        &mut self.core.protocols.keyboard_shortcuts_inhibit_state
    }

    fn new_inhibitor(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        // Grant only while the requesting surface is keyboard-focused; `focus_changed` activates
        // it later otherwise (never inhibit on behalf of an unfocused client).
        let focused = self
            .keyboard_focus_surface()
            .is_some_and(|surface| &surface == inhibitor.wl_surface());
        if focused {
            if let Some(previous) = self
                .core
                .active_shortcut_inhibitor
                .replace(inhibitor.clone())
            {
                previous.inactivate();
            }
            inhibitor.activate();
        }
    }

    fn inhibitor_destroyed(&mut self, inhibitor: KeyboardShortcutsInhibitor) {
        if self.core.active_shortcut_inhibitor.as_ref() == Some(&inhibitor) {
            self.core.active_shortcut_inhibitor = None;
        }
    }
}

impl TextInputActivation for State {}

impl InputMethodHandler for State {
    fn new_popup(&mut self, surface: PopupSurface) {
        place_ime_popup(&surface);
        if let Err(err) = self.core.popups.track_popup(PopupKind::from(surface)) {
            tracing::warn!(error = %err, "Failed to track input-method popup in PopupManager");
        }
        self.schedule_all_outputs_redraw();
    }

    fn dismiss_popup(&mut self, surface: PopupSurface) {
        if let Some(parent) = surface.get_parent().map(|parent| parent.surface.clone()) {
            let _ = PopupManager::dismiss_popup(&parent, &PopupKind::from(surface));
        }
        self.core.popups.cleanup();
        self.schedule_all_outputs_redraw();
    }

    fn popup_repositioned(&mut self, surface: PopupSurface) {
        place_ime_popup(&surface);
        self.schedule_all_outputs_redraw();
    }

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        // Popup placement is relative to the parent's window-geometry origin, so the origin is
        // zero and only the size is meaningful.
        let Some(win_id) = self.core.surface_to_window.get(&parent.id()) else {
            return Rectangle::default();
        };
        let Some(win) = self.core.windows.get(*win_id) else {
            return Rectangle::default();
        };
        Rectangle::new(
            Point::from((0, 0)),
            Size::from((
                win.render_rect.width.round() as i32,
                win.render_rect.height.round() as i32,
            )),
        )
    }
}

/// Places the IME candidate popup directly below the client's text-input rectangle.
fn place_ime_popup(surface: &PopupSurface) {
    let rect = surface.text_input_rectangle();
    surface.set_location(Point::from((rect.loc.x, rect.loc.y + rect.size.h)));
}

#[cfg(test)]
mod tests {
    use smithay::{
        input::keyboard::{Keysym, ModifiersState},
        utils::{Logical, Point},
    };

    use super::{confine_motion, is_input_grab_escape_hatch};

    fn pt(x: f64, y: f64) -> Point<f64, Logical> {
        Point::from((x, y))
    }

    fn in_box(p: Point<f64, Logical>) -> bool {
        (0.0..100.0).contains(&p.x) && (0.0..50.0).contains(&p.y)
    }

    #[test]
    fn escape_hatch_requires_exactly_super_shift_escape() {
        let mods = ModifiersState {
            logo: true,
            shift: true,
            ..ModifiersState::default()
        };
        assert!(is_input_grab_escape_hatch(&mods, Keysym::Escape));
        assert!(!is_input_grab_escape_hatch(&mods, Keysym::Return));
        assert!(!is_input_grab_escape_hatch(
            &ModifiersState::default(),
            Keysym::Escape
        ));
        let with_ctrl = ModifiersState { ctrl: true, ..mods };
        assert!(!is_input_grab_escape_hatch(&with_ctrl, Keysym::Escape));
    }

    #[test]
    fn confine_allows_motion_inside_region() {
        assert_eq!(
            confine_motion(pt(10.0, 10.0), pt(20.0, 30.0), &in_box),
            pt(20.0, 30.0)
        );
    }

    #[test]
    fn confine_slides_along_edges_and_never_escapes() {
        // Moving diagonally out through the right edge keeps vertical motion.
        assert_eq!(
            confine_motion(pt(95.0, 10.0), pt(120.0, 20.0), &in_box),
            pt(95.0, 20.0)
        );
        // Moving out through the bottom edge keeps horizontal motion.
        assert_eq!(
            confine_motion(pt(10.0, 45.0), pt(30.0, 80.0), &in_box),
            pt(30.0, 45.0)
        );
        // Corner: both axes out of range, pointer stays put.
        assert_eq!(
            confine_motion(pt(99.0, 49.0), pt(150.0, 90.0), &in_box),
            pt(99.0, 49.0)
        );
    }
}
