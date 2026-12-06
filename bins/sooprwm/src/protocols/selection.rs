use smithay::{
    input::{
        Seat,
        dnd::{DnDGrab, DndGrabHandler, DndTarget, GrabType, Source},
        pointer::Focus,
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, Serial},
    wayland::selection::{
        SelectionHandler, SelectionSource, SelectionTarget,
        data_device::{DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler},
        primary_selection::{PrimarySelectionHandler, PrimarySelectionState},
    },
};

use crate::state::State;

// `ext_data_control` and `wlr_data_control` both export a trait named `DataControlHandler`;
// the impls below therefore use fully qualified paths.
impl smithay::wayland::selection::ext_data_control::DataControlHandler for State {
    fn data_control_state(
        &mut self,
    ) -> &mut smithay::wayland::selection::ext_data_control::DataControlState {
        &mut self.core.protocols.ext_data_control_state
    }
}

impl smithay::wayland::selection::wlr_data_control::DataControlHandler for State {
    fn data_control_state(
        &mut self,
    ) -> &mut smithay::wayland::selection::wlr_data_control::DataControlState {
        &mut self.core.protocols.wlr_data_control_state
    }
}

/// Mime type advertised by Firefox/GTK when handing the clipboard over to a manager on exit.
pub const SAVE_TARGETS_MIME: &str = "SAVE_TARGETS";
/// Firefox emits two back-to-back `set_selection` calls around a `SAVE_TARGETS` handoff.
pub const SAVE_TARGETS_ECHO_BURST: u32 = 2;

/// Classification of one incoming selection change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionVerdict {
    /// A genuine user-visible clipboard/primary change.
    Fresh,
    /// Part of a `SAVE_TARGETS` echo burst; must not trigger any reaction (no loops).
    Echo,
}

/// Counter-based (not boolean) echo guard.
///
/// A selection announcing [`SAVE_TARGETS_MIME`] arms the counter with
/// [`SAVE_TARGETS_ECHO_BURST`]; every selection event consumes one unit and is reported as
/// [`SelectionVerdict::Echo`] until the counter drains. A boolean would swallow the second
/// echo as a fresh copy (or, if left set, swallow the next real copy).
pub fn classify_selection(counter: &mut u32, mime_types: &[String]) -> SelectionVerdict {
    if mime_types.iter().any(|m| m == SAVE_TARGETS_MIME) {
        *counter = counter.saturating_add(SAVE_TARGETS_ECHO_BURST);
    }
    if *counter > 0 {
        *counter = counter.saturating_sub(1);
        SelectionVerdict::Echo
    } else {
        SelectionVerdict::Fresh
    }
}

impl SelectionHandler for State {
    type SelectionUserData = ();

    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        let mime_types = source
            .as_ref()
            .map(SelectionSource::mime_types)
            .unwrap_or_default();
        match classify_selection(&mut self.core.clipboard_suppression_counter, &mime_types) {
            SelectionVerdict::Echo => {
                tracing::trace!(
                    ?ty,
                    remaining = self.core.clipboard_suppression_counter,
                    "Suppressed SAVE_TARGETS clipboard echo event"
                );
            }
            SelectionVerdict::Fresh => {
                self.core.clipboard_effective_changes =
                    self.core.clipboard_effective_changes.saturating_add(1);
                tracing::trace!(?ty, mimes = mime_types.len(), "Clipboard selection changed");
            }
        }
    }
}

impl DataDeviceHandler for State {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.core.protocols.data_device_state
    }
}

impl PrimarySelectionHandler for State {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.core.protocols.primary_selection_state
    }
}

impl WaylandDndGrabHandler for State {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        self.core.dnd_icon = icon;

        match type_ {
            GrabType::Pointer => {
                let Some(pointer) = seat.get_pointer() else {
                    source.cancel();
                    self.core.dnd_icon = None;
                    return;
                };
                let Some(start_data) = pointer.grab_start_data() else {
                    source.cancel();
                    self.core.dnd_icon = None;
                    return;
                };
                let grab =
                    DnDGrab::new_pointer(&self.core.display_handle, start_data, source, seat);
                pointer.set_grab(self, grab, serial, Focus::Keep);
            }
            GrabType::Touch => {
                let Some(touch) = seat.get_touch() else {
                    source.cancel();
                    self.core.dnd_icon = None;
                    return;
                };
                let Some(start_data) = touch.grab_start_data() else {
                    source.cancel();
                    self.core.dnd_icon = None;
                    return;
                };
                let grab = DnDGrab::new_touch(&self.core.display_handle, start_data, source, seat);
                touch.set_grab(self, grab, serial);
            }
        }
    }
}

impl DndGrabHandler for State {
    fn dropped(
        &mut self,
        _target: Option<DndTarget<'_, Self>>,
        _validated: bool,
        _seat: Seat<Self>,
        _location: Point<f64, Logical>,
    ) {
        self.core.dnd_icon = None;
        self.schedule_all_outputs_redraw();
    }
}

#[cfg(test)]
mod tests {
    use super::{SAVE_TARGETS_ECHO_BURST, SAVE_TARGETS_MIME, SelectionVerdict, classify_selection};

    fn mimes(list: &[&str]) -> Vec<String> {
        list.iter().map(|m| (*m).to_owned()).collect()
    }

    #[test]
    fn plain_copy_is_fresh_and_leaves_counter_untouched() {
        let mut counter = 0;
        assert_eq!(
            classify_selection(&mut counter, &mimes(&["text/plain"])),
            SelectionVerdict::Fresh
        );
        assert_eq!(counter, 0);
    }

    #[test]
    fn save_targets_burst_suppresses_exactly_two_consecutive_events() {
        let mut counter = 0;
        let marker = mimes(&["text/plain", SAVE_TARGETS_MIME]);
        assert_eq!(
            classify_selection(&mut counter, &marker),
            SelectionVerdict::Echo
        );
        assert_eq!(counter, SAVE_TARGETS_ECHO_BURST - 1);
        assert_eq!(
            classify_selection(&mut counter, &mimes(&["text/plain"])),
            SelectionVerdict::Echo
        );
        assert_eq!(counter, 0);
        // The third event is a real copy again: the guard must not stick.
        assert_eq!(
            classify_selection(&mut counter, &mimes(&["text/plain"])),
            SelectionVerdict::Fresh
        );
    }

    #[test]
    fn clear_selection_without_source_is_fresh_when_unarmed() {
        let mut counter = 0;
        assert_eq!(
            classify_selection(&mut counter, &[]),
            SelectionVerdict::Fresh
        );
    }

    #[test]
    fn counter_saturates_instead_of_overflowing() {
        let mut counter = u32::MAX;
        let marker = mimes(&[SAVE_TARGETS_MIME]);
        assert_eq!(
            classify_selection(&mut counter, &marker),
            SelectionVerdict::Echo
        );
        assert_eq!(counter, u32::MAX - 1);
    }
}
