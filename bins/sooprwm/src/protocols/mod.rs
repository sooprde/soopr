use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    reexports::wayland_server::{
        Client, DisplayHandle,
        protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        fixes::FixesState,
        output::{OutputHandler, OutputManagerState},
        shm::{ShmHandler, ShmState},
    },
};

use crate::state::{ClientState, State};

/// Central container for registered Wayland protocol globals (Milestone 0 baseline).
pub struct WaylandProtocolStates {
    pub compositor_state: CompositorState,
    pub shm_state: ShmState,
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

impl WaylandProtocolStates {
    #[must_use]
    pub fn new(display_handle: &DisplayHandle) -> Self {
        let compositor_state = CompositorState::new::<State>(display_handle);
        let shm_state = ShmState::new::<State>(display_handle, Vec::new());
        let output_manager_state = OutputManagerState::new_with_xdg_output::<State>(display_handle);
        let fixes_state = FixesState::new::<State>(display_handle);

        Self {
            compositor_state,
            shm_state,
            output_manager_state,
            fixes_state,
        }
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.core.protocols.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        match client.get_data::<ClientState>() {
            Some(client_state) => &client_state.compositor_state,
            None => {
                // Every client connected via ListeningSocketSource is inserted with `Arc<ClientState>`.
                // Fallback static prevents panicking even if an external test client lacks ClientState.
                static FALLBACK_STATE: std::sync::LazyLock<CompositorClientState> =
                    std::sync::LazyLock::new(CompositorClientState::default);
                &FALLBACK_STATE
            }
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.backend.early_import(surface);
    }
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.core.protocols.shm_state
    }
}

impl OutputHandler for State {}

smithay::delegate_dispatch2!(State);
