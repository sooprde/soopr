use std::{
    path::PathBuf,
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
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
        keyboard::{KeyboardHandle, KeyboardSource, XkbConfig},
        pointer::{CursorImageStatus, PointerHandle},
        touch::TouchHandle,
    },
    output::{Output, Scale},
    reexports::{
        calloop::{LoopHandle, LoopSignal},
        wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
        wayland_server::{
            DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason, GlobalId, ObjectId},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{IsAlive, Logical, Point, Rectangle, Size},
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
        AnimTrack, ClosingAnimTrack, CubicBezier, ThemeAnimPalette, ThemeColorAnim, WindowAnimTrack,
    },
    geometry::{LogicalRect, OutputScale},
    id::{OutputId, WindowId, WorkspaceId},
    layout::{Layout, LayoutOp, PositionedWindow, WindowPlacement},
    rules::{BlurMode, DynamicRuleOverrides, RuleEngine},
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
        blur::{BlurMaskSurfaceInfo, CachedBlurElementIds, OutputBlurState},
        border::CachedBorderVisual,
        rounded::{CachedSurfaceSnapshot, next_closing_element_id},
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

pub(crate) fn needs_animation_frame(active: bool, powered: bool, redraw: &RedrawState) -> bool {
    active && powered && matches!(redraw, RedrawState::Idle)
}

impl State {
    /// Both popup and layer roles can unmap before the wl_surface is destroyed.
    pub fn reap_unmapped_bar_surfaces(&mut self) {
        let gone: SmallVec<[_; 2]> = self
            .core
            .bar_surfaces
            .iter()
            .filter(|(id, visual)| {
                !visual.surface.alive()
                    || (matches!(
                        visual.layer,
                        ClosingLayer::Launcher(_) | ClosingLayer::ControlCenter(_)
                    ) && !self.core.tracked_layers.contains_key(*id))
                    || !crate::protocols::session::surface_has_committed_buffer(&visual.surface)
            })
            .map(|(id, visual)| (id.clone(), visual.output))
            .collect();
        for (id, output) in gone {
            self.core.unmap_bar_surface(&id);
            self.schedule_output_redraw(output);
        }
    }

    /// A transparent first frame may produce no damage and therefore no page flip.
    /// Only arm a fallback for outputs that have no queued frame or pending vblank.
    pub fn pace_animations(&mut self) {
        if self.core.closing_windows.is_empty() && self.core.close_timer.is_some() {
            self.core.arm_close_cleanup();
        }
        use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
        for (id, rt) in &self.core.outputs {
            if !needs_animation_frame(rt.has_active_animations, rt.dpms_on, &rt.redraw_state)
                || !self.core.animation_timers.insert(id)
            {
                continue;
            }
            let mhz = rt
                .output
                .current_mode()
                .map(|mode| mode.refresh)
                .filter(|rate| *rate > 0)
                .unwrap_or(60_000);
            let interval = Duration::from_secs_f64(1000. / f64::from(mhz));
            let timer = Timer::from_duration(interval);
            let added = self
                .core
                .loop_handle
                .insert_source(timer, move |_, (), state| {
                    state.core.animation_timers.remove(&id);
                    if state.core.outputs.get(id).is_some_and(|out| {
                        needs_animation_frame(
                            out.has_active_animations,
                            out.dpms_on,
                            &out.redraw_state,
                        )
                    }) {
                        state.schedule_output_redraw(id);
                    }
                    TimeoutAction::Drop
                });
            if added.is_err() {
                self.core.animation_timers.remove(&id);
            }
        }
    }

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
        // ApplyTheme and config reload both repaint every output.
        self.core
            .capture
            .cursors
            .configure(self.core.config.theme.cursor_size, &self.core.active_theme);
        let ids: Vec<OutputId> = self.core.outputs.keys().collect();
        for id in ids {
            self.schedule_output_redraw(id);
        }
    }

    /// Discard damage history before the next layout sync repaints the scene.
    pub(crate) fn mark_full_redraw(&mut self) {
        let is_winit = matches!(self.backend, Backend::Winit(_));
        if let Backend::Winit(winit) = &mut self.backend {
            winit.full_redraw = 4;
        }
        for output in self.core.outputs.values_mut() {
            output.blur_state.full_damage_pending = true;
            if !is_winit {
                output.damage_tracker = OutputDamageTracker::from_output(&output.output);
            }
        }
    }

    /// Atomically swaps in a freshly parsed and pre-compiled [`ValidatedConfig`], updating layout
    /// metrics, output scales, XKB keyboard configuration, and dynamic window rules in $< 1\text{ ms}$.
    pub fn apply_validated_config(&mut self, validated: ValidatedConfig) {
        self.cancel_media_repeat();
        self.core.clock.sync_live();
        let now = self.core.clock.animation_now();

        let kb_changed = self.core.config.input.kb_layout != validated.config.input.kb_layout
            || self.core.config.input.kb_variant != validated.config.input.kb_variant
            || self.core.config.input.kb_model != validated.config.input.kb_model
            || self.core.config.input.kb_options != validated.config.input.kb_options;
        let repeat_changed = self.core.config.input.repeat_delay_ms
            != validated.config.input.repeat_delay_ms
            || self.core.config.input.repeat_rate_hz != validated.config.input.repeat_rate_hz;

        if self.core.config.input.scroll_factor != validated.config.input.scroll_factor
            || self.core.config.input.natural_scroll != validated.config.input.natural_scroll
        {
            self.core.wheel_remainder = (0., 0.);
        }
        let cursor_changed =
            self.core.config.theme.cursor_size != validated.config.theme.cursor_size;
        if cursor_changed || !validated.config.input.shake_cursor {
            self.core.shake.cancel();
        }
        if self.core.config.workspace.default_mode != validated.config.workspace.default_mode {
            self.core.workspace_modes.refresh_pending = true;
        }
        self.sync_mode_osd();
        self.dock_changed(validated.config.dock.active());
        if !validated.config.osd.enabled {
            self.clear_osd();
        }
        let mut config = validated.config;
        self.core.performance.configure(&mut config);
        let previous = &self.core.config;
        let outputs_changed = previous.output != config.output;
        if previous.performance != config.performance
            || previous.decoration.blur != config.decoration.blur
            || previous.background_color != config.background_color
            || previous.theme != config.theme
        {
            for output in self.core.outputs.values_mut() {
                output.blur_state.invalidate_profile();
            }
        }
        if !config.appearance.activate_linux_watermark {
            self.core.native.clear_watermark();
        }
        let retime = previous.animations.duration_scale != config.animations.duration_scale
            || previous.animations.enabled != config.animations.enabled;
        self.core.config = config;
        self.core.sync_motion_scale();
        self.core.rules = validated.rules;
        self.core.placement_rules = validated.placement_rules;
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
        if outputs_changed {
            if is_tty {
                crate::backend::tty::kms::apply_tty_output_configs(self);
            } else {
                self.apply_configured_output_scales();
            }
            let output_ids: Vec<OutputId> = self.core.outputs.keys().collect();
            for out_id in output_ids {
                self.rearrange_layers_for_output(out_id);
            }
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
            // Rebuilding XKB resets locks. Preserve the user's live toggle.
            let numlock = keyboard.led_state().num == Some(true);
            match keyboard.set_xkb_config(self, xkb) {
                Ok(()) => {
                    if numlock {
                        self.enable_numlock();
                    }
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
            self.publish_keyboard_repeat();
        }

        // 4. Re-evaluate dynamic window rules (`opacity`, `blur`, `rounding`, `border_color`, etc.).
        self.core.rule_overrides.clear();
        let mut changed_frames = Vec::new();
        for (win_id, win) in &mut self.core.windows {
            let previous_frame = win.frame_mode();
            win.decoration_rule = crate::shell::decorations::rule_mode(
                &self.core.placement_rules,
                &win.app_id,
                &win.title,
            );
            if previous_frame != win.frame_mode() {
                changed_frames.push(win_id);
            }
            let dyn_rules = self.core.rules.evaluate_dynamic(
                truncate_match_subject(&win.app_id),
                truncate_match_title(&win.title),
            );
            if dyn_rules != DynamicRuleOverrides::default() {
                self.core.rule_overrides.insert(win_id, dyn_rules);
            }
        }

        for id in changed_frames {
            self.core.refresh_floating_constraints(id);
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
        for (oid, out_rt) in &mut self.core.outputs {
            let spec_active = self.core.layout.is_special_active_on_output(oid);
            let target_dim = if spec_active { dim_special_target } else { 0.0 };
            if anims_cfg.enabled && !fade_dur.is_zero() {
                out_rt
                    .special_dim_anim
                    .retarget(target_dim, now, fade_dur, fade_curve);
            } else {
                out_rt.special_dim_anim.snap_to(target_dim);
            }
            if !anims_cfg.enabled || anims_cfg.workspace.duration_ms == 0 {
                out_rt.workspace_anim = None;
            }
        }

        if BarMotion::Retract.duration(anims_cfg).is_zero() {
            self.core.closing_windows.clear();
            for visual in self.core.bar_surfaces.values_mut() {
                visual.last_frame = None;
            }
        }

        if retime {
            self.retime_osd();
        }
        if retime || self.core.closing_windows.is_empty() {
            self.core.arm_close_cleanup();
        }
        self.mark_full_redraw();
        self.core.ipc.mark_outputs_dirty();
        self.core.ipc.mark_workspaces_dirty();
        self.sync_layout_and_focus();
        if cursor_changed {
            self.schedule_all_outputs_redraw();
            if !cfg!(test) {
                sync_cursor_size(self.core.config.theme.cursor_size);
            }
        }
    }

    /// Applies any workspace-affecting [`LayoutOp`] (`SwitchWorkspace`, `ToggleSpecialWorkspace`,
    /// `MoveWindowToWorkspace`) and triggers synchronized workspace slides + `dim_special` animations.
    pub fn apply_workspace_layout_op_animated(&mut self, op: LayoutOp<WindowId>) {
        if dismisses_launcher(&op) {
            self.core.dismiss_launcher();
        }
        self.core.clock.sync_live();
        let now = self.core.clock.animation_now();

        self.core.sync_workspace_slides();
        let before: SmallVec<[_; 4]> = self
            .core
            .layout
            .monitors
            .keys()
            .map(|&id| (id, self.core.layout.is_special_active_on_output(id)))
            .collect();

        self.core.apply_preserving_fullscreen(op);

        let anims_cfg = &self.core.config.animations;
        let fade_dur = std::time::Duration::from_millis(u64::from(anims_cfg.fade.duration_ms));
        let fade_curve = CubicBezier::from_name_or_map(&anims_cfg.fade.curve, &anims_cfg.curves);
        let dim_special = self.core.config.decoration.dim_special;

        for (out_id, was_special) in before {
            let now_special = self.core.layout.is_special_active_on_output(out_id);
            let Some(out_rt) = self.core.outputs.get_mut(out_id) else {
                continue;
            };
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

// Never mutate the compositor process environment after threads have started.
// Direct set-config/reload also needs to notify clients without a theme reload.
fn sync_cursor_size(size: Option<u32>) {
    let size = crate::render::cursor_size(size).to_string();
    let _ = std::thread::Builder::new()
        .name("cursor-settings".into())
        .spawn(move || {
            for result in [
                std::process::Command::new("gsettings")
                    .args(["set", "org.gnome.desktop.interface", "cursor-size", &size])
                    .output(),
                std::process::Command::new("dbus-update-activation-environment")
                    .args(["--systemd", "XCURSOR_SIZE"])
                    .env("XCURSOR_SIZE", &size)
                    .output(),
            ] {
                if !result.is_ok_and(|out| out.status.success()) {
                    tracing::warn!("Could not publish cursor size to the desktop session");
                }
            }
        });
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

/// Use the ordinary geometry and opacity tracks so the renderer, input and
/// unmap paths all sample the same transform. The anchor itself stays fixed.
#[derive(Clone, Copy)]
pub enum BarMotion {
    Open,
    Retract,
}

fn dismisses_launcher(op: &LayoutOp<WindowId>) -> bool {
    matches!(
        op,
        LayoutOp::SwitchWorkspace { .. }
            | LayoutOp::ToggleSpecialWorkspace { .. }
            | LayoutOp::MoveWindowToWorkspace { follow: true, .. }
    )
}

/// Sample a fullscreen overlay without changing its geometry. Clear the
/// start time at rest so a steady launcher never requests another frame.
pub fn launcher_opacity(opened: &mut Option<Duration>, now: Duration, duration: Duration) -> f32 {
    if let Some(start) = *opened
        && now.saturating_sub(start) < duration
    {
        let t = now.saturating_sub(start).as_secs_f32() / duration.as_secs_f32();
        return t * t * (3. - 2. * t);
    }
    *opened = None;
    1.
}

impl BarMotion {
    /// Freeze the trigger at map time. A keyboard launch can leave the pointer
    /// on another monitor, so fall back to the corresponding end of this bar.
    pub fn pivot(
        bar: LogicalRect,
        target: LogicalRect,
        pointer: Point<f64, Logical>,
        anchor: soopr_config::schema::WindowAnchor,
    ) -> Point<f64, Logical> {
        use soopr_config::schema::WindowAnchor;
        if bar.height > bar.width {
            if anchor == WindowAnchor::TopLeft {
                return (0., 0.).into();
            }
            return (0., (pointer.y - target.y).clamp(0., target.height.max(0.))).into();
        }
        let width = target.width.max(0.);
        let inset = 16_f64.min(width * 0.5);
        let x = if (bar.x..=bar.x + bar.width).contains(&pointer.x)
            && (bar.y..=bar.y + bar.height + 24.).contains(&pointer.y)
        {
            pointer.x - target.x
        } else {
            match anchor {
                WindowAnchor::TopLeft => 24.,
                WindowAnchor::TopRight => width - 24.,
                WindowAnchor::TopCursor => width * 0.5,
            }
        };
        (x.clamp(inset, width - inset), 0.).into()
    }

    pub fn compact(self, rect: LogicalRect, pivot: Point<f64, Logical>) -> LogicalRect {
        // The pivot lies on the seam, keeping that edge fixed throughout the spring.
        let (sx, sy) = match self {
            Self::Open => (0.38, 0.28),
            Self::Retract => (0.36, 0.26),
        };
        LogicalRect::new(
            rect.x + pivot.x * (1. - sx),
            rect.y + pivot.y * (1. - sy),
            rect.width * sx,
            rect.height * sy,
        )
    }

    /// The target can change during a GTK allocation. Keep the original start time.
    pub fn sample_open(
        opened: &mut Option<Duration>,
        target: LogicalRect,
        pivot: Point<f64, Logical>,
        now: Duration,
        duration: Duration,
    ) -> (LogicalRect, f32) {
        if let Some(start) = *opened
            && now.saturating_sub(start) < duration
        {
            Self::Open
                .track(
                    target,
                    Self::Open.compact(target, pivot),
                    1.,
                    start,
                    duration,
                )
                .tick(now)
        } else {
            *opened = None;
            (target, 1.)
        }
    }

    pub fn duration(self, cfg: &soopr_config::schema::AnimationsConfig) -> Duration {
        if !cfg.enabled {
            return Duration::ZERO;
        }
        // The longer travel needs more time than normal window pop-in.
        let (ms, factor) = match self {
            Self::Open => (cfg.window_open.duration_ms, 320. / 220.),
            Self::Retract => (cfg.window_close.duration_ms, 240. / 160.),
        };
        Duration::from_millis(u64::from(ms)).mul_f64(factor)
    }

    pub fn track(
        self,
        rect: LogicalRect,
        compact: LogicalRect,
        alpha: f32,
        now: Duration,
        duration: Duration,
    ) -> ClosingAnimTrack {
        let (from, to, a, b, curve) = match self {
            Self::Open => (
                compact,
                rect,
                0.,
                alpha,
                CubicBezier::new(0.18, 0.91, 0.26, 1.08),
            ),
            Self::Retract => (
                rect,
                compact,
                alpha,
                0.,
                CubicBezier::new(0.36, 0., 0.58, 1.),
            ),
        };
        let mut track = ClosingAnimTrack {
            rect: AnimTrack::settled(from),
            opacity: AnimTrack::settled(a),
        };
        track.rect.retarget(to, now, duration, curve);
        let fade = match self {
            Self::Retract if rect == compact => CubicBezier::new(1. / 3., 0., 2. / 3., 1.),
            Self::Open => CubicBezier::new(0.25, 0.7, 0.35, 1.),
            Self::Retract => CubicBezier::new(0.4, 0., 0.7, 0.65),
        };
        track.opacity.retarget(b, now, duration, fade);
        track
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosingLayer {
    Launcher(OutputId),
    Overlay(WorkspaceId),
    Workspace(WorkspaceId),
    Anchored(WorkspaceId),
    Waybar(OutputId),
    ControlCenter(OutputId),
}

#[derive(Debug)]
pub struct BarEffects {
    pub header: Option<crate::render::HeaderBuffer>,
    pub fillets: Option<Box<crate::render::native::Fillets>>,
    pub blur: BlurMode,
    pub mask: Option<BlurMaskSurfaceInfo>,
    pub regions: Option<SmallVec<[Rectangle<i32, Logical>; 8]>>,
    pub shadow: Option<(CachedShadowVisual, bool)>,
    pub blur_ids: CachedBlurElementIds,
}

pub struct BarSurface {
    pub pivot: Point<f64, Logical>,
    pub target: LogicalRect,
    pub layer: ClosingLayer,
    pub surface: WlSurface,
    pub output: OutputId,
    pub opened: Option<Duration>,
    pub initial_alpha: f32,
    pub last_frame: Option<(LogicalRect, f32, ErasedContextId, CachedSurfaceSnapshot)>,
    pub effects: BarEffects,
}

#[derive(Debug)]
pub struct AnchoredEffects {
    pub overlay: bool,
    pub compact: LogicalRect,
    pub shadow: bool,
    pub focused: bool,
}

/// Persistent per-window visual shader & damage caches preserving stable IDs during idle frames.
#[derive(Debug, Default)]
pub struct WindowVisualState {
    pub fillets: Option<Box<crate::render::native::Fillets>>,
    pub opening_started: bool,
    pub border: CachedBorderVisual,
    pub header: Option<crate::render::HeaderBuffer>,
    pub shadow: CachedShadowVisual,
    pub blur_ids: CachedBlurElementIds,
    pub anchored: Option<AnchoredEffects>,
    pub popup_mask: Option<BlurMaskSurfaceInfo>,
    pub closing_blur: Option<BlurMode>,
    pub shadow_focus: Option<bool>,
    pub last_snapshot: Option<(ErasedContextId, CachedSurfaceSnapshot)>,
}

impl CoreState {
    pub fn sync_motion_scale(&mut self) {
        use crate::input::shake::{FALL, RISE};
        let animations = &self.config.animations;
        self.clock.set_scale(animations.duration_scale);
        let (rise, fall) = if animations.enabled {
            (
                self.clock.wall_duration(RISE),
                self.clock.wall_duration(FALL),
            )
        } else {
            (Duration::ZERO, Duration::ZERO)
        };
        self.shake.retime(self.clock.now(), rise, fall);
    }

    // A new panel replaces any retracting panel immediately. Keep unrelated
    // animations (including floating windows and Waybar tooltips) intact.
    pub fn clear_retracting_panels(&mut self) {
        self.closing_windows.retain(|animation| {
            !matches!(
                animation.frame.layer,
                ClosingLayer::ControlCenter(_) | ClosingLayer::Anchored(_)
            )
        });
        self.arm_close_cleanup();
    }

    pub fn enqueue_close(
        &mut self,
        window: Option<WindowId>,
        layer: ClosingLayer,
        context_id: ErasedContextId,
        snapshot: CachedSurfaceSnapshot,
        track: ClosingAnimTrack,
        effects: Option<BarEffects>,
    ) {
        if self.closing_windows.len() >= 32 {
            self.closing_windows.remove(0);
        }
        self.closing_windows.push(ClosingAnimation {
            track,
            frame: ClosingWindowVisual {
                window,
                id: next_closing_element_id(),
                commit: CommitCounter::default(),
                layer,
                context_id,
                snapshot,
                effects: effects.map(Box::new),
                last_sampled: None,
            },
        });
        self.arm_close_cleanup();
    }

    // Hidden workspaces and DPMS can stop frames. Retain one wakeup for the
    // nearest snapshot expiry, rescheduled on a speed change or reversal.
    pub fn arm_close_cleanup(&mut self) {
        use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
        if let Some(token) = self.close_timer.take() {
            self.loop_handle.remove(token);
        }
        let now = self.clock.animation_now();
        ClosingAnimation::prune(&mut self.closing_windows, now);
        let Some(wait) = self
            .closing_windows
            .iter()
            .map(|c| {
                c.track
                    .rect
                    .remaining(now)
                    .max(c.track.opacity.remaining(now))
            })
            .min()
        else {
            return;
        };
        self.close_timer = self
            .loop_handle
            .insert_source(
                Timer::from_duration(self.clock.wall_duration(wait)),
                |_, (), state| {
                    state.core.close_timer = None;
                    state.core.clock.sync_live();
                    state.core.arm_close_cleanup();
                    TimeoutAction::Drop
                },
            )
            .ok();
    }

    /// Only the launcher receives closed. Workspace members remain mapped
    /// and continue to participate in the regular slide and focus policy.
    pub fn dismiss_launcher(&self) -> bool {
        let mut dismissed = false;
        for tracked in self.tracked_layers.values() {
            if tracked.is_mapped && tracked.desktop_layer.namespace() == "soopr-launcher" {
                tracked.desktop_layer.layer_surface().send_close();
                dismissed = true;
            }
        }
        for (_, win) in &self.windows {
            if win.is_mapped && win.is_overlay() {
                win.toplevel.send_close();
                dismissed = true;
            }
        }
        dismissed
    }

    pub fn unmap_bar_surface(&mut self, id: &ObjectId) {
        self.popup_blur_ids.remove(id);
        let Some(visual) = self.bar_surfaces.remove(id) else {
            return;
        };
        let duration = BarMotion::Retract.duration(&self.config.animations);
        if !duration.is_zero()
            && let Some((rect, alpha, context, snapshot)) = visual.last_frame
            && alpha > 0.001
        {
            self.clock.sync_live();
            let compact = if matches!(visual.layer, ClosingLayer::Launcher(_)) {
                rect
            } else {
                BarMotion::Retract.compact(visual.target, visual.pivot)
            };
            let track = BarMotion::Retract.track(
                rect,
                compact,
                alpha,
                self.clock.animation_now(),
                duration,
            );
            self.enqueue_close(
                None,
                visual.layer,
                context,
                snapshot,
                track,
                Some(visual.effects),
            );
        }
    }
}

pub struct ClosingAnimation<T = ClosingWindowVisual> {
    pub track: ClosingAnimTrack,
    pub frame: T,
}

impl<T> ClosingAnimation<T> {
    pub fn prune(queue: &mut Vec<Self>, now: Duration) {
        queue.retain(|entry| !entry.track.is_complete_at(now));
    }
}

/// Transient closing-window snapshot & animation track rendered cleanly without FBO leaks.
#[derive(Debug)]
pub struct ClosingWindowVisual {
    pub window: Option<WindowId>,
    pub id: Id,
    pub commit: CommitCounter,
    pub layer: ClosingLayer,
    pub effects: Option<Box<BarEffects>>,
    pub context_id: ErasedContextId,
    pub snapshot: CachedSurfaceSnapshot,
    pub last_sampled: Option<(LogicalRect, f32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderAction {
    Drag,
    Minimize,
    ToggleMaximize,
    Close,
}

#[derive(Debug, Clone, Copy)]
pub enum HeaderPress {
    Control(u32),
    PendingDrag(WindowId, smithay::utils::Serial),
}

#[derive(Clone, Copy)]
pub struct HeaderClick {
    pub window: WindowId,
    pub time_ms: u32,
    pub pos: Point<f64, Logical>,
}

impl HeaderClick {
    pub fn follows(self, previous: Option<Self>) -> bool {
        previous.is_some_and(|prev| {
            let delta = self.pos - prev.pos;
            self.window == prev.window
                && self.time_ms.wrapping_sub(prev.time_ms) <= 400
                && delta.x.hypot(delta.y) <= 5.
        })
    }
}

/// The layout rectangle includes the frame. All Wayland surface origins start below it.
pub const HEADER_HEIGHT: i32 = 28;

pub fn header_height(decoration: Option<DecorationMode>, placement: WindowPlacement) -> i32 {
    if decoration == Some(DecorationMode::ServerSide) && placement == WindowPlacement::Floating {
        HEADER_HEIGHT
    } else {
        0
    }
}

/// Large GTK minimum sizes can put the right edge beyond the output.
/// Keep the buttons reachable without resizing the client's content.
pub fn visible_header(mut rect: LogicalRect, output_right: f64) -> LogicalRect {
    rect.width = rect.width.min(output_right - rect.x).max(0.);
    rect
}

pub fn header_button_radius(width: f64) -> f64 {
    (width / 6.).min(9.5)
}

pub fn header_buttons(width: f64) -> [(HeaderAction, f64); 3] {
    let step = (width / 3.).min(25.);
    let right = width - (step / 2. + 4.).min(width / 6.);
    [
        (HeaderAction::Minimize, right - 2. * step),
        (HeaderAction::ToggleMaximize, right - step),
        (HeaderAction::Close, right),
    ]
}

impl WindowCore {
    pub fn is_overlay(&self) -> bool {
        // GTK's in-process file chooser shares the program name and may
        // have no XDG parent when the actual launcher is a layer surface.
        !self.is_modal_dialog && self.parent.is_none() && self.app_id == "soopr-launcher"
    }

    pub fn entrance(
        &self,
        motion: BarMotion,
        bar: LogicalRect,
        target: LogicalRect,
    ) -> Option<LogicalRect> {
        if self.is_overlay() {
            return Some(target);
        }
        self.bar_start(motion, bar, target)
    }

    pub fn bar_start(
        &self,
        motion: BarMotion,
        bar: LogicalRect,
        target: LogicalRect,
    ) -> Option<LogicalRect> {
        let (anchor, x) = self.top_anchor?;
        let pivot = BarMotion::pivot(bar, target, (x, self.trigger_y).into(), anchor);
        Some(motion.compact(target, pivot))
    }

    pub fn frame_mode(&self) -> Option<DecorationMode> {
        if self.is_overlay()
            || self.top_anchor.is_some()
            || crate::protocols::xdg::is_search_panel(&self.app_id)
        {
            return None;
        }
        Some(
            self.decoration
                .frame_mode(&self.app_id, self.decoration_rule),
        )
    }

    pub fn header_height(&self, placement: WindowPlacement) -> i32 {
        header_height(self.frame_mode(), placement)
    }

    pub fn client_size(
        &self,
        placement: WindowPlacement,
        (w, h): (i32, i32),
    ) -> Size<i32, Logical> {
        (w, (h - self.header_height(placement)).max(1)).into()
    }
}

/// Reversible animation. Time starts at the first rendered frame.
#[derive(Debug, Default)]
pub struct Reveal {
    track: Option<AnimTrack<f32>>,
}

impl Reveal {
    pub fn sample(&mut self, show: bool, now: Duration, duration: Duration) -> (f32, bool) {
        if self.track.is_none() && !show {
            return (0., false);
        }
        let target = if show { 1. } else { 0. };
        let track = self.track.get_or_insert_with(|| AnimTrack::settled(0.));
        if track.target() != target || duration.is_zero() {
            let distance = (target - track.value_at(now)).abs();
            track.retarget(
                target,
                now,
                duration.mul_f64(f64::from(distance)),
                CubicBezier::new(0.25, 0.85, 0.30, 1.),
            );
        }
        let value = track.tick(now);
        let moving = !track.is_complete_at(now);
        if !show && !moving {
            self.track = None;
        }
        (value, moving)
    }
}

#[derive(Default)]
pub struct EdgeHandle {
    pub output: Option<OutputId>,
    pub shown: bool,
    pub center: f64,
    pub reveal: Reveal,
    pub width: f64,
    pub paint: Option<crate::render::EdgePaint>,
    pub blur: CachedBlurElementIds,
}

impl EdgeHandle {
    pub fn motion(&mut self, id: OutputId, distance: f64, y: f64, height: f64, top: f64) {
        self.shown = y >= top
            && y < height - 12.
            && height >= top + 76.
            && distance >= 0.
            && (distance <= 2. || (self.output == Some(id) && self.shown && distance < 48.));
        if self.shown {
            self.output = Some(id);
            self.center = y.clamp(top + 32., height - 44.);
        }
    }

    pub fn hit(&self, id: OutputId, distance: f64, y: f64) -> bool {
        let dy = ((y - self.center).abs() - 8.).max(0.);
        let dx = distance + 24. - self.width;
        self.shown && self.output == Some(id) && distance >= 0. && dx * dx + dy * dy <= 576.
    }
}

/// Primary window arena record stored exactly once in `SlotMap<WindowId, WindowCore>`.
pub struct WindowCore {
    pub toplevel: ToplevelSurface,
    pub decoration: crate::shell::decorations::Decoration,
    pub decoration_rule: Option<DecorationMode>,
    /// Last mode sent on this xdg-decoration object, including unacked configures.
    pub last_sent_decoration: Option<DecorationMode>,
    pub foreign_toplevel_handle: Option<ForeignToplevelHandle>,
    pub app_id: String,
    pub title: String,
    pub mode: WindowMode,
    pub tier: soopr_config::schema::WindowTier,
    pub parent: Option<WindowId>,
    /// Unsnapped output-local geometry survives detachment and output changes.
    pub saved_floating_rect: Option<LogicalRect>,
    pub sticky: bool,
    pub always_on_top: bool,
    pub snap: Option<soopr_ipc::SnapTarget>,
    pub is_maximized: bool,
    pub restore_tiled: bool,
    /// Anchor and desktop pointer sampled once at map, never on hover.
    pub top_anchor: Option<(soopr_config::schema::WindowAnchor, f64)>,
    pub trigger_y: f64,
    pub applied_workspace_mode: Option<soopr_ipc::WorkspaceMode>,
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
    /// Active workspace switch horizontal slide for this output, if any.
    pub workspace_anim: Option<crate::workspace::WorkspaceSlide>,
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
    /// Match our atomic settings write once, so its watcher echo does not undo
    /// session-only choices such as a live performance tier.
    pub pending_config_write: Option<Arc<SooprConfig>>,
    pub night_light: crate::render::night_light::NightLight,
    pub performance: crate::performance::Performance,
    pub sysmon: crate::sysmon::History,
    pub config: Arc<SooprConfig>,
    pub rules: RuleEngine,
    pub placement_rules: Vec<soopr_config::schema::PlacementRule>,
    pub keymap: CompiledKeymap,
    pub active_submap: String,
    pub config_watcher: Option<ConfigWatcher>,
    pub active_theme: ThemeGpuUniforms,
    pub wallpaper_accent: Option<[u8; 3]>,
    pub theme_anim: ThemeColorAnim,
    pub shaders: ShaderRegistry,

    // --- Primary Arena, Subsystem Secondary Tables, & Pure Layout Engine ---
    pub windows: SlotMap<WindowId, WindowCore>,
    /// Insertion order defines "latest". Metadata stays live in the window arena.
    pub minimized: indexmap::IndexMap<WindowId, crate::workspace::MinimizedWindow>,
    pub anim_tracks: SecondaryMap<WindowId, WindowAnimTrack>,
    pub window_visuals: SecondaryMap<WindowId, WindowVisualState>,
    pub rule_overrides: SparseSecondaryMap<WindowId, DynamicRuleOverrides>,
    pub blur_regions: SparseSecondaryMap<WindowId, SmallVec<[Rectangle<i32, Logical>; 8]>>,
    pub popup_blur_ids: AHashMap<ObjectId, CachedBlurElementIds>,
    pub animation_timers: ahash::AHashSet<OutputId>,
    pub bar_surfaces: AHashMap<ObjectId, BarSurface>,
    pub closing_windows: Vec<ClosingAnimation>,
    pub close_timer: Option<calloop::RegistrationToken>,
    pub layout: Layout<WindowId>,
    pub workspace_modes: crate::workspace::WorkspaceModesState,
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
    pub(crate) wheel_remainder: (f64, f64),
    pub(crate) shake: crate::input::shake::Shake,
    pub cursor_status: CursorImageStatus,
    pub edge: EdgeHandle,
    pub dock: crate::shell::dock::Dock,
    pub icons: crate::shell::icons::Icons,
    pub osd: crate::shell::osd::Osd,
    pub native: crate::render::native::Native,

    pub resize_edge: Option<soopr_core::geometry::ResizeEdge>,
    pub pending_resize: Option<crate::input::resize::PendingResize>,
    pub snap_preview: Option<crate::workspace::snap::Preview>,
    pub preview_visual: crate::render::PreviewVisual,
    pub logo_hover: Option<ObjectId>,
    pub header_hover: Option<(WindowId, HeaderAction)>,
    pub header_button: Option<HeaderPress>,
    pub last_header_click: Option<HeaderClick>,
    pub dnd_icon: Option<WlSurface>,
    pub suppressed_keys: Vec<Keycode>,
    pub keyboard_sources: AHashMap<String, KeyboardSource>,
    pub shortcut_keys: Vec<Keycode>,
    pub media_repeat: Option<(Keycode, calloop::RegistrationToken)>,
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
    pub greeter: Option<crate::greeter::Greeter>,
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

        let mut state = Self {
            backend: Backend::Headless,
            core: CoreState {
                display_handle,
                loop_handle,
                loop_signal,
                clock: CompositorClock::new_mock(std::time::Duration::ZERO),
                wayland_socket_name: String::from("wayland-test"),
                config_path: PathBuf::new(),
                ephemeral_config_toml: None,
                pending_config_write: None,
                night_light: Default::default(),
                performance: Default::default(),
                sysmon: Default::default(),
                config: validated.config,
                rules: validated.rules,
                placement_rules: validated.placement_rules,
                keymap: validated.keymap,
                active_submap: String::from("default"),
                config_watcher: None,
                active_theme: initial_theme,
                wallpaper_accent: None,
                theme_anim: ThemeColorAnim::settled(initial_palette),
                shaders: ShaderRegistry::default(),
                windows: SlotMap::with_key(),
                minimized: Default::default(),
                anim_tracks: SecondaryMap::new(),
                window_visuals: SecondaryMap::new(),
                rule_overrides: SparseSecondaryMap::new(),
                blur_regions: SparseSecondaryMap::new(),
                popup_blur_ids: AHashMap::new(),
                animation_timers: Default::default(),
                bar_surfaces: AHashMap::new(),
                close_timer: None,
                closing_windows: Vec::new(),
                layout,
                workspace_modes: Default::default(),
                surface_to_window: AHashMap::new(),
                tracked_layers: AHashMap::new(),
                focused_on_demand_layer: None,
                popups: PopupManager::default(),
                focused_window: None,
                seat: initialized_seat.seat,
                keyboard: initialized_seat.keyboard,
                pointer: initialized_seat.pointer,
                touch: initialized_seat.touch,
                wheel_remainder: (0., 0.),
                shake: Default::default(),
                cursor_status: CursorImageStatus::default_named(),
                edge: Default::default(),
                dock: Default::default(),
                osd: Default::default(),
                icons: Default::default(),
                native: Default::default(),
                resize_edge: None,
                pending_resize: None,
                snap_preview: None,
                preview_visual: Default::default(),
                logo_hover: None,
                header_hover: None,
                header_button: None,
                last_header_click: None,
                dnd_icon: None,
                suppressed_keys: Vec::new(),
                keyboard_sources: AHashMap::new(),
                shortcut_keys: Vec::new(),
                media_repeat: None,
                clipboard_suppression_counter: 0,
                clipboard_effective_changes: 0,
                last_host_pointer_pos: None,
                cursor_position_hint: None,
                active_shortcut_inhibitor: None,
                greeter: None,
                spawned_children: Vec::new(),
                outputs: SlotMap::with_key(),
                session_lock: SessionLockRuntimeState::default(),
                idle: IdleRuntimeState::default(),
                capture: CaptureRuntimeState::default(),
                xwayland_satellite: XWaylandSatelliteSupervisor::disabled(sat_cfg),
                ipc: IpcServerState::disabled(),
                protocols,
            },
        };

        state.core.performance.configure(&mut state.core.config);
        Ok((event_loop, display, state))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::{BarMotion, ClientState, ClosingAnimation, Duration, LogicalRect};
    use soopr_config::schema::AnimationsConfig;

    #[test]
    fn launcher_workspace_dismissal_fades_without_moving_and_stops() {
        use super::{
            LayoutOp, RedrawState, dismisses_launcher, launcher_opacity, needs_animation_frame,
        };
        let viewport = LogicalRect::new(-1920., 0., 1920., 1080.);
        let duration = Duration::from_millis(240);
        let mut opened = Some(Duration::ZERO);
        assert_eq!(launcher_opacity(&mut opened, Duration::ZERO, duration), 0.);
        let half = launcher_opacity(&mut opened, duration / 2, duration);
        assert_eq!(half, 0.5);
        assert!(dismisses_launcher(&LayoutOp::SwitchWorkspace {
            output: None,
            index: 3
        }));
        assert!(dismisses_launcher(&LayoutOp::ToggleSpecialWorkspace {
            name: "scratch".into()
        }));
        for start in [half, launcher_opacity(&mut opened, duration, duration)] {
            let mut close = BarMotion::Retract.track(viewport, viewport, start, duration, duration);
            let mut last = start;
            for step in 0..=12 {
                let now = duration + duration * step / 12;
                let (rect, alpha) = close.tick(now);
                assert_eq!(rect, viewport);
                assert!(alpha <= last && alpha >= 0.);
                last = alpha;
                assert_eq!(
                    needs_animation_frame(!close.is_complete_at(now), true, &RedrawState::Idle),
                    step < 12
                );
            }
            assert_eq!(1. - last, 1.);
        }
        assert!(opened.is_none());
        assert_eq!(
            launcher_opacity(&mut Some(Duration::ZERO), Duration::ZERO, Duration::ZERO),
            1.
        );
    }

    #[test]
    fn edge_follows_clamps_and_retracts_to_idle() {
        let mut edge = super::EdgeHandle::default();
        let id = slotmap::SlotMap::<super::OutputId, ()>::with_key().insert(());
        edge.motion(id, 1., 20., 720., 40.);
        assert!(!edge.shown);
        edge.motion(id, 2., 41., 720., 40.);
        assert!(edge.shown && edge.center == 72.);
        edge.motion(id, 22., 700., 720., 40.);
        assert_eq!(edge.center, 676.);
        let duration = Duration::from_millis(180);
        assert_eq!(
            edge.reveal.sample(edge.shown, Duration::ZERO, duration),
            (0., true)
        );
        let (progress, moving) = edge.reveal.sample(edge.shown, duration, duration);
        assert!(!moving);
        edge.width = f64::from(progress) * 24.;
        assert!(edge.hit(id, 12., 676.));
        assert!(!edge.hit(id, 30., 676.));
        edge.motion(id, 48., 500., 720., 40.);
        assert!(!edge.shown);
        assert_eq!(
            edge.reveal.sample(edge.shown, duration, duration),
            (1., true)
        );
        assert_eq!(
            edge.reveal.sample(edge.shown, duration * 2, duration),
            (0., false)
        );
    }

    #[test]
    fn reveal_reverses_and_stops_after_forced_unmap() {
        let mut reveal = super::Reveal::default();
        let d = Duration::from_millis(320);
        assert_eq!(reveal.sample(true, d, d), (0., true));
        assert_eq!(reveal.sample(true, d * 2, d), (1., false));
        assert_eq!(reveal.sample(false, d * 3, d), (1., true));
        let (partial, active) = reveal.sample(false, d * 3 + d / 2, d);
        assert!(active && (0.0..1.).contains(&partial));
        assert_eq!(reveal.sample(true, d * 3 + d / 2, d).0, partial);
        reveal.sample(false, d * 4, d);
        assert_eq!(reveal.sample(false, d * 5, d), (0., false));
        assert!(reveal.track.is_none());
    }

    #[test]
    fn bar_motion_spreads_from_trigger_and_settles() {
        let cfg = AnimationsConfig::default();
        let rect = LogicalRect::new(100., 40., 300., 200.);
        let now = Duration::from_secs(2);
        let open = BarMotion::Open.duration(&cfg);
        assert_eq!(open, Duration::from_millis(320));
        assert_eq!(
            BarMotion::Retract.duration(&cfg),
            Duration::from_millis(240)
        );
        let bar = LogicalRect::new(0., 0., 1200., 32.);
        use soopr_config::schema::WindowAnchor::{TopCursor, TopLeft, TopRight};
        let pivot = BarMotion::pivot(bar, rect, (119., 56.).into(), TopRight);
        assert_eq!(pivot.x, 19.);
        assert_eq!(
            BarMotion::pivot(bar, rect, (900., 16.).into(), TopCursor).x,
            284.
        );
        assert_eq!(
            BarMotion::pivot(bar, rect, (10., 16.).into(), TopRight).x,
            16.
        );
        for (anchor, x) in [(TopCursor, 150.), (TopLeft, 24.), (TopRight, 276.)] {
            assert_eq!(BarMotion::pivot(bar, rect, (200., 57.).into(), anchor).x, x);
        }
        let compact = BarMotion::Open.compact(rect, pivot);
        let mut track = BarMotion::Open.track(rect, compact, 1., now, open);
        let (start, alpha) = track.tick(now);
        assert_eq!(start, compact);
        assert_eq!(start.x + pivot.x * 0.38, 119.);
        assert!(
            (start.width - 114.).abs() < 1e-6
                && start.y == rect.y
                && (start.height - 56.).abs() < 1e-6
        );
        assert_eq!(alpha, 0.);
        let mut peak = 0.0_f64;
        for step in 1..100 {
            let (frame, alpha) = track.tick(now + open * step / 100);
            assert!((frame.x + pivot.x * frame.width / rect.width - 119.).abs() < 0.001);
            assert!((0.0..=1.0).contains(&alpha));
            peak = peak.max(frame.width / rect.width);
        }
        assert!(peak > 1. && peak < 1.04);
        assert_eq!(track.tick(now + open), (rect, 1.));
        assert!(track.is_complete_at(now + open));
        let off = AnimationsConfig {
            enabled: false,
            ..cfg
        };
        for motion in [BarMotion::Open, BarMotion::Retract] {
            let mut disabled = motion.track(rect, compact, 1., now, motion.duration(&off));
            assert!(disabled.is_complete_at(now));
            if matches!(motion, BarMotion::Open) {
                assert_eq!(disabled.tick(now), (rect, 1.));
            }
        }
    }

    #[test]
    fn unmap_retracts_then_releases_the_last_frame() {
        let rect = LogicalRect::new(100., 40., 300., 200.);
        let now = Duration::from_secs(3);
        let close = BarMotion::Retract.duration(&AnimationsConfig::default());
        let compact = BarMotion::Retract.compact(rect, (19., 0.).into());
        assert_eq!(
            (compact.width, compact.height, compact.y),
            (108., 52., rect.y)
        );
        let mut track = BarMotion::Retract.track(rect, compact, 1., now, close);
        assert_eq!(track.tick(now), (rect, 1.));
        let (mid, opacity) = track.tick(now + close / 2);
        assert!(
            mid.width < rect.width
                && mid.y == rect.y
                && mid.height < rect.height
                && (0.0..1.).contains(&opacity)
        );
        let frame = std::sync::Arc::new(());
        let weak = std::sync::Arc::downgrade(&frame);
        let mut queue = vec![ClosingAnimation { track, frame }];
        ClosingAnimation::prune(&mut queue, now + close / 2);
        assert!(weak.upgrade().is_some());
        assert_eq!(track.tick(now + close), (compact, 0.));
        ClosingAnimation::prune(&mut queue, now + close);
        assert!(queue.is_empty() && weak.upgrade().is_none());
        assert!(track.is_complete_at(now + close + close));
    }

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
