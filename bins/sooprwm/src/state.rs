use std::sync::Arc;

use slotmap::SlotMap;
use smithay::{
    backend::renderer::damage::OutputDamageTracker,
    output::Output,
    reexports::{
        calloop::{LoopHandle, LoopSignal},
        wayland_server::{
            DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason, GlobalId},
        },
    },
    wayland::{compositor::CompositorClientState, security_context::SecurityContext},
};
use soopr_config::SooprConfig;
use soopr_core::id::OutputId;
use soopr_ipc::ThemeGpuUniforms;

use crate::{
    backend::{Backend, RedrawState},
    clock::CompositorClock,
    protocols::WaylandProtocolStates,
};

/// Top-level compositor state partitioned into disjoint `backend` and `core` fields
/// so Rust's borrow checker statically permits simultaneous `&mut state.backend` and
/// `&mut state.core` access with zero `Rc<RefCell<...>>`.
pub struct State {
    pub backend: Backend,
    pub core: CoreState,
}

/// Per-Wayland-client state attached on socket connection.
#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    /// Populated when a client connects via `wp-security-context-v1` (e.g., Flatpak sandbox, M3b).
    #[expect(
        dead_code,
        reason = "Populated by SecurityContextHandler in Milestone 3b for sandbox global filtering"
    )]
    pub security_context: Option<SecurityContext>,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

/// Runtime state per active output stored in the primary `SlotMap<OutputId, OutputRuntime>`.
pub struct OutputRuntime {
    pub output: Output,
    pub global: GlobalId,
    pub damage_tracker: OutputDamageTracker,
    pub redraw_state: RedrawState,
}

/// Core compositor state shared across Wayland protocol handlers and backend ticks.
pub struct CoreState {
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, State>,
    pub loop_signal: LoopSignal,
    pub clock: CompositorClock,
    pub wayland_socket_name: String,

    // --- Active Configuration & GPU Theme Uniforms ---
    pub config: Arc<SooprConfig>,
    pub active_theme: ThemeGpuUniforms,

    // --- Output Arena ---
    pub outputs: SlotMap<OutputId, OutputRuntime>,

    // --- Smithay Wayland Protocol Globals ---
    pub protocols: WaylandProtocolStates,
}
