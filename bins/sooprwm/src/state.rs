use std::{
    path::PathBuf,
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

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
        touch::TouchHandle,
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
    utils::{Logical, Point, Size},
    wayland::{
        compositor::CompositorClientState, foreign_toplevel_list::ForeignToplevelHandle,
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor, security_context::SecurityContext,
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
    xwayland::XWaylandSatelliteSupervisor,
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
            Backend::Tty(_) => crate::backend::tty::kms::schedule_tty_redraw(self, output_id),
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
        let repeat_changed = self.core.config.input.repeat_delay_ms
            != validated.config.input.repeat_delay_ms
            || self.core.config.input.repeat_rate_hz != validated.config.input.repeat_rate_hz;

        self.core.config = validated.config;
        self.core.rules = validated.rules;
        self.core.keymap = validated.keymap;

        // 1. Update layout spacing/split parameters and recompute snapped grids across all workspaces.
        self.core.layout.apply(LayoutOp::UpdateParams {
            params: self.core.config.to_layout_params(),
        });

        // 2. Apply matching `[[output]]` mode/transform/scale/position overrides and `[input]` device properties.
        let is_tty = match &mut self.backend {
            Backend::Winit(_) => false,
            Backend::Tty(tty) => {
                tty.apply_input_config_to_all_devices(&self.core.config.input);
                true
            }
        };
        if is_tty {
            crate::backend::tty::kms::apply_tty_output_configs(self);
        } else {
            self.apply_configured_output_scales();
        }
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

        if let Backend::Winit(winit_backend) = &mut self.backend {
            winit_backend.full_redraw = 4;
        }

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
            let loc = cfg_entry.position.map(|[x, y]| (x, y).into());
            out_rt.output.change_current_state(
                None,
                None,
                Some(Scale::Fractional(safe_scale.as_f64())),
                loc,
            );

            let effective_loc = out_rt.output.current_location();
            let logical_size = out_rt
                .output
                .current_transform()
                .transform_size(mode.size)
                .to_f64()
                .to_logical(safe_scale.as_f64());
            let rect = LogicalRect::new(
                f64::from(effective_loc.x),
                f64::from(effective_loc.y),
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
    pub security_context: Option<SecurityContext>,
    /// Number of in-flight `linux-drm-syncobj-v1` `eventfd` blockers held by this client (capped at 64).
    pub active_syncobj_blockers: AtomicUsize,
}

impl ClientState {
    /// Hard per-client limit on active `linux-drm-syncobj-v1` blockers (`04_IMPLEMENTATION_PLAN.md` M4).
    pub const MAX_SYNCOBJ_BLOCKERS_PER_CLIENT: usize = 64;

    /// `true` for clients that entered through a `wp-security-context-v1` listener socket and
    /// therefore must never see privileged globals (data-control, IME, layer-shell, ...).
    #[must_use]
    pub const fn is_sandboxed(&self) -> bool {
        self.security_context.is_some()
    }

    /// Reserves one `linux-drm-syncobj-v1` blocker slot if under [`Self::MAX_SYNCOBJ_BLOCKERS_PER_CLIENT`].
    #[must_use]
    pub fn try_acquire_syncobj_blocker_slot(&self) -> bool {
        let mut cur = self.active_syncobj_blockers.load(Ordering::Acquire);
        while cur < Self::MAX_SYNCOBJ_BLOCKERS_PER_CLIENT {
            match self.active_syncobj_blockers.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
        false
    }

    /// Releases a previously acquired `linux-drm-syncobj-v1` blocker slot.
    pub fn release_syncobj_blocker_slot(&self) {
        let mut cur = self.active_syncobj_blockers.load(Ordering::Acquire);
        while cur > 0 {
            match self.active_syncobj_blockers.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }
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
    pub seat: Seat<State>,
    pub keyboard: KeyboardHandle<State>,
    pub pointer: PointerHandle<State>,
    pub touch: TouchHandle<State>,
    pub cursor_status: CursorImageStatus,
    pub dnd_icon: Option<WlSurface>,
    pub suppressed_keys: Vec<Keycode>,
    pub clipboard_suppression_counter: u32,
    /// Number of clipboard/primary selection changes that were *not* classified as echoes.
    pub clipboard_effective_changes: u64,
    /// Last absolute pointer position reported by the host (winit) used to derive relative deltas.
    pub last_host_pointer_pos: Option<Point<f64, Logical>>,
    /// `(surface, hint)` committed by a `zwp_locked_pointer_v1` client; consumed with `.take()`
    /// before every `ConstraintRemove` is processed (one-shot lock recursion guard).
    pub cursor_position_hint: Option<(WlSurface, Point<f64, Logical>)>,
    /// Shortcut inhibitor currently active for the keyboard-focused surface (focus-gated).
    pub active_shortcut_inhibitor: Option<KeyboardShortcutsInhibitor>,
    pub spawned_children: Vec<Child>,

    // --- Output Arena ---
    pub outputs: SlotMap<OutputId, OutputRuntime>,

    // --- Lazy `xwayland-satellite` Supervisor (0 processes until the first X11 client) ---
    pub xwayland_satellite: XWaylandSatelliteSupervisor,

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

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::ClientState;

    #[test]
    fn syncobj_blocker_cap_enforces_max_64_slots_per_client() {
        let client = ClientState::default();
        for _ in 0..ClientState::MAX_SYNCOBJ_BLOCKERS_PER_CLIENT {
            assert!(client.try_acquire_syncobj_blocker_slot());
        }
        assert_eq!(
            client.active_syncobj_blockers.load(Ordering::Acquire),
            ClientState::MAX_SYNCOBJ_BLOCKERS_PER_CLIENT
        );
        // 65th concurrent blocker must be rejected to prevent FD exhaustion.
        assert!(!client.try_acquire_syncobj_blocker_slot());

        client.release_syncobj_blocker_slot();
        assert_eq!(
            client.active_syncobj_blockers.load(Ordering::Acquire),
            ClientState::MAX_SYNCOBJ_BLOCKERS_PER_CLIENT - 1
        );
        assert!(client.try_acquire_syncobj_blocker_slot());
    }
}
