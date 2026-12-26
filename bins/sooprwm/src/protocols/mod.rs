pub mod capture;
pub mod compositor;
pub mod layer;
pub mod sandbox;
pub mod selection;
pub mod session;
pub mod workspace;
pub mod xdg;

use indexmap::IndexMap;
use smithay::{
    backend::drm::DrmNode,
    input::{
        Seat, SeatState,
        keyboard::{KeyboardHandle, XkbConfig},
        pointer::PointerHandle,
        touch::TouchHandle,
    },
    output::Output,
    reexports::{
        calloop::LoopHandle,
        wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration_manager::Mode as KdeDefaultMode,
        wayland_server::{DisplayHandle, protocol::wl_output::WlOutput},
    },
    wayland::{
        alpha_modifier::AlphaModifierState,
        background_effect::BackgroundEffectState,
        commit_timing::CommitTimingManagerState,
        compositor::CompositorState,
        cursor_shape::CursorShapeManagerState,
        dmabuf::DmabufState,
        drm_lease::DrmLeaseState,
        drm_syncobj::DrmSyncobjState,
        fifo::FifoManagerState,
        fixes::FixesState,
        foreign_toplevel_list::ForeignToplevelListState,
        fractional_scale::FractionalScaleManagerState,
        idle_inhibit::IdleInhibitManagerState,
        idle_notify::IdleNotifierState,
        image_capture_source::{
            ImageCaptureSourceState, OutputCaptureSourceState, ToplevelCaptureSourceState,
        },
        image_copy_capture::ImageCopyCaptureState,
        input_method::InputMethodManagerState,
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitState,
        output::{OutputHandler, OutputManagerState},
        pointer_constraints::PointerConstraintsState,
        pointer_gestures::PointerGesturesState,
        pointer_warp::PointerWarpManager as PointerWarpManagerState,
        presentation::PresentationState,
        relative_pointer::RelativePointerManagerState,
        security_context::SecurityContextState,
        selection::{
            data_device::DataDeviceState,
            ext_data_control::DataControlState as ExtDataControlState,
            primary_selection::PrimarySelectionState,
            wlr_data_control::DataControlState as WlrDataControlState,
        },
        session_lock::SessionLockManagerState,
        shell::{
            kde::decoration::KdeDecorationState,
            wlr_layer::WlrLayerShellState,
            xdg::{XdgShellState, decoration::XdgDecorationState, dialog::XdgDialogState},
        },
        shm::ShmState,
        single_pixel_buffer::SinglePixelBufferState,
        tablet_manager::TabletManagerState,
        text_input::TextInputManagerState,
        viewporter::ViewporterState,
        virtual_keyboard::VirtualKeyboardManagerState,
        virtual_pointer::VirtualPointerManagerState,
        xdg_activation::XdgActivationState,
        xdg_system_bell::XdgSystemBellState,
        xdg_toplevel_icon::XdgToplevelIconManager as XdgToplevelIconManagerState,
        xdg_toplevel_tag::XdgToplevelTagManager as XdgToplevelTagManagerState,
    },
};
use soopr_config::InputConfig;

use crate::{
    protocols::{
        capture::WlrScreencopyManagerState, sandbox::client_is_trusted,
        workspace::ExtWorkspaceManagerState,
    },
    state::State,
};

/// Central container for registered Wayland protocol globals (Milestones 0–4).
pub struct WaylandProtocolStates {
    pub compositor_state: CompositorState,
    pub shm_state: ShmState,
    pub dmabuf_state: DmabufState,
    pub drm_syncobj_state: Option<DrmSyncobjState>,
    pub drm_lease_states: IndexMap<DrmNode, DrmLeaseState>,
    #[expect(
        dead_code,
        reason = "Keeps wp_fifo_manager_v1 global alive for Display lifetime (dispatched via Dispatch2)"
    )]
    pub fifo_manager_state: FifoManagerState,
    #[expect(
        dead_code,
        reason = "Keeps wp_commit_timing_manager_v1 global alive for Display lifetime (dispatched via Dispatch2)"
    )]
    pub commit_timing_manager_state: CommitTimingManagerState,
    #[expect(
        dead_code,
        reason = "Keeps wp_presentation (v2) global alive for Display lifetime (dispatched via Dispatch2)"
    )]
    pub presentation_state: PresentationState,
    pub xdg_shell_state: XdgShellState,
    #[expect(
        dead_code,
        reason = "Keeps zxdg_decoration_manager_v1 global alive for Display lifetime"
    )]
    pub xdg_decoration_state: XdgDecorationState,
    pub kde_decoration_state: KdeDecorationState,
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
        reason = "Keeps ext_background_effect_manager_v1 global alive for Display lifetime"
    )]
    pub background_effect_state: BackgroundEffectState,
    #[expect(
        dead_code,
        reason = "Keeps wp_cursor_shape_manager_v1 (v2) global alive for Display lifetime"
    )]
    pub cursor_shape_state: CursorShapeManagerState,
    pub seat_state: SeatState<State>,
    #[expect(
        dead_code,
        reason = "Keeps zwp_tablet_manager_v2 global alive for Display lifetime"
    )]
    pub tablet_manager_state: TabletManagerState,
    #[expect(
        dead_code,
        reason = "Keeps zwp_virtual_keyboard_manager_v1 global alive for Display lifetime"
    )]
    pub virtual_keyboard_state: VirtualKeyboardManagerState,
    #[expect(
        dead_code,
        reason = "Keeps zwlr_virtual_pointer_manager_v1 global alive for Display lifetime"
    )]
    pub virtual_pointer_state: VirtualPointerManagerState,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    pub ext_data_control_state: ExtDataControlState,
    pub wlr_data_control_state: WlrDataControlState,
    #[expect(
        dead_code,
        reason = "Keeps zwp_pointer_constraints_v1 global alive for Display lifetime"
    )]
    pub pointer_constraints_state: PointerConstraintsState,
    #[expect(
        dead_code,
        reason = "Keeps zwp_relative_pointer_manager_v1 global alive for Display lifetime"
    )]
    pub relative_pointer_state: RelativePointerManagerState,
    #[expect(
        dead_code,
        reason = "Keeps wp_pointer_warp_v1 global alive for Display lifetime"
    )]
    pub pointer_warp_state: PointerWarpManagerState,
    #[expect(
        dead_code,
        reason = "Keeps zwp_pointer_gestures_v1 global alive for Display lifetime"
    )]
    pub pointer_gestures_state: PointerGesturesState,
    pub keyboard_shortcuts_inhibit_state: KeyboardShortcutsInhibitState,
    #[expect(
        dead_code,
        reason = "Keeps zwp_text_input_manager_v3 global alive for Display lifetime"
    )]
    pub text_input_state: TextInputManagerState,
    #[expect(
        dead_code,
        reason = "Keeps zwp_input_method_manager_v2 global alive for Display lifetime"
    )]
    pub input_method_state: InputMethodManagerState,
    #[expect(
        dead_code,
        reason = "Keeps wp_security_context_manager_v1 global alive for Display lifetime"
    )]
    pub security_context_state: SecurityContextState,
    pub session_lock_state: SessionLockManagerState,
    pub idle_notifier_state: IdleNotifierState<State>,
    #[expect(
        dead_code,
        reason = "Keeps zwp_idle_inhibit_manager_v1 global alive for Display lifetime"
    )]
    pub idle_inhibit_state: IdleInhibitManagerState,
    #[expect(
        dead_code,
        reason = "Dispatches ext_image_capture_source_v1 instances via Dispatch2"
    )]
    pub image_capture_source_state: ImageCaptureSourceState,
    pub output_capture_source_state: OutputCaptureSourceState,
    pub toplevel_capture_source_state: ToplevelCaptureSourceState,
    pub image_copy_capture_state: ImageCopyCaptureState,
    pub wlr_screencopy_state: WlrScreencopyManagerState,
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
    pub touch: TouchHandle<State>,
}

impl WaylandProtocolStates {
    pub fn new(
        display_handle: &DisplayHandle,
        loop_handle: &LoopHandle<'static, State>,
        input_cfg: &InputConfig,
    ) -> Result<(Self, InitializedSeat), String> {
        let compositor_state = CompositorState::new::<State>(display_handle);
        let shm_state = ShmState::new::<State>(display_handle, Vec::new());
        let dmabuf_state = DmabufState::new();
        let fifo_manager_state = FifoManagerState::new::<State>(display_handle);
        let commit_timing_manager_state = CommitTimingManagerState::new::<State>(display_handle);
        let presentation_state =
            PresentationState::new::<State>(display_handle, libc::CLOCK_MONOTONIC as u32);
        let xdg_shell_state = XdgShellState::new::<State>(display_handle);
        let xdg_decoration_state = XdgDecorationState::new::<State>(display_handle);
        // GTK3 checks this global before deciding to build a default titlebar.
        let kde_decoration_state =
            KdeDecorationState::new::<State>(display_handle, KdeDefaultMode::Server);
        let xdg_dialog_state = XdgDialogState::new::<State>(display_handle);
        let xdg_activation_state = XdgActivationState::new::<State>(display_handle);

        let mut xdg_toplevel_icon_state = XdgToplevelIconManagerState::new::<State>(display_handle);
        xdg_toplevel_icon_state.replace_icon_sizes([16, 24, 32, 48, 64, 128]);
        let xdg_toplevel_tag_state = XdgToplevelTagManagerState::new::<State>(display_handle);
        let xdg_system_bell_state = XdgSystemBellState::new::<State>(display_handle);

        // Layer-shell and foreign-toplevel-list expose panels/window titles: trusted clients only.
        let layer_shell_state =
            WlrLayerShellState::new_with_filter::<State, _>(display_handle, client_is_trusted);
        let ext_workspace_state = ExtWorkspaceManagerState::new(display_handle);
        let foreign_toplevel_list_state =
            ForeignToplevelListState::new_with_filter::<State>(display_handle, client_is_trusted);

        let viewporter_state = ViewporterState::new::<State>(display_handle);
        let fractional_scale_state = FractionalScaleManagerState::new::<State>(display_handle);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<State>(display_handle);
        let alpha_modifier_state = AlphaModifierState::new::<State>(display_handle);
        let background_effect_state = BackgroundEffectState::new::<State>(display_handle);
        let cursor_shape_state = CursorShapeManagerState::new::<State>(display_handle);

        let mut seat_state = SeatState::<State>::new();
        let tablet_manager_state = TabletManagerState::new::<State>(display_handle);
        let virtual_keyboard_state =
            VirtualKeyboardManagerState::new::<State, _>(display_handle, client_is_trusted);
        let virtual_pointer_state =
            VirtualPointerManagerState::new::<State, _>(display_handle, client_is_trusted);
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
        let touch = seat.add_touch();

        let data_device_state = DataDeviceState::new::<State>(display_handle);
        let primary_selection_state = PrimarySelectionState::new::<State>(display_handle);

        // M3b: privileged clipboard managers (`cliphist`, `wl-paste --watch`) are hidden from
        // `wp-security-context-v1` sandboxed clients via the global filter.
        let ext_data_control_state = ExtDataControlState::new::<State, _>(
            display_handle,
            Some(&primary_selection_state),
            client_is_trusted,
        );
        let wlr_data_control_state = WlrDataControlState::new::<State, _>(
            display_handle,
            Some(&primary_selection_state),
            client_is_trusted,
        );

        // M3b: gaming / VM pointer & keyboard protocols.
        let pointer_constraints_state = PointerConstraintsState::new::<State>(display_handle);
        let relative_pointer_state = RelativePointerManagerState::new::<State>(display_handle);
        let pointer_warp_state = PointerWarpManagerState::new::<State>(display_handle);
        let pointer_gestures_state = PointerGesturesState::new::<State>(display_handle);
        let keyboard_shortcuts_inhibit_state =
            KeyboardShortcutsInhibitState::new::<State>(display_handle);

        // M3b: IME (text-input-v3 for clients, input-method-v2 only for trusted IME daemons)
        // and wp-security-context-v1 (a sandboxed client may not mint further contexts).
        let text_input_state = TextInputManagerState::new::<State>(display_handle);
        let input_method_state =
            InputMethodManagerState::new::<State, _>(display_handle, client_is_trusted);
        let security_context_state =
            SecurityContextState::new::<State, _>(display_handle, client_is_trusted);

        // M5b: session lock (privileged), idle notify v2 + idle inhibit, and dual screen capture
        // (`ext-image-copy-capture-v1` + standalone `wlr-screencopy-unstable-v1` v3, all privileged).
        let session_lock_state =
            SessionLockManagerState::new::<State, _>(display_handle, client_is_trusted);
        let idle_notifier_state =
            IdleNotifierState::<State>::new(display_handle, loop_handle.clone());
        let idle_inhibit_state = IdleInhibitManagerState::new::<State>(display_handle);
        let image_capture_source_state = ImageCaptureSourceState::new();
        let output_capture_source_state = OutputCaptureSourceState::new_with_filter::<State, _>(
            display_handle,
            client_is_trusted,
        );
        let toplevel_capture_source_state = ToplevelCaptureSourceState::new_with_filter::<State, _>(
            display_handle,
            client_is_trusted,
        );
        let image_copy_capture_state =
            ImageCopyCaptureState::new_with_filter::<State, _>(display_handle, client_is_trusted);
        let wlr_screencopy_state = WlrScreencopyManagerState::new(display_handle);

        let output_manager_state = OutputManagerState::new_with_xdg_output::<State>(display_handle);
        let fixes_state = FixesState::new::<State>(display_handle);

        Ok((
            Self {
                compositor_state,
                shm_state,
                dmabuf_state,
                drm_syncobj_state: None,
                drm_lease_states: IndexMap::new(),
                fifo_manager_state,
                commit_timing_manager_state,
                presentation_state,
                xdg_shell_state,
                xdg_decoration_state,
                kde_decoration_state,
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
                background_effect_state,
                cursor_shape_state,
                seat_state,
                tablet_manager_state,
                virtual_keyboard_state,
                virtual_pointer_state,
                data_device_state,
                primary_selection_state,
                ext_data_control_state,
                wlr_data_control_state,
                pointer_constraints_state,
                relative_pointer_state,
                pointer_warp_state,
                pointer_gestures_state,
                keyboard_shortcuts_inhibit_state,
                text_input_state,
                input_method_state,
                security_context_state,
                session_lock_state,
                idle_notifier_state,
                idle_inhibit_state,
                image_capture_source_state,
                output_capture_source_state,
                toplevel_capture_source_state,
                image_copy_capture_state,
                wlr_screencopy_state,
                output_manager_state,
                fixes_state,
            },
            InitializedSeat {
                seat,
                keyboard,
                pointer,
                touch,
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
    use smithay::reexports::{calloop::EventLoop, wayland_server::Display};
    use soopr_config::InputConfig;

    use super::WaylandProtocolStates;
    use crate::state::State;

    #[test]
    fn all_m3b_wayland_globals_register_cleanly_on_display() -> Result<(), String> {
        let evt_loop = EventLoop::<State>::try_new().map_err(|e| e.to_string())?;
        let lh = evt_loop.handle();
        let display = Display::<State>::new().map_err(|e| e.to_string())?;
        let dh = display.handle();
        let _initialized = WaylandProtocolStates::new(&dh, &lh, &InputConfig::default())?;
        Ok(())
    }
}
