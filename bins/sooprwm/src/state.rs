use std::{path::PathBuf, process::Child, sync::Arc};

use ahash::AHashMap;
use slotmap::{SlotMap, SparseSecondaryMap};
use smithay::{
    backend::{
        input::Keycode,
        renderer::{
            damage::OutputDamageTracker, element::solid::SolidColorBuffer, gles::GlesRenderer,
        },
    },
    desktop::{LayerSurface as DesktopLayerSurface, PopupManager},
    input::{
        Seat,
        keyboard::{KeyboardHandle, XkbConfig},
        pointer::{CursorImageStatus, PointerHandle},
    },
    output::{Output, Scale},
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
        compositor::CompositorClientState,
        foreign_toplevel_list::ForeignToplevelHandle,
        security_context::SecurityContext,
        shell::xdg::ToplevelSurface,
    },
};
use soopr_config::{CompiledKeymap, ConfigWatcher, SooprConfig, ValidatedConfig};
use soopr_core::{
    geometry::{LogicalRect, OutputScale},
    id::{OutputId, WindowId, WorkspaceId},
    layout::{Layout, LayoutOp, PositionedWindow, WindowPlacement},
    rules::{DynamicRuleOverrides, RuleEngine},
};
use soopr_ipc::ThemeGpuUniforms;

use crate::{
    backend::{Backend, RedrawState, winit::schedule_winit_redraw},
    clock::CompositorClock,
    ipc_server::IpcServerState,
    protocols::{WaylandProtocolStates, layer::TrackedLayerSurface},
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

    /// Atomically swaps in a freshly parsed and pre-compiled [`ValidatedConfig`], updating layout
    /// metrics, output scales, XKB keyboard configuration, and dynamic window rules in $< 1\text{ ms}$.
    pub fn apply_validated_config(&mut self, validated: ValidatedConfig) {
        let kb_changed = self.core.config.input.kb_layout != validated.config.input.kb_layout
            || self.core.config.input.kb_variant != validated.config.input.kb_variant
            || self.core.config.input.kb_model != validated.config.input.kb_model
            || self.core.config.input.kb_options != validated.config.input.kb_options;
        let repeat_changed =
            self.core.config.input.repeat_delay_ms != validated.config.input.repeat_delay_ms
                || self.core.config.input.repeat_rate_hz != validated.config.input.repeat_rate_hz;

        self.core.config = validated.config;
        self.core.rules = validated.rules;
        self.core.keymap = validated.keymap;

        // 1. Update layout spacing/split parameters and recompute snapped grids across all workspaces.
        self.core.layout.apply(LayoutOp::UpdateParams {
            params: self.core.config.to_layout_params(),
        });

        // 2. Apply matching `[[output]]` scale/position overrides (including `"winit"` nested output).
        self.apply_configured_output_scales();
        let output_ids: Vec<OutputId> = self.core.outputs.keys().collect();
        for out_id in output_ids {
            self.rearrange_layers_for_output(out_id);
        }

        // 3. Update XKB layout/options and repeat rate if modified.
        if kb_changed {
            let cfg_ref = Arc::clone(&self.core.config);
            let inp = &cfg_ref.input;
            let xkb = XkbConfig {
                rules: "",
                model: &inp.kb_model,
                layout: &inp.kb_layout,
                variant: &inp.kb_variant,
                options: (!inp.kb_options.is_empty()).then(|| inp.kb_options.clone()),
            };
            let keyboard = self.core.keyboard.clone();
            match keyboard.set_xkb_config(self, xkb) {
                Ok(()) => {
                    self.core
                        .ipc
                        .mark_kb_layout_changed(inp.kb_layout.clone(), 0);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to apply updated XKB keyboard layout; keeping previous XKB state");
                }
            }
        }
        if repeat_changed {
            self.core.keyboard.change_repeat_info(
                self.core.config.input.repeat_rate_hz,
                self.core.config.input.repeat_delay_ms,
            );
        }

        // 4. Re-evaluate dynamic window rules (`opacity`, `blur`, `rounding`, `border_color`, etc.).
        self.core.rule_overrides.clear();
        for (win_id, win) in &self.core.windows {
            let dyn_rules = self.core.rules.evaluate_dynamic(&win.app_id, &win.title);
            if dyn_rules != DynamicRuleOverrides::default() {
                self.core.rule_overrides.insert(win_id, dyn_rules);
            }
        }

        let Backend::Winit(winit_backend) = &mut self.backend;
        winit_backend.full_redraw = 4;

        self.core.ipc.mark_outputs_dirty();
        self.core.ipc.mark_workspaces_dirty();
        self.sync_layout_and_focus();
    }

    /// Applies any matching `[[output]]` scale and position rules to active outputs.
    pub fn apply_configured_output_scales(&mut self) {
        let mut updates: Vec<(OutputId, LogicalRect, OutputScale)> = Vec::new();

        for (out_id, out_rt) in &mut self.core.outputs {
            let out_name = out_rt.output.name();
            let Some(cfg_entry) = self
                .core
                .config
                .output
                .iter()
                .rev()
                .find(|o| o.match_name == out_name || o.match_name == "*")
            else {
                continue;
            };

            let Some(mode) = out_rt.output.current_mode() else {
                continue;
            };
            let safe_scale = OutputScale::new(cfg_entry.scale);
            let loc = (cfg_entry.position[0], cfg_entry.position[1]).into();
            out_rt.output.change_current_state(
                None,
                None,
                Some(Scale::Fractional(safe_scale.as_f64())),
                Some(loc),
            );

            let logical_size = out_rt
                .output
                .current_transform()
                .transform_size(mode.size)
                .to_f64()
                .to_logical(safe_scale.as_f64());
            let rect = LogicalRect::new(
                f64::from(cfg_entry.position[0]),
                f64::from(cfg_entry.position[1]),
                logical_size.w,
                logical_size.h,
            );
            updates.push((out_id, rect, safe_scale));
        }

        for (id, logical_rect, scale) in updates {
            self.core.layout.apply(LayoutOp::UpdateOutput {
                id,
                logical_rect,
                scale,
            });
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
    Floating,
    Fullscreen { was_floating: bool },
}

impl From<WindowPlacement> for WindowMode {
    fn from(placement: WindowPlacement) -> Self {
        match placement {
            WindowPlacement::Tiled => Self::Tiled,
            WindowPlacement::Floating => Self::Floating,
            WindowPlacement::Fullscreen { was_floating } => Self::Fullscreen { was_floating },
        }
    }
}

/// Primary window arena record stored exactly once in `SlotMap<WindowId, WindowCore>`.
pub struct WindowCore {
    pub toplevel: ToplevelSurface,
    pub foreign_toplevel_handle: Option<ForeignToplevelHandle>,
    pub app_id: String,
    pub title: String,
    pub mode: WindowMode,
    pub workspace: Option<WorkspaceId>,
    pub is_mapped: bool,
    pub is_urgent: bool,
    pub is_modal_dialog: bool,
    pub pending_fullscreen_request: bool,
    pub is_resizing: bool,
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
    pub dpms_on: bool,
    /// Reusable single-quad buffer for `dim_special` backdrop behind scratchpad overlays (0 FBO).
    pub special_dim_buffer: SolidColorBuffer,
    /// Pre-allocated render element scratch list reused across frames (zero hot-path heap alloc).
    pub render_elements_scratch: Vec<SooprRenderElement<GlesRenderer>>,
    /// Pre-allocated visible-window scratch list reused across frames.
    pub windows_scratch: Vec<PositionedWindow<WindowId>>,
}

/// Core compositor state shared across Wayland protocol handlers and backend ticks.
pub struct CoreState {
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, State>,
    pub loop_signal: LoopSignal,
    pub clock: CompositorClock,
    pub wayland_socket_name: String,

    // --- Active Configuration, Rules, Keymap, & Watcher ---
    pub config_path: PathBuf,
    pub ephemeral_config_toml: Option<String>,
    pub config: Arc<SooprConfig>,
    pub rules: RuleEngine,
    pub keymap: CompiledKeymap,
    pub active_submap: String,
    #[expect(
        dead_code,
        reason = "Retained alive for the entire compositor lifetime so parent-dir hot-reload stays active"
    )]
    pub config_watcher: Option<ConfigWatcher>,
    pub active_theme: ThemeGpuUniforms,

    // --- Primary Arena, Subsystem Secondary Tables, & Pure Layout Engine ---
    pub windows: SlotMap<WindowId, WindowCore>,
    pub rule_overrides: SparseSecondaryMap<WindowId, DynamicRuleOverrides>,
    pub layout: Layout<WindowId>,
    pub surface_to_window: AHashMap<ObjectId, WindowId>,
    pub tracked_layers: AHashMap<ObjectId, TrackedLayerSurface>,
    pub focused_on_demand_layer: Option<DesktopLayerSurface>,
    pub popups: PopupManager,
    pub focused_window: Option<WindowId>,

    // --- Seat, Input, & Clipboard State ---
    #[expect(
        dead_code,
        reason = "Primary Seat handle retained alive for upcoming Wayland seat protocol extensions"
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

    // --- Non-Blocking NDJSON IPC Server (`$SOOPR_SOCKET`) ---
    pub ipc: IpcServerState,

    // --- Smithay Wayland Protocol Globals ---
    pub protocols: WaylandProtocolStates,
}

impl CoreState {
    /// Non-blocking reaper for spawned child processes preventing `<defunct>` zombie accumulation.
    pub fn reap_children(&mut self) {
        self.spawned_children
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }
}
