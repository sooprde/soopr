pub mod compositor;
pub mod layer;
pub mod selection;
pub mod workspace;
pub mod xdg;

use smithay::{
    input::{
        Seat, SeatState,
        keyboard::{KeyboardHandle, XkbConfig},
        pointer::PointerHandle,
    },
    output::Output,
    reexports::wayland_server::{DisplayHandle, protocol::wl_output::WlOutput},
    wayland::{
        alpha_modifier::AlphaModifierState,
        compositor::CompositorState,
        cursor_shape::CursorShapeManagerState,
        dmabuf::DmabufState,
        fixes::FixesState,
        foreign_toplevel_list::ForeignToplevelListState,
        fractional_scale::FractionalScaleManagerState,
        output::{OutputHandler, OutputManagerState},
        selection::{data_device::DataDeviceState, primary_selection::PrimarySelectionState},
        shell::{
            wlr_layer::WlrLayerShellState,
            xdg::{XdgShellState, decoration::XdgDecorationState, dialog::XdgDialogState},
        },
        shm::ShmState,
        single_pixel_buffer::SinglePixelBufferState,
        viewporter::ViewporterState,
        xdg_activation::XdgActivationState,
        xdg_system_bell::XdgSystemBellState,
        xdg_toplevel_icon::XdgToplevelIconManager as XdgToplevelIconManagerState,
        xdg_toplevel_tag::XdgToplevelTagManager as XdgToplevelTagManagerState,
    },
};
use soopr_config::InputConfig;

use crate::{protocols::workspace::ExtWorkspaceManagerState, state::State};

/// Central container for registered Wayland protocol globals (Milestones 0–3a).
pub struct WaylandProtocolStates {
    pub compositor_state: CompositorState,
    pub shm_state: ShmState,
    pub dmabuf_state: DmabufState,
    pub xdg_shell_state: XdgShellState,
    #[expect(
        dead_code,
        reason = "Keeps zxdg_decoration_manager_v1 global alive for Display lifetime"
    )]
    pub xdg_decoration_state: XdgDecorationState,
    #[expect(
        dead_code,
        reason = "Keeps xdg_wm_dialog_v1 global alive for Display lifetime"
    )]
    pub xdg_dialog_state: XdgDialogState,
    pub xdg_activation_state: XdgActivationState,
    #[expect(
        dead_code,
        reason = "Keeps xdg_toplevel_icon_manager_v1 global alive for Display lifetime"
    )]
    pub xdg_toplevel_icon_state: XdgToplevelIconManagerState,
    #[expect(
        dead_code,
        reason = "Keeps xdg_toplevel_tag_manager_v1 global alive for Display lifetime"
    )]
    pub xdg_toplevel_tag_state: XdgToplevelTagManagerState,
    #[expect(
        dead_code,
        reason = "Keeps xdg_system_bell_v1 global alive for Display lifetime"
    )]
    pub xdg_system_bell_state: XdgSystemBellState,
    pub layer_shell_state: WlrLayerShellState,
    pub ext_workspace_state: ExtWorkspaceManagerState,
    pub foreign_toplevel_list_state: ForeignToplevelListState,
    #[expect(
        dead_code,
        reason = "Keeps wp_viewporter global alive for Display lifetime"
    )]
    pub viewporter_state: ViewporterState,
    #[expect(
        dead_code,
        reason = "Keeps wp_fractional_scale_manager_v1 global alive for Display lifetime"
    )]
    pub fractional_scale_state: FractionalScaleManagerState,
    #[expect(
        dead_code,
        reason = "Keeps wp_single_pixel_buffer_manager_v1 global alive for Display lifetime"
    )]
    pub single_pixel_buffer_state: SinglePixelBufferState,
    #[expect(
        dead_code,
        reason = "Keeps wp_alpha_modifier_v1 global alive for Display lifetime"
    )]
    pub alpha_modifier_state: AlphaModifierState,
    #[expect(
        dead_code,
        reason = "Keeps wp_cursor_shape_manager_v1 (v2) global alive for Display lifetime"
    )]
    pub cursor_shape_state: CursorShapeManagerState,
    pub seat_state: SeatState<State>,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    #[expect(
        dead_code,
        reason = "Keeps wl_output / zxdg_output_manager_v1 global alive for Display lifetime"
    )]
    pub output_manager_state: OutputManagerState,
    #[expect(
        dead_code,
        reason = "Keeps wl_fixes global alive for Display lifetime (dispatched via Dispatch2)"
    )]
    pub fixes_state: FixesState,
}

/// Initialized seat handles returned alongside [`WaylandProtocolStates`].
pub struct InitializedSeat {
    pub seat: Seat<State>,
    pub keyboard: KeyboardHandle<State>,
    pub pointer: PointerHandle<State>,
}

impl WaylandProtocolStates {
    pub fn new(
        display_handle: &DisplayHandle,
        input_cfg: &InputConfig,
    ) -> Result<(Self, InitializedSeat), String> {
        let compositor_state = CompositorState::new::<State>(display_handle);
        let shm_state = ShmState::new::<State>(display_handle, Vec::new());
        let dmabuf_state = DmabufState::new();
        let xdg_shell_state = XdgShellState::new::<State>(display_handle);
        let xdg_decoration_state = XdgDecorationState::new::<State>(display_handle);
        let xdg_dialog_state = XdgDialogState::new::<State>(display_handle);
        let xdg_activation_state = XdgActivationState::new::<State>(display_handle);

        let mut xdg_toplevel_icon_state = XdgToplevelIconManagerState::new::<State>(display_handle);
        xdg_toplevel_icon_state.replace_icon_sizes([16, 24, 32, 48, 64, 128]);
        let xdg_toplevel_tag_state = XdgToplevelTagManagerState::new::<State>(display_handle);
        let xdg_system_bell_state = XdgSystemBellState::new::<State>(display_handle);

        let layer_shell_state = WlrLayerShellState::new::<State>(display_handle);
        let ext_workspace_state = ExtWorkspaceManagerState::new(display_handle);
        let foreign_toplevel_list_state = ForeignToplevelListState::new::<State>(display_handle);

        let viewporter_state = ViewporterState::new::<State>(display_handle);
        let fractional_scale_state = FractionalScaleManagerState::new::<State>(display_handle);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<State>(display_handle);
        let alpha_modifier_state = AlphaModifierState::new::<State>(display_handle);
        let cursor_shape_state = CursorShapeManagerState::new::<State>(display_handle);

        let mut seat_state = SeatState::<State>::new();
        let mut seat = seat_state.new_wl_seat(display_handle, "seat-0");

        let xkb = XkbConfig {
            rules: "",
            model: &input_cfg.kb_model,
            layout: &input_cfg.kb_layout,
            variant: &input_cfg.kb_variant,
            options: (!input_cfg.kb_options.is_empty()).then(|| input_cfg.kb_options.clone()),
        };
        let keyboard = seat
            .add_keyboard(xkb, input_cfg.repeat_delay_ms, input_cfg.repeat_rate_hz)
            .or_else(|err| {
                tracing::warn!(
                    error = %err,
                    "Configured XKB layout failed to load; falling back to default US XKB keymap"
                );
                seat.add_keyboard(
                    XkbConfig::default(),
                    input_cfg.repeat_delay_ms,
                    input_cfg.repeat_rate_hz,
                )
            })
            .map_err(|err| format!("failed to initialize XKB keyboard on seat-0: {err}"))?;

        let pointer = seat.add_pointer();
        let _touch = seat.add_touch();

        let data_device_state = DataDeviceState::new::<State>(display_handle);
        let primary_selection_state = PrimarySelectionState::new::<State>(display_handle);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<State>(display_handle);
        let fixes_state = FixesState::new::<State>(display_handle);

        Ok((
            Self {
                compositor_state,
                shm_state,
                dmabuf_state,
                xdg_shell_state,
                xdg_decoration_state,
                xdg_dialog_state,
                xdg_activation_state,
                xdg_toplevel_icon_state,
                xdg_toplevel_tag_state,
                xdg_system_bell_state,
                layer_shell_state,
                ext_workspace_state,
                foreign_toplevel_list_state,
                viewporter_state,
                fractional_scale_state,
                single_pixel_buffer_state,
                alpha_modifier_state,
                cursor_shape_state,
                seat_state,
                data_device_state,
                primary_selection_state,
                output_manager_state,
                fixes_state,
            },
            InitializedSeat {
                seat,
                keyboard,
                pointer,
            },
        ))
    }
}

impl OutputHandler for State {
    fn output_bound(&mut self, output: Output, wl_output: WlOutput) {
        self.notify_ext_workspace_output_bound(&output, &wl_output);
    }
}

smithay::delegate_dispatch2!(State);

#[cfg(test)]
mod tests {
    use smithay::reexports::wayland_server::Display;
    use soopr_config::InputConfig;

    use super::WaylandProtocolStates;
    use crate::state::State;

    #[test]
    fn all_m3a_wayland_globals_register_cleanly_on_display() -> Result<(), String> {
        let display = Display::<State>::new().map_err(|e| e.to_string())?;
        let dh = display.handle();
        let _initialized = WaylandProtocolStates::new(&dh, &InputConfig::default())?;
        Ok(())
    }
}
