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

impl SelectionHandler for State {
    type SelectionUserData = ();

    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        _source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        // Counter-based suppression (rather than a boolean flag) to absorb paired `SAVE_TARGETS`
        // echo selections from clients like Firefox when external clipboard bridges are active.
        if self.core.clipboard_suppression_counter > 0 {
            self.core.clipboard_suppression_counter =
                self.core.clipboard_suppression_counter.saturating_sub(1);
            tracing::trace!(
                ?ty,
                remaining = self.core.clipboard_suppression_counter,
                "Suppressed internal clipboard echo event"
            );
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
