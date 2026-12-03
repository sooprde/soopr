use std::{process::Child, sync::Arc};

use ahash::AHashMap;
use slotmap::SlotMap;
use smithay::{
    backend::{
        input::Keycode,
        renderer::{
            damage::OutputDamageTracker, element::solid::SolidColorBuffer, gles::GlesRenderer,
        },
    },
    desktop::PopupManager,
    input::{
        Seat,
        keyboard::KeyboardHandle,
        pointer::{CursorImageStatus, PointerHandle},
    },
    output::Output,
    reexports::{
        calloop::{LoopHandle, LoopSignal},
        wayland_server::{
            DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason, GlobalId, ObjectId},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Size},
    wayland::{
        compositor::CompositorClientState, security_context::SecurityContext,
        shell::xdg::ToplevelSurface,
    },
};
use soopr_config::SooprConfig;
use soopr_core::{
    geometry::LogicalRect,
    id::{OutputId, WindowId, WorkspaceId},
    layout::{Layout, PositionedTile},
};
use soopr_ipc::ThemeGpuUniforms;

use crate::{
    backend::{Backend, RedrawState, winit::schedule_winit_redraw},
    clock::CompositorClock,
    protocols::WaylandProtocolStates,
    render::SooprRenderElement,
};

/// Top-level compositor state partitioned into disjoint `backend` and `core` fields
/// so Rust's borrow checker statically permits simultaneous `&mut state.backend` and
/// `&mut state.core` access with zero `Rc<RefCell<...>>`.
pub struct State {
    pub backend: Backend,
    pub core: CoreState,
}

impl State {
    /// Schedules a redraw on a specific output.
    pub fn schedule_output_redraw(&mut self, output_id: OutputId) {
        match &self.backend {
            Backend::Winit(_) => schedule_winit_redraw(self, output_id),
        }
    }

    /// Schedules a redraw across all active outputs.
    pub fn schedule_all_outputs_redraw(&mut self) {
        let ids: Vec<OutputId> = self.core.outputs.keys().collect();
        for id in ids {
            self.schedule_output_redraw(id);
        }
    }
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

/// Exclusive window placement state (`01_ARCHITECTURE.md` §5.3 Invariant #2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    Tiled,
}

/// Primary window arena record stored exactly once in `SlotMap<WindowId, WindowCore>`.
pub struct WindowCore {
    pub toplevel: ToplevelSurface,
    pub app_id: String,
    pub title: String,
    pub mode: WindowMode,
    pub workspace: Option<WorkspaceId>,
    pub is_mapped: bool,
    pub render_rect: LogicalRect,
    pub last_acked_size: Option<Size<i32, Logical>>,
    /// Reusable `[top, bottom, left, right]` solid border buffers with stable damage IDs.
    pub border_strips: [SolidColorBuffer; 4],
}

/// Runtime state per active output stored in the primary `SlotMap<OutputId, OutputRuntime>`.
pub struct OutputRuntime {
    pub output: Output,
    pub global: GlobalId,
    pub damage_tracker: OutputDamageTracker,
    pub redraw_state: RedrawState,
    /// Pre-allocated render element scratch list reused across frames (zero hot-path heap alloc).
    pub render_elements_scratch: Vec<SooprRenderElement<GlesRenderer>>,
    /// Pre-allocated tile scratch list reused across frames.
    pub tiles_scratch: Vec<PositionedTile<WindowId>>,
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

    // --- Primary Arena & Pure Layout Engine ---
    pub windows: SlotMap<WindowId, WindowCore>,
    pub layout: Layout<WindowId>,
    pub surface_to_window: AHashMap<ObjectId, WindowId>,
    pub popups: PopupManager,
    pub focused_window: Option<WindowId>,

    // --- Seat, Input, & Clipboard State ---
    #[expect(
        dead_code,
        reason = "Primary Seat handle retained for upcoming protocol extensions"
    )]
    pub seat: Seat<State>,
    pub keyboard: KeyboardHandle<State>,
    pub pointer: PointerHandle<State>,
    pub cursor_status: CursorImageStatus,
    pub dnd_icon: Option<WlSurface>,
    pub suppressed_keys: Vec<Keycode>,
    pub clipboard_suppression_counter: u32,
    pub spawned_children: Vec<Child>,

    // --- Output Arena ---
    pub outputs: SlotMap<OutputId, OutputRuntime>,

    // --- Smithay Wayland Protocol Globals ---
    pub protocols: WaylandProtocolStates,
}

impl CoreState {
    /// Non-blocking reaper for spawned child processes (`kitty` / `foot` / `weston-terminal`)
    /// preventing `<defunct>` zombie accumulation without extra threads or `unsafe`.
    pub fn reap_children(&mut self) {
        self.spawned_children
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }
}
