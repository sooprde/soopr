pub mod compositor;
pub mod selection;
pub mod xdg;

use smithay::{
    input::{
        Seat, SeatState,
        keyboard::{KeyboardHandle, XkbConfig},
        pointer::PointerHandle,
    },
    reexports::wayland_server::DisplayHandle,
    wayland::{
        compositor::CompositorState,
        dmabuf::DmabufState,
        fixes::FixesState,
        output::{OutputHandler, OutputManagerState},
        selection::{data_device::DataDeviceState, primary_selection::PrimarySelectionState},
        shell::xdg::{XdgShellState, decoration::XdgDecorationState},
        shm::ShmState,
    },
};

use crate::state::State;

/// Central container for registered Wayland protocol globals (Milestone 1).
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
    pub fn new(display_handle: &DisplayHandle) -> Result<(Self, InitializedSeat), String> {
        let compositor_state = CompositorState::new::<State>(display_handle);
        let shm_state = ShmState::new::<State>(display_handle, Vec::new());
        let dmabuf_state = DmabufState::new();
        let xdg_shell_state = XdgShellState::new::<State>(display_handle);
        let xdg_decoration_state = XdgDecorationState::new::<State>(display_handle);

        let mut seat_state = SeatState::<State>::new();
        let mut seat = seat_state.new_wl_seat(display_handle, "seat-0");
        let keyboard = seat
            .add_keyboard(XkbConfig::default(), 220, 35)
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

impl OutputHandler for State {}

smithay::delegate_dispatch2!(State);
