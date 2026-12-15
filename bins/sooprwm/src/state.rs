use std::{
    path::PathBuf,
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use ahash::AHashMap;
use slotmap::{SecondaryMap, SlotMap, SparseSecondaryMap};
use smallvec::SmallVec;
use smithay::{
    backend::{
        input::Keycode,
        renderer::{
            ErasedContextId,
            damage::OutputDamageTracker,
            element::{Id, solid::SolidColorBuffer},
            gles::GlesRenderer,
            utils::CommitCounter,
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
    utils::{Logical, Point, Rectangle, Size},
    wayland::{
        compositor::CompositorClientState, foreign_toplevel_list::ForeignToplevelHandle,
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor, security_context::SecurityContext,
        session_lock::LockSurface, shell::xdg::ToplevelSurface,
    },
};
use soopr_config::{
    CompiledKeymap, ConfigWatcher, SooprConfig, ValidatedConfig, truncate_match_subject,
    truncate_match_title,
};
use soopr_core::{
    animation::{
        AnimTrack, ClosingAnimTrack, CubicBezier, ThemeAnimPalette, ThemeColorAnim,
        WindowAnimTrack, WorkspaceSlideStyle, WorkspaceSlideTrack,
    },
    geometry::{LogicalRect, OutputScale},
    id::{OutputId, WindowId, WorkspaceId},
    layout::{Layout, LayoutOp, PositionedWindow, WindowPlacement, WorkspaceKind},
    rules::{DynamicRuleOverrides, RuleEngine},
};
use soopr_ipc::ThemeGpuUniforms;

use crate::{
    backend::{Backend, RedrawState, winit::schedule_winit_redraw},
    clock::CompositorClock,
    ipc_server::IpcServerState,
    protocols::{
        WaylandProtocolStates,
        capture::CaptureRuntimeState,
        layer::TrackedLayerSurface,
        session::{IdleRuntimeState, SessionLockRuntimeState},
    },
    render::{
        SooprRenderElement,
        blur::{CachedBlurElementIds, OutputBlurState},
        border::CachedBorderVisual,
        rounded::CachedSurfaceSnapshot,
        shaders::ShaderRegistry,
        shadow::CachedShadowVisual,
    },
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
            #[cfg(test)]
            Backend::Headless => {
                if let Some(rt) = self.core.outputs.get_mut(output_id) {
                    let _ = rt.redraw_state.queue_redraw(&self.core.loop_handle);
                }
            }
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
        self.core.clock.sync_live();
        let now = self.core.clock.now();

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
            #[cfg(test)]
            Backend::Headless => false,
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
            let dyn_rules = self.core.rules.evaluate_dynamic(
                truncate_match_subject(&win.app_id),
                truncate_match_title(&win.title),
            );
            if dyn_rules != DynamicRuleOverrides::default() {
                self.core.rule_overrides.insert(win_id, dyn_rules);
            }
        }

        // 5. Refresh theme backdrop, blur cache dirty state, and active animation policy (`[animations]`).
        let anims_cfg = &self.core.config.animations;
        let fade_dur = std::time::Duration::from_millis(u64::from(anims_cfg.fade.duration_ms));
        let fade_curve = CubicBezier::from_name_or_map(&anims_cfg.fade.curve, &anims_cfg.curves);
        let target_pal =
            theme_to_anim_palette(&self.core.active_theme, self.core.config.background_color);
        if anims_cfg.enabled && !fade_dur.is_zero() {
            self.core
                .theme_anim
                .retarget(target_pal, now, fade_dur, fade_curve);
        } else {
            self.core.theme_anim.snap_to(target_pal);
        }

        let dim_special_target = self.core.config.decoration.dim_special;
        let is_winit = matches!(self.backend, Backend::Winit(_));
        for (oid, out_rt) in &mut self.core.outputs {
            out_rt.blur_state.mark_xray_dirty();
            let spec_active = self.core.layout.is_special_active_on_output(oid);
            let target_dim = if spec_active { dim_special_target } else { 0.0 };
            if anims_cfg.enabled && !fade_dur.is_zero() {
                out_rt
                    .special_dim_anim
                    .retarget(target_dim, now, fade_dur, fade_curve);
            } else {
                out_rt.special_dim_anim.snap_to(target_dim);
                out_rt.workspace_anim = None;
            }
            if !is_winit {
                out_rt.damage_tracker = OutputDamageTracker::from_output(&out_rt.output);
            }
        }

        if !anims_cfg.enabled {
            self.core.closing_windows.clear();
        }

        if let Backend::Winit(winit_backend) = &mut self.backend {
            winit_backend.full_redraw = 4;
        }

        self.core.ipc.mark_outputs_dirty();
        self.core.ipc.mark_workspaces_dirty();
        self.sync_layout_and_focus();
    }

    /// Applies any workspace-affecting [`LayoutOp`] (`SwitchWorkspace`, `ToggleSpecialWorkspace`,
    /// `MoveWindowToWorkspace`) and triggers synchronized `WorkspaceSlideTrack` + `dim_special` animations.
    pub fn apply_workspace_layout_op_animated(&mut self, op: LayoutOp<WindowId>) {
        self.core.clock.sync_live();
        let now = self.core.clock.now();

        type MonitorWsSnapshot = (OutputId, WorkspaceId, Option<u8>, bool);
        let mut before: SmallVec<[MonitorWsSnapshot; 4]> = SmallVec::new();
        for (&out_id, mon) in &self.core.layout.monitors {
            let ws_num = self
                .core
                .layout
                .workspaces
                .get(mon.active_workspace)
                .and_then(|ws| match ws.kind {
                    WorkspaceKind::Regular(n) => Some(n),
                    WorkspaceKind::Special(_) => None,
                });
            let was_special = self.core.layout.is_special_active_on_output(out_id);
            before.push((out_id, mon.active_workspace, ws_num, was_special));
        }

        self.core.layout.apply(op);

        let anims_cfg = &self.core.config.animations;
        let ws_dur = std::time::Duration::from_millis(u64::from(anims_cfg.workspace.duration_ms));
        let ws_curve = CubicBezier::from_name_or_map(&anims_cfg.workspace.curve, &anims_cfg.curves);
        let ws_style = WorkspaceSlideStyle::parse(anims_cfg.workspace.style.as_deref());
        let fade_dur = std::time::Duration::from_millis(u64::from(anims_cfg.fade.duration_ms));
        let fade_curve = CubicBezier::from_name_or_map(&anims_cfg.fade.curve, &anims_cfg.curves);
        let dim_special = self.core.config.decoration.dim_special;

        for (out_id, old_ws, old_num, was_special) in before {
            let Some(mon) = self.core.layout.monitors.get(&out_id) else {
                continue;
            };
            let new_ws = mon.active_workspace;
            let now_special = self.core.layout.is_special_active_on_output(out_id);

            let Some(out_rt) = self.core.outputs.get_mut(out_id) else {
                continue;
            };

            if new_ws != old_ws {
                if anims_cfg.enabled && !ws_dur.is_zero() {
                    let new_num =
                        self.core
                            .layout
                            .workspaces
                            .get(new_ws)
                            .and_then(|ws| match ws.kind {
                                WorkspaceKind::Regular(n) => Some(n),
                                WorkspaceKind::Special(_) => None,
                            });
                    let dir = match (old_num, new_num) {
                        (Some(a), Some(b)) if b < a => -1.0,
                        _ => 1.0,
                    };
                    let span = match ws_style {
                        WorkspaceSlideStyle::SlideVertical => mon.logical_rect.height,
                        WorkspaceSlideStyle::SlideHorizontal | WorkspaceSlideStyle::Fade => {
                            mon.logical_rect.width
                        }
                    };
                    out_rt.workspace_anim = Some(WorkspaceSlideTrack::new(
                        old_ws, dir, span, now, ws_dur, ws_curve, ws_style,
                    ));
                } else {
                    out_rt.workspace_anim = None;
                }
            }

            if was_special != now_special {
                let target_dim = if now_special { dim_special } else { 0.0 };
                if anims_cfg.enabled && !fade_dur.is_zero() {
                    out_rt
                        .special_dim_anim
                        .retarget(target_dim, now, fade_dur, fade_curve);
                } else {
                    out_rt.special_dim_anim.snap_to(target_dim);
                }
            }
        }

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
            self.configure_lock_surface_for_output(id);
            self.refresh_output_capture_constraints(id);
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

/// Converts IPC `ThemeGpuUniforms` + configured fallback dark backdrop into an animatable GPU palette.
#[must_use]
pub fn theme_to_anim_palette(theme: &ThemeGpuUniforms, fallback_bg: [f32; 4]) -> ThemeAnimPalette {
    let backdrop = if theme.theme_name == "soopr-default-dark" {
        fallback_bg
    } else {
        theme.backdrop_srgb
    };
    ThemeAnimPalette {
        active_border_start: theme.active_border_start_srgb,
        active_border_end: theme.active_border_end_srgb,
        inactive_border: theme.inactive_border_srgb,
        urgent_border: theme.urgent_border_srgb,
        shadow_color: theme.shadow_color_srgb,
        backdrop,
    }
}

/// Persistent per-window visual shader & damage caches preserving stable IDs during idle frames.
#[derive(Debug, Default)]
pub struct WindowVisualState {
    pub border: CachedBorderVisual,
    pub shadow: CachedShadowVisual,
    pub blur_ids: CachedBlurElementIds,
    pub last_snapshot: Option<(ErasedContextId, CachedSurfaceSnapshot)>,
}

/// Transient closing-window snapshot & animation track rendered cleanly without FBO leaks.
#[derive(Debug, Clone)]
pub struct ClosingWindowVisual {
    pub id: Id,
    pub commit: CommitCounter,
    pub workspace: Option<WorkspaceId>,
    pub context_id: ErasedContextId,
    pub snapshot: CachedSurfaceSnapshot,
    pub track: ClosingAnimTrack,
    pub last_sampled: Option<(LogicalRect, f32)>,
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
    pub is_dragging: bool,
    pub render_rect: LogicalRect,
    pub last_acked_size: Option<Size<i32, Logical>>,
}

/// Runtime state per active output stored in the primary `SlotMap<OutputId, OutputRuntime>`.
pub struct OutputRuntime {
    pub output: Output,
    pub global: GlobalId,
    pub damage_tracker: OutputDamageTracker,
    pub redraw_state: RedrawState,
    pub dpms_on: bool,
    /// Active `ext-session-lock-v1` lock surface assigned to this output, if any (M5b).
    pub lock_surface: Option<LockSurface>,
    /// Reusable single-quad buffer for fail-closed session lock blackout backdrop (0 FBO, M5b).
    pub lock_backdrop_buffer: SolidColorBuffer,
    /// Reusable single-quad buffer for `dim_special` backdrop behind scratchpad overlays (0 FBO).
    pub special_dim_buffer: SolidColorBuffer,
    /// Pre-allocated render element scratch list reused across frames (zero hot-path heap alloc).
    pub render_elements_scratch: Vec<SooprRenderElement<GlesRenderer>>,
    /// Pre-allocated visible-window scratch list reused across frames.
    pub windows_scratch: Vec<PositionedWindow<WindowId>>,
    /// Pre-allocated outgoing-workspace window scratch list used during `workspace_slide`.
    pub outgoing_windows_scratch: Vec<PositionedWindow<WindowId>>,
    /// Per-output pre-allocated Dual Kawase pyramid & Xray wallpaper blur cache + `Smithay#1363` tracker.
    pub blur_state: OutputBlurState,
    /// Active workspace switch slide/fade track for this output, if any.
    pub workspace_anim: Option<WorkspaceSlideTrack>,
    /// Animated scratchpad backdrop dim opacity (`0.0..=dim_special`).
    pub special_dim_anim: AnimTrack<f32>,
    /// `true` during the last rendered frame whenever any track had pending progress.
    pub has_active_animations: bool,
    /// Prevents stacking multiple 33 ms animated-wallpaper throttle timers.
    pub xray_throttle_timer_armed: bool,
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
    pub theme_anim: ThemeColorAnim,
    pub shaders: ShaderRegistry,

    // --- Primary Arena, Subsystem Secondary Tables, & Pure Layout Engine ---
    pub windows: SlotMap<WindowId, WindowCore>,
    pub anim_tracks: SecondaryMap<WindowId, WindowAnimTrack>,
    pub window_visuals: SecondaryMap<WindowId, WindowVisualState>,
    pub rule_overrides: SparseSecondaryMap<WindowId, DynamicRuleOverrides>,
    pub blur_regions: SparseSecondaryMap<WindowId, SmallVec<[Rectangle<i32, Logical>; 8]>>,
    pub popup_blur_ids: AHashMap<ObjectId, CachedBlurElementIds>,
    pub closing_windows: Vec<ClosingWindowVisual>,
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

    // --- Session Lock, Idle Management & Screen-Capture Runtime (M5b) ---
    pub session_lock: SessionLockRuntimeState,
    pub idle: IdleRuntimeState,
    pub capture: CaptureRuntimeState,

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
impl State {
    /// Constructs a full in-memory headless [`State`] with a real `calloop::EventLoop` and
    /// `wayland_server::Display` for deterministic protocol & security integration testing.
    pub fn new_headless_for_test() -> Result<
        (
            smithay::reexports::calloop::EventLoop<'static, Self>,
            smithay::reexports::wayland_server::Display<Self>,
            Self,
        ),
        String,
    > {
        let validated = ValidatedConfig::default();
        let event_loop = smithay::reexports::calloop::EventLoop::<Self>::try_new()
            .map_err(|e| format!("EventLoop::try_new failed: {e}"))?;
        let loop_handle = event_loop.handle();
        let loop_signal = event_loop.get_signal();
        let display = smithay::reexports::wayland_server::Display::<Self>::new()
            .map_err(|e| format!("Display::new failed: {e}"))?;
        let display_handle = display.handle();

        let (protocols, initialized_seat) =
            WaylandProtocolStates::new(&display_handle, &loop_handle, &validated.config.input)?;
        let initial_theme = ThemeGpuUniforms::default();
        let initial_palette =
            theme_to_anim_palette(&initial_theme, validated.config.background_color);
        let layout = Layout::new(validated.config.to_layout_params());
        let sat_cfg =
            crate::xwayland::SatelliteConfig::system_default(String::from("wayland-test"));

        let state = Self {
            backend: Backend::Headless,
            core: CoreState {
                display_handle,
                loop_handle,
                loop_signal,
                clock: CompositorClock::new_mock(std::time::Duration::ZERO),
                wayland_socket_name: String::from("wayland-test"),
                config_path: PathBuf::new(),
                ephemeral_config_toml: None,
                config: validated.config,
                rules: validated.rules,
                keymap: validated.keymap,
                active_submap: String::from("default"),
                config_watcher: None,
                active_theme: initial_theme,
                theme_anim: ThemeColorAnim::settled(initial_palette),
                shaders: ShaderRegistry::default(),
                windows: SlotMap::with_key(),
                anim_tracks: SecondaryMap::new(),
                window_visuals: SecondaryMap::new(),
                rule_overrides: SparseSecondaryMap::new(),
                blur_regions: SparseSecondaryMap::new(),
                popup_blur_ids: AHashMap::new(),
                closing_windows: Vec::new(),
                layout,
                surface_to_window: AHashMap::new(),
                tracked_layers: AHashMap::new(),
                focused_on_demand_layer: None,
                popups: PopupManager::default(),
                focused_window: None,
                seat: initialized_seat.seat,
                keyboard: initialized_seat.keyboard,
                pointer: initialized_seat.pointer,
                touch: initialized_seat.touch,
                cursor_status: CursorImageStatus::default_named(),
                dnd_icon: None,
                suppressed_keys: Vec::new(),
                clipboard_suppression_counter: 0,
                clipboard_effective_changes: 0,
                last_host_pointer_pos: None,
                cursor_position_hint: None,
                active_shortcut_inhibitor: None,
                spawned_children: Vec::new(),
                outputs: SlotMap::with_key(),
                session_lock: SessionLockRuntimeState::default(),
                idle: IdleRuntimeState::default(),
                capture: CaptureRuntimeState::default(),
                xwayland_satellite: XWaylandSatelliteSupervisor::disabled(sat_cfg),
                ipc: IpcServerState::disabled_for_test(),
                protocols,
            },
        };

        Ok((event_loop, display, state))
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

    #[test]
    fn theme_palette_uses_config_background_for_default_dark_and_interpolates_smoothly() {
        use std::time::Duration;

        use soopr_core::animation::{ClockSource, CubicBezier, MockClock, ThemeColorAnim};
        use soopr_ipc::ThemeGpuUniforms;

        use super::theme_to_anim_palette;

        let config_bg = [0.07, 0.08, 0.11, 1.0];
        let default_theme = ThemeGpuUniforms::default();
        let pal_default = theme_to_anim_palette(&default_theme, config_bg);
        assert_eq!(pal_default.backdrop, config_bg);

        let custom_theme = ThemeGpuUniforms {
            theme_name: String::from("mocha-custom"),
            backdrop_srgb: [0.12, 0.12, 0.18, 1.0],
            ..default_theme
        };
        let pal_custom = theme_to_anim_palette(&custom_theme, config_bg);
        assert_eq!(pal_custom.backdrop, [0.12, 0.12, 0.18, 1.0]);

        let clock = MockClock::new(Duration::ZERO);
        let mut anim = ThemeColorAnim::settled(pal_default);
        anim.retarget(
            pal_custom,
            clock.now(),
            Duration::from_millis(150),
            CubicBezier::LINEAR,
        );
        clock.advance(Duration::from_millis(75));
        let mid = anim.tick(clock.now());
        let [mid_r, ..] = mid.backdrop;
        assert!(mid_r > 0.07 && mid_r < 0.12);
        clock.advance(Duration::from_millis(75));
        assert_eq!(anim.tick(clock.now()).backdrop, pal_custom.backdrop);
        assert!(anim.is_complete_at(clock.now()));
    }
}
