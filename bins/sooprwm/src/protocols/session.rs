//! Session Security & Idle Management (`04_IMPLEMENTATION_PLAN.md` M5b):
//! - **`ext-session-lock-v1`** (`SessionLockHandler`): fail-closed session lock state machine,
//!   strict input/focus/render isolation to `LockSurface` only, safe blackout retention when a
//!   locking client crashes (`Defunct`) with takeover recovery by a new trusted locker, and dual
//!   `CURRENT` + `PENDING` frame callback draining after S3 suspend/resume.
//! - **`ext-idle-notify-v1` (v2)** (`IdleNotifierHandler`): supports both `get_idle_notification`
//!   and `get_input_idle_notification` (`ignore_inhibitor = true`), driven by seat activity and
//!   synchronized with `CompositorClock`.
//! - **`wp-idle-inhibit-v1`** (`IdleInhibitHandler`): reference-counted per-surface idle
//!   inhibitors strictly gated on actual surface mapping, workspace visibility, fullscreen
//!   occlusion, DPMS state, and session lock state.

use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use smithay::{
    backend::input::InputTime,
    desktop::find_popup_root_surface,
    input::pointer::MotionEvent,
    output::Output,
    reexports::{
        calloop::{
            LoopHandle, RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1,
        wayland_server::{
            Resource,
            backend::ObjectId,
            protocol::{wl_output::WlOutput, wl_surface::WlSurface},
        },
    },
    utils::{IsAlive, Logical, SERIAL_COUNTER, Size},
    wayland::{
        compositor,
        idle_inhibit::IdleInhibitHandler,
        idle_notify::{IdleNotifierHandler, IdleNotifierState},
        session_lock::{
            LockSurface, LockSurfaceConfigure, SessionLockHandler, SessionLockManagerState,
            SessionLocker,
        },
        shell::wlr_layer::{KeyboardInteractivity, Layer as WlrLayer},
    },
};
use soopr_core::{id::OutputId, layout::WindowPlacement};

use crate::{
    backend::Backend, protocols::layer::surface_has_standard_or_fast_buffer, state::State,
};

/// Opaque dark fallback backdrop rendered behind `LockSurface`s and whenever an output lacks a
/// mapped `LockSurface` (initial lock, hotplugged monitor while locked, or crashed lock client).
pub const FAIL_CLOSED_LOCK_BACKDROP: [f32; 4] = [0.04, 0.04, 0.06, 1.0];

/// Upper bound (`100 ms`) before confirming `ext_session_lock_v1.locked()` if an output cannot
/// complete a normal VBlank quickly (e.g., occluded nested Winit window or mid-sleep transition).
const LOCK_CONFIRM_FAILSAFE_TIMEOUT: Duration = Duration::from_millis(100);

/// Fail-closed lifecycle phase of `ext-session-lock-v1`.
#[derive(Debug, Default)]
pub enum SessionLockPhase {
    /// Normal unlocked desktop operation.
    #[default]
    Unlocked,
    /// Lock requested by an alive client; desktop visuals and input are ALREADY 100% isolated,
    /// awaiting locked-frame presentation across `pending_outputs` before emitting `.locked()`.
    PendingConfirmation {
        locker: SessionLocker,
        pending_outputs: IndexSet<OutputId>,
        failsafe_timer: Option<RegistrationToken>,
    },
    /// Confirmed active session lock owned by `lock_obj`.
    Locked { lock_obj: ExtSessionLockV1 },
    /// Fail-closed state entered when the owning lock client disconnects/crashes without sending
    /// `unlock_and_destroy`. Desktop remains completely hidden & input-blocked until a new
    /// trusted lock client acquires and unlocks the session.
    Defunct,
}

/// Compositor-side runtime state for `ext-session-lock-v1`.
#[derive(Debug, Default)]
pub struct SessionLockRuntimeState {
    pub phase: SessionLockPhase,
}

impl SessionLockRuntimeState {
    /// Returns `true` whenever the session is locked (`PendingConfirmation`, `Locked`, or `Defunct`).
    #[inline]
    #[must_use]
    pub const fn is_locked(&self) -> bool {
        !matches!(self.phase, SessionLockPhase::Unlocked)
    }

    /// Returns `true` if `candidate` is the currently active, alive `ExtSessionLockV1` instance.
    #[must_use]
    pub fn matches_lock(&self, candidate: &ExtSessionLockV1) -> bool {
        if !candidate.is_alive() {
            return false;
        }
        match &self.phase {
            SessionLockPhase::PendingConfirmation { locker, .. } => {
                locker.ext_session_lock() == candidate
            }
            SessionLockPhase::Locked { lock_obj } => lock_obj == candidate,
            SessionLockPhase::Unlocked | SessionLockPhase::Defunct => false,
        }
    }

    /// Returns `true` if an alive client currently owns the session lock.
    #[must_use]
    pub fn has_alive_owner(&self) -> bool {
        match &self.phase {
            SessionLockPhase::PendingConfirmation { locker, .. } => {
                locker.ext_session_lock().is_alive()
            }
            SessionLockPhase::Locked { lock_obj } => lock_obj.is_alive(),
            SessionLockPhase::Unlocked | SessionLockPhase::Defunct => false,
        }
    }

    /// Transitions to [`SessionLockPhase::Defunct`] (fail-closed!) if the owning lock client
    /// disconnected/crashed without calling `unlock_and_destroy`. Returns `true` if a crash
    /// transition occurred.
    pub fn refresh_liveness(&mut self, loop_handle: &LoopHandle<'static, State>) -> bool {
        let died = match &self.phase {
            SessionLockPhase::PendingConfirmation { locker, .. } => {
                !locker.ext_session_lock().is_alive()
            }
            SessionLockPhase::Locked { lock_obj } => !lock_obj.is_alive(),
            SessionLockPhase::Unlocked | SessionLockPhase::Defunct => false,
        };
        if !died {
            return false;
        }

        if let SessionLockPhase::PendingConfirmation {
            mut failsafe_timer, ..
        } = std::mem::replace(&mut self.phase, SessionLockPhase::Defunct)
            && let Some(tok) = failsafe_timer.take()
        {
            loop_handle.remove(tok);
        }
        self.phase = SessionLockPhase::Defunct;
        tracing::warn!(
            "ext-session-lock-v1 client disconnected while locked; holding fail-closed blackout until a new locker unlocks"
        );
        true
    }
}

/// Deterministic clock-backed idle tracker & reference-counted `wp-idle-inhibit-v1` registry.
#[derive(Debug, Default)]
pub struct IdleRuntimeState {
    /// Timestamp (from `CompositorClock`) of the most recent user input activity.
    pub last_activity_at: Duration,
    /// Active `zwp_idle_inhibitor_v1` objects keyed by `WlSurface` `ObjectId` -> `(WlSurface, count)`.
    pub inhibitors: IndexMap<ObjectId, (WlSurface, usize)>,
    /// Caffeine or at least one visible inhibiting surface.
    pub effective_inhibited: bool,
    pub caffeine: bool,
    pub sleep_block: Option<std::sync::Arc<std::sync::OnceLock<std::os::fd::OwnedFd>>>,
}

impl IdleRuntimeState {
    #[inline]
    pub fn record_activity(&mut self, now: Duration) {
        self.last_activity_at = now;
    }

    #[inline]
    #[must_use]
    pub fn idle_elapsed_at(&self, now: Duration) -> Duration {
        now.saturating_sub(self.last_activity_at)
    }

    /// Evaluates whether an idle notification with `timeout` and `ignore_inhibitor`
    /// (`false` for `get_idle_notification`, `true` for v2 `get_input_idle_notification`)
    /// has expired at `now`.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "Deterministic CompositorClock idle-expiration query paired with calloop IdleNotifierState"
        )
    )]
    #[inline]
    #[must_use]
    pub fn is_idle_expired_at(
        &self,
        timeout: Duration,
        ignore_inhibitor: bool,
        now: Duration,
    ) -> bool {
        (!self.effective_inhibited || ignore_inhibitor) && self.idle_elapsed_at(now) >= timeout
    }

    pub fn add_inhibitor(&mut self, surface: WlSurface) {
        let id = surface.id();
        if let Some((_, count)) = self.inhibitors.get_mut(&id) {
            *count = count.saturating_add(1);
        } else {
            self.inhibitors.insert(id, (surface, 1));
        }
    }

    pub fn remove_inhibitor(&mut self, surface_id: &ObjectId) {
        let should_remove = if let Some((_, count)) = self.inhibitors.get_mut(surface_id) {
            *count = count.saturating_sub(1);
            *count == 0
        } else {
            false
        };
        if should_remove {
            self.inhibitors.swap_remove(surface_id);
        }
    }
}

/// Returns `true` if `surface` currently has a committed non-null `WlBuffer` processed by
/// `on_commit_buffer_handler` (`RendererSurfaceState::view().is_some()`).
#[must_use]
pub fn surface_has_committed_buffer(surface: &WlSurface) -> bool {
    if !surface.alive() {
        return false;
    }
    smithay::backend::renderer::utils::with_renderer_surface_state(surface, |state| {
        state.view().is_some()
    })
    .unwrap_or(false)
}

/// Computes the `(u32, u32)` logical dimensions of `output` for `ext_session_lock_surface_v1.configure`.
#[must_use]
pub fn output_lock_configure_size(output: &Output) -> Option<Size<u32, Logical>> {
    let mode = output.current_mode()?;
    let scale = output.current_scale().fractional_scale();
    let logical: Size<i32, Logical> = output
        .current_transform()
        .transform_size(mode.size)
        .to_f64()
        .to_logical(scale)
        .to_i32_round();
    let w = u32::try_from(logical.w.max(1)).unwrap_or(1);
    let h = u32::try_from(logical.h.max(1)).unwrap_or(1);
    Some(Size::from((w, h)))
}

impl SessionLockHandler for State {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.core.protocols.session_lock_state
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        self.refresh_session_lock_liveness();

        // Reject concurrent lock attempt if an alive client already owns the session lock.
        // Dropping `confirmation` sends `ext_session_lock_v1.finished()` automatically.
        if self.core.session_lock.has_alive_owner() {
            tracing::warn!("Rejected concurrent ext_session_lock_v1 request while already locked");
            drop(confirmation);
            return;
        }

        tracing::info!("Activating fail-closed ext-session-lock-v1 session lock");

        // Clear any stale lock surfaces from a previously crashed (`Defunct`) locker.
        for (_, out_rt) in &mut self.core.outputs {
            out_rt.lock_surface = None;
        }

        // Immediately sever all unlocked input focus, pointer constraints, shortcut inhibitors, and grabs.
        self.clear_osd();
        self.core.dock = Default::default();
        self.core.native.clear_preview();
        self.isolate_input_for_session_lock();

        let can_render_on_backend = match &mut self.backend {
            Backend::Winit(wb) => {
                wb.full_redraw = 4;
                true
            }
            Backend::Tty(tty) => tty.session_active && !tty.is_suspending,
            #[cfg(test)]
            Backend::Headless => false,
        };

        let mut pending_outputs = IndexSet::new();
        if can_render_on_backend {
            for (out_id, out_rt) in &self.core.outputs {
                if out_rt.dpms_on {
                    pending_outputs.insert(out_id);
                }
            }
        }

        if pending_outputs.is_empty() {
            let lock_obj = confirmation.ext_session_lock().clone();
            confirmation.lock();
            self.core.session_lock.phase = SessionLockPhase::Locked { lock_obj };
        } else {
            let failsafe_timer = self
                .core
                .loop_handle
                .insert_source(
                    Timer::from_duration(LOCK_CONFIRM_FAILSAFE_TIMEOUT),
                    |_, (), state| {
                        state.confirm_pending_session_lock_all();
                        TimeoutAction::Drop
                    },
                )
                .ok();
            self.core.session_lock.phase = SessionLockPhase::PendingConfirmation {
                locker: confirmation,
                pending_outputs,
                failsafe_timer,
            };
        }

        self.refresh_idle_inhibition();
        self.notify_all_captures_dirty();
        self.schedule_all_outputs_redraw();
    }

    fn unlock(&mut self) {
        if let SessionLockPhase::PendingConfirmation {
            mut failsafe_timer, ..
        } = std::mem::replace(
            &mut self.core.session_lock.phase,
            SessionLockPhase::Unlocked,
        ) && let Some(tok) = failsafe_timer.take()
        {
            self.core.loop_handle.remove(tok);
        }
        self.core.session_lock.phase = SessionLockPhase::Unlocked;

        for (_, out_rt) in &mut self.core.outputs {
            out_rt.lock_surface = None;
            out_rt.blur_state.full_damage_pending = true;
        }
        if let Backend::Winit(ref mut wb) = self.backend {
            wb.full_redraw = 4;
        }

        tracing::info!("Session unlocked cleanly via ext-session-lock-v1");
        self.refresh_idle_inhibition();
        self.notify_all_captures_dirty();
        self.sync_layout_and_focus();
    }

    fn new_surface(&mut self, surface: LockSurface, wl_output: WlOutput) {
        self.refresh_session_lock_liveness();
        if !self
            .core
            .session_lock
            .matches_lock(surface.ext_session_lock())
        {
            tracing::debug!("Ignoring LockSurface created for inactive/rejected SessionLocker");
            return;
        }

        let Some(target_output) = Output::from_resource(&wl_output) else {
            tracing::warn!("LockSurface requested for unknown/dead wl_output");
            return;
        };

        let Some(output_id) = self
            .core
            .outputs
            .iter()
            .find_map(|(id, rt)| (rt.output == target_output).then_some(id))
        else {
            return;
        };

        let cfg_size = output_lock_configure_size(&target_output);
        // Note: Smithay's `Dispatch2<ExtSessionLockV1>` calls `lock_surface.send_configure()`
        // immediately after `SessionLockHandler::new_surface` returns.
        surface.with_pending_state(|pending| {
            pending.size = cfg_size;
        });

        if let Some(out_rt) = self.core.outputs.get_mut(output_id) {
            out_rt.lock_surface = Some(surface);
        }

        if let Backend::Winit(ref mut wb) = self.backend {
            wb.full_redraw = 4;
        }

        self.sync_layout_and_focus();
        self.schedule_output_redraw(output_id);
    }

    fn ack_configure(&mut self, _surface: WlSurface, _configure: LockSurfaceConfigure) {}
}

impl IdleNotifierHandler for State {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        &mut self.core.protocols.idle_notifier_state
    }
}

impl IdleInhibitHandler for State {
    fn inhibit(&mut self, surface: WlSurface) {
        self.core.idle.add_inhibitor(surface);
        self.refresh_idle_inhibition();
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        self.core.idle.remove_inhibitor(&surface.id());
        self.refresh_idle_inhibition();
    }
}

impl State {
    /// Returns `true` whenever `ext-session-lock-v1` is active (including `PendingConfirmation`
    /// and fail-closed `Defunct` after a locking client crash).
    #[inline]
    #[must_use]
    pub const fn is_session_locked(&self) -> bool {
        self.core.session_lock.is_locked()
    }

    /// Checks whether an active session-lock client crashed/disconnected; if so, transitions to
    /// fail-closed `SessionLockPhase::Defunct`, clears dead `LockSurface` handles, removes keyboard
    /// focus, and schedules an immediate blackout redraw.
    pub fn refresh_session_lock_liveness(&mut self) {
        if self
            .core
            .session_lock
            .refresh_liveness(&self.core.loop_handle)
        {
            for (_, out_rt) in &mut self.core.outputs {
                out_rt.lock_surface = None;
            }
            if let Backend::Winit(ref mut wb) = self.backend {
                wb.full_redraw = 4;
            }
            let serial = SERIAL_COUNTER.next_serial();
            let keyboard = self.core.keyboard.clone();
            keyboard.set_focus(self, None, serial);
            self.refresh_idle_inhibition();
            self.notify_all_captures_dirty();
            self.schedule_all_outputs_redraw();
        }
    }

    /// Severs all normal client grabs, shortcut inhibitors, pointer constraints, and keyboard/pointer
    /// focus immediately upon session lock activation.
    fn isolate_input_for_session_lock(&mut self) {
        self.release_input_grabs();
        self.core.cursor_position_hint = None;
        self.core.focused_on_demand_layer = None;
        self.core.dnd_icon = None;

        let now_time = InputTime::now();
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.core.pointer.clone();
        if pointer.is_grabbed() {
            pointer.unset_grab(self, serial, now_time);
        }
        let keyboard = self.core.keyboard.clone();
        if keyboard.is_grabbed() {
            keyboard.unset_grab(self);
        }

        self.release_all_pressed_keys();

        let focus_serial = SERIAL_COUNTER.next_serial();
        keyboard.set_focus(self, None, focus_serial);

        let ptr_loc = pointer.current_location();
        let motion_serial = SERIAL_COUNTER.next_serial();
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location: ptr_loc,
                serial: motion_serial,
                time: now_time,
            },
        );
        pointer.frame(self);
    }

    /// Records that `output_id` has presented (or been disconnected/parked) while locked, firing
    /// `ext_session_lock_v1.locked()` as soon as every pending output is accounted for.
    pub fn mark_output_presented_while_locked(&mut self, output_id: OutputId) {
        let should_confirm = match &mut self.core.session_lock.phase {
            SessionLockPhase::PendingConfirmation {
                pending_outputs, ..
            } => {
                pending_outputs.swap_remove(&output_id);
                pending_outputs.is_empty()
            }
            _ => false,
        };

        if should_confirm {
            self.confirm_pending_session_lock_all();
        }
    }

    /// Completes pending `SessionLocker::lock()` confirmation if still in `PendingConfirmation`.
    pub fn confirm_pending_session_lock_all(&mut self) {
        self.refresh_session_lock_liveness();
        if !matches!(
            self.core.session_lock.phase,
            SessionLockPhase::PendingConfirmation { .. }
        ) {
            return;
        }

        if let SessionLockPhase::PendingConfirmation {
            locker,
            mut failsafe_timer,
            ..
        } = std::mem::replace(&mut self.core.session_lock.phase, SessionLockPhase::Defunct)
        {
            if let Some(tok) = failsafe_timer.take() {
                self.core.loop_handle.remove(tok);
            }
            if locker.ext_session_lock().is_alive() {
                let lock_obj = locker.ext_session_lock().clone();
                locker.lock();
                self.core.session_lock.phase = SessionLockPhase::Locked { lock_obj };
                tracing::info!(
                    "Confirmed ext_session_lock_v1.locked() after locked frame presentation"
                );
            } else {
                self.core.session_lock.phase = SessionLockPhase::Defunct;
            }
        }
    }

    /// Sends an updated `ext_session_lock_surface_v1.configure` when `output_id` changes mode,
    /// scale, or transform while locked.
    pub fn configure_lock_surface_for_output(&self, output_id: OutputId) {
        let Some(out_rt) = self.core.outputs.get(output_id) else {
            return;
        };
        let Some(ref lock_surf) = out_rt.lock_surface else {
            return;
        };
        if !lock_surf.alive() {
            return;
        }
        if let Some(new_size) = output_lock_configure_size(&out_rt.output) {
            lock_surf.with_pending_state(|pending| {
                pending.size = Some(new_size);
            });
            lock_surf.send_configure();
        }
    }

    /// Handles `wl_surface.commit` if `surface` is a tracked `LockSurface`. Returns `true` when matched.
    pub fn handle_lock_surface_commit(&mut self, surface: &WlSurface) -> bool {
        self.refresh_session_lock_liveness();
        let matched_output = self.core.outputs.iter().find_map(|(id, rt)| {
            rt.lock_surface
                .as_ref()
                .is_some_and(|ls| ls.wl_surface() == surface)
                .then_some(id)
        });
        let Some(output_id) = matched_output else {
            return false;
        };

        if let Backend::Winit(ref mut wb) = self.backend {
            wb.full_redraw = 2;
        }
        self.refresh_idle_inhibition();
        self.notify_output_capture_damage(output_id);
        self.sync_layout_and_focus();
        self.schedule_output_redraw(output_id);
        true
    }

    /// Resolves the `KeyboardFocusTarget` when `is_session_locked()` is `true` (`02_WM_SPEC.md` §3.2 #1):
    /// strictly returns ONLY an alive `LockSurface` (preferring `focused_output`), or `None` if no
    /// `LockSurface` exists (e.g., `Defunct` after a crash). Never falls back to normal windows or layers.
    #[must_use]
    pub fn resolve_locked_keyboard_focus(&mut self) -> Option<LockSurface> {
        self.refresh_session_lock_liveness();

        // Prune any dead lock surfaces first.
        for (_, rt) in &mut self.core.outputs {
            if let Some(ref ls) = rt.lock_surface
                && (!ls.alive() || !self.core.session_lock.matches_lock(ls.ext_session_lock()))
            {
                rt.lock_surface = None;
            }
        }

        // 1. Prefer mapped LockSurface on focused output.
        if let Some(foc_id) = self.core.layout.focused_output
            && let Some(rt) = self.core.outputs.get(foc_id)
            && let Some(ref ls) = rt.lock_surface
            && surface_has_committed_buffer(ls.wl_surface())
        {
            return Some(ls.clone());
        }

        // 2. Fallback to any LockSurface (even pre-first-buffer) on focused output.
        if let Some(foc_id) = self.core.layout.focused_output
            && let Some(rt) = self.core.outputs.get(foc_id)
            && let Some(ref ls) = rt.lock_surface
        {
            return Some(ls.clone());
        }

        // 3. Fallback to any mapped LockSurface on another connected output.
        for (_, rt) in &self.core.outputs {
            if let Some(ref ls) = rt.lock_surface
                && surface_has_committed_buffer(ls.wl_surface())
            {
                return Some(ls.clone());
            }
        }

        // 4. Fallback to any alive LockSurface on another connected output.
        for (_, rt) in &self.core.outputs {
            if let Some(ref ls) = rt.lock_surface {
                return Some(ls.clone());
            }
        }

        None
    }

    /// Notifies both the deterministic `CompositorClock`-backed `IdleRuntimeState` and Smithay's
    /// `IdleNotifierState` (`ext-idle-notify-v1` v2) of genuine user seat activity.
    pub fn notify_user_input_activity(&mut self) {
        self.core.clock.sync_live();
        let now = self.core.clock.now();
        let _prev_idle = self.core.idle.idle_elapsed_at(now);
        self.core.idle.record_activity(now);
        self.core
            .protocols
            .idle_notifier_state
            .notify_activity(&self.core.seat);
    }

    /// Re-evaluates all active `zwp_idle_inhibitor_v1` surfaces against current mapping, workspace
    /// visibility, fullscreen occlusion, DPMS state, and session lock state, synchronizing
    /// `IdleNotifierState::set_is_inhibited`.
    pub fn refresh_idle_inhibition(&mut self) {
        self.core
            .idle
            .inhibitors
            .retain(|_, (surf, count)| *count > 0 && surf.alive());

        let candidates: Vec<WlSurface> = self
            .core
            .idle
            .inhibitors
            .values()
            .map(|(s, _)| s.clone())
            .collect();

        let effective = self.core.idle.caffeine
            || candidates
                .iter()
                .any(|surf| self.is_inhibitor_surface_visible(surf));

        self.core.idle.effective_inhibited = effective;
        self.core
            .protocols
            .idle_notifier_state
            .set_is_inhibited(effective);
    }

    /// Returns `true` iff `surface` (or its owning root toplevel / layer / lock surface) is alive,
    /// mapped with a buffer, and currently visible on at least one awake (`dpms_on`) output.
    #[must_use]
    pub fn is_inhibitor_surface_visible(&self, surface: &WlSurface) -> bool {
        if !surface.alive() {
            return false;
        }
        if !self.core.outputs.values().any(|rt| rt.dpms_on) {
            return false;
        }

        // Walk subsurface hierarchy to its top-level role surface, then unwrap any `xdg_popup`.
        let mut root = surface.clone();
        while let Some(parent) = compositor::get_parent(&root) {
            root = parent;
        }
        if let Some(popup_kind) = self.core.popups.find_popup(&root)
            && let Ok(popup_root) = find_popup_root_surface(&popup_kind)
        {
            root = popup_root;
        }

        // While locked, ONLY an active mapped `LockSurface` on an awake output is visible!
        if self.is_session_locked() {
            return self.core.outputs.values().any(|rt| {
                rt.dpms_on
                    && rt.lock_surface.as_ref().is_some_and(|ls| {
                        ls.alive()
                            && ls.wl_surface() == &root
                            && surface_has_committed_buffer(&root)
                    })
            });
        }

        // 1. Check regular / special-workspace toplevel windows.
        if let Some(&win_id) = self.core.surface_to_window.get(&root.id()) {
            let Some(win) = self.core.windows.get(win_id) else {
                return false;
            };
            if !win.is_mapped || !win.toplevel.alive() {
                return false;
            }
            if !surface_has_committed_buffer(win.toplevel.wl_surface()) {
                return false;
            }

            for (out_id, out_rt) in &self.core.outputs {
                if !out_rt.dpms_on {
                    continue;
                }
                let visible = self.core.layout.visible_windows_for_output(out_id);
                let has_regular_fullscreen = visible.iter().any(|w| {
                    !w.is_in_special_workspace
                        && matches!(w.placement, WindowPlacement::Fullscreen { .. })
                });
                if let Some(item) = visible.iter().find(|w| w.window == win_id) {
                    if item.is_in_special_workspace {
                        return true;
                    }
                    if !has_regular_fullscreen
                        || matches!(item.placement, WindowPlacement::Fullscreen { .. })
                    {
                        return true;
                    }
                }
            }
            return false;
        }

        // 2. Check `wlr-layer-shell` surfaces.
        if let Some(tracked) = self.core.tracked_layers.get(&root.id()) {
            if !tracked.desktop_layer.alive()
                || !surface_has_standard_or_fast_buffer(tracked.desktop_layer.wl_surface())
            {
                return false;
            }
            let Some((out_id, out_rt)) = self
                .core
                .outputs
                .iter()
                .find(|(_, rt)| rt.output == tracked.output)
            else {
                return false;
            };
            if !out_rt.dpms_on {
                return false;
            }

            let is_special_open = self.core.layout.is_special_active_on_output(out_id);
            let has_regular_fullscreen = !is_special_open
                && self
                    .core
                    .layout
                    .visible_windows_for_output(out_id)
                    .iter()
                    .any(|w| {
                        !w.is_in_special_workspace
                            && matches!(w.placement, WindowPlacement::Fullscreen { .. })
                    });

            return match tracked.desktop_layer.layer() {
                WlrLayer::Overlay => true,
                WlrLayer::Top => {
                    !has_regular_fullscreen
                        || tracked.desktop_layer.cached_state().keyboard_interactivity
                            == KeyboardInteractivity::Exclusive
                }
                WlrLayer::Bottom | WlrLayer::Background => !has_regular_fullscreen,
            };
        }

        false
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        sync::Arc,
        time::Duration,
    };

    use smithay::{
        reexports::wayland_server::{Display, Resource, protocol::wl_surface::WlSurface},
        wayland::compositor::{SurfaceAttributes, with_states},
    };

    use super::{IdleRuntimeState, SessionLockPhase, SessionLockRuntimeState};
    use crate::{
        clock::CompositorClock,
        render::drain_surface_tree_callbacks_dual,
        state::{ClientState, State},
    };

    /// Connects a client to `display` + `state` and creates an authentic `WlSurface` via
    /// `wl_registry.bind(wl_compositor)` + `wl_compositor.create_surface(id = 4)`.
    fn spawn_test_client_surface(
        display: &mut Display<State>,
        state: &mut State,
    ) -> Result<(UnixStream, WlSurface), String> {
        let mut dh = display.handle();
        let (srv, mut peer) = UnixStream::pair().map_err(|e| e.to_string())?;
        peer.set_nonblocking(true).map_err(|e| e.to_string())?;
        let client = dh
            .insert_client(srv, Arc::new(ClientState::default()))
            .map_err(|e| e.to_string())?;

        // 1. `wl_display.get_registry(new_id = 2)`
        let get_reg = [
            1_u32.to_ne_bytes(),
            ((12_u32 << 16) | 1_u32).to_ne_bytes(),
            2_u32.to_ne_bytes(),
        ]
        .concat();
        peer.write_all(&get_reg).map_err(|e| e.to_string())?;
        display.dispatch_clients(state).map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        let mut reg_buf = vec![0_u8; 16_384];
        let rn = peer.read(&mut reg_buf).map_err(|e| e.to_string())?;
        let comp_name = find_global_name(reg_buf.get(..rn).unwrap_or(&[]), "wl_compositor")
            .ok_or_else(|| String::from("wl_compositor global missing"))?;

        // 2. `wl_registry.bind(comp_name, "wl_compositor\0" [14 -> padded 16 bytes], version = 5, new_id = 3)` (40 bytes)
        //  + `wl_compositor.create_surface(new_id = 4)` (object = 3, opcode = 0, 12 bytes)
        let mut pkt = Vec::with_capacity(52);
        pkt.extend_from_slice(&2_u32.to_ne_bytes());
        pkt.extend_from_slice(&(40_u32 << 16).to_ne_bytes());
        pkt.extend_from_slice(&comp_name.to_ne_bytes());
        pkt.extend_from_slice(&14_u32.to_ne_bytes());
        pkt.extend_from_slice(b"wl_compositor\0\0\0");
        pkt.extend_from_slice(&5_u32.to_ne_bytes());
        pkt.extend_from_slice(&3_u32.to_ne_bytes());

        pkt.extend_from_slice(&3_u32.to_ne_bytes());
        pkt.extend_from_slice(&(12_u32 << 16).to_ne_bytes());
        pkt.extend_from_slice(&4_u32.to_ne_bytes());

        peer.write_all(&pkt).map_err(|e| e.to_string())?;
        display.dispatch_clients(state).map_err(|e| e.to_string())?;

        let surf = client
            .object_from_protocol_id::<WlSurface>(&display.handle(), 4)
            .map_err(|e| format!("failed to look up protocol object 4 as WlSurface: {e}"))?;
        Ok((peer, surf))
    }

    #[test]
    fn fail_closed_session_lock_phase_stays_locked_on_defunct_crash() {
        let mut lock_rt = SessionLockRuntimeState::default();
        assert!(!lock_rt.is_locked());
        assert!(!lock_rt.has_alive_owner());

        // Simulate client crash while locked (`Defunct`): MUST remain fail-closed locked!
        lock_rt.phase = SessionLockPhase::Defunct;
        assert!(lock_rt.is_locked());
        assert!(!lock_rt.has_alive_owner());

        // Only explicit `Unlocked` transition restores unlocked state.
        lock_rt.phase = SessionLockPhase::Unlocked;
        assert!(!lock_rt.is_locked());
    }

    #[test]
    fn deterministic_mock_clock_idle_timeout_activity_reset_and_inhibitor_gating() {
        let clock = CompositorClock::new_mock(Duration::from_millis(1_000));
        let mut idle = IdleRuntimeState::default();
        idle.record_activity(clock.now());

        let timeout = Duration::from_secs(300);
        assert!(!idle.is_idle_expired_at(timeout, false, clock.now()));
        assert!(!idle.is_idle_expired_at(timeout, true, clock.now()));

        // Advance 299s: not expired yet.
        clock.advance_mock(Duration::from_secs(299));
        assert!(!idle.is_idle_expired_at(timeout, false, clock.now()));

        // Seat input resets idle timer back to 0 elapsed!
        idle.record_activity(clock.now());
        clock.advance_mock(Duration::from_secs(10));
        assert_eq!(idle.idle_elapsed_at(clock.now()), Duration::from_secs(10));
        assert!(!idle.is_idle_expired_at(timeout, false, clock.now()));

        // Advance past 300s while an active visible inhibitor is present:
        idle.effective_inhibited = true;
        clock.advance_mock(Duration::from_secs(300));
        // Standard `get_idle_notification` is suppressed by inhibitor:
        assert!(!idle.is_idle_expired_at(timeout, false, clock.now()));
        // v2 `get_input_idle_notification` (`ignore_inhibitor = true`) fires despite inhibitor:
        assert!(idle.is_idle_expired_at(timeout, true, clock.now()));

        // Once inhibiting surface becomes hidden/unmapped (`effective_inhibited = false`), standard idle expires:
        idle.effective_inhibited = false;
        assert!(idle.is_idle_expired_at(timeout, false, clock.now()));
    }

    #[test]
    fn surface_inhibitor_refcount_handles_duplicate_inhibitors_on_same_surface()
    -> Result<(), String> {
        let (_evt_loop, mut display, mut state) = State::new_headless_for_test()?;
        let (_peer, surf) = spawn_test_client_surface(&mut display, &mut state)?;

        let mut idle = IdleRuntimeState::default();
        idle.add_inhibitor(surf.clone());
        idle.add_inhibitor(surf.clone());
        assert_eq!(idle.inhibitors.len(), 1);

        // Destroying first of two inhibitors on the same surface keeps surface registered!
        idle.remove_inhibitor(&surf.id());
        assert_eq!(idle.inhibitors.len(), 1);

        // Destroying second inhibitor removes entry cleanly.
        idle.remove_inhibitor(&surf.id());
        assert!(idle.inhibitors.is_empty());
        Ok(())
    }

    #[test]
    fn post_s3_resume_drains_both_current_and_pending_frame_callbacks_on_lock_surface()
    -> Result<(), String> {
        let (_evt_loop, mut display, mut state) = State::new_headless_for_test()?;
        let (mut client_sock, lock_wl_surface) =
            spawn_test_client_surface(&mut display, &mut state)?;

        // Send:
        // 1. `wl_surface.frame(new_id = 5)` (object = 4, opcode = 3, 12 bytes)
        // 2. `wl_surface.commit()` (object = 4, opcode = 6, 8 bytes) -> moves cb 5 into `CURRENT`!
        // 3. `wl_surface.frame(new_id = 6)` (object = 4, opcode = 3, 12 bytes) -> leaves cb 6 in `PENDING`!
        let mut frame_pkts = Vec::with_capacity(32);
        frame_pkts.extend_from_slice(&4_u32.to_ne_bytes());
        frame_pkts.extend_from_slice(&((12_u32 << 16) | 3_u32).to_ne_bytes());
        frame_pkts.extend_from_slice(&5_u32.to_ne_bytes());

        frame_pkts.extend_from_slice(&4_u32.to_ne_bytes());
        frame_pkts.extend_from_slice(&((8_u32 << 16) | 6_u32).to_ne_bytes());

        frame_pkts.extend_from_slice(&4_u32.to_ne_bytes());
        frame_pkts.extend_from_slice(&((12_u32 << 16) | 3_u32).to_ne_bytes());
        frame_pkts.extend_from_slice(&6_u32.to_ne_bytes());

        client_sock
            .write_all(&frame_pkts)
            .map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        // Drain any unrelated initial events on socket before S3 drain.
        let mut scratch = [0_u8; 512];
        let _ = client_sock.read(&mut scratch);

        with_states(&lock_wl_surface, |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            assert_eq!(attrs.current().frame_callbacks.len(), 1);
            assert_eq!(attrs.pending().frame_callbacks.len(), 1);
        });

        drain_surface_tree_callbacks_dual(&lock_wl_surface, 42_500);
        display.flush_clients().map_err(|e| e.to_string())?;

        // Both `current` and `pending` queues must now be empty.
        with_states(&lock_wl_surface, |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            assert!(attrs.current().frame_callbacks.is_empty());
            assert!(attrs.pending().frame_callbacks.is_empty());
        });

        // Verify BOTH `wl_callback.done(42_500)` events (ids 5 and 6) were written over the wire!
        let mut wire = [0_u8; 256];
        let n = client_sock.read(&mut wire).map_err(|e| e.to_string())?;
        let wire_slice = wire.get(..n).unwrap_or(&[]);
        assert!(wire_contains_event(wire_slice, 5, 0));
        assert!(wire_contains_event(wire_slice, 6, 0));
        let needle = 42_500_u32.to_ne_bytes();
        let occurrences = wire
            .get(..n)
            .unwrap_or(&[])
            .windows(4)
            .filter(|w| *w == needle)
            .count();
        assert_eq!(occurrences, 2);
        Ok(())
    }

    /// Finds the numeric global `name` advertised for `target_iface` in `wl_registry.global` wire events.
    fn find_global_name(buf: &[u8], target_iface: &str) -> Option<u32> {
        let mut pos = 0_usize;
        while pos + 8 <= buf.len() {
            let obj_id = u32::from_ne_bytes(buf.get(pos..pos + 4)?.try_into().ok()?);
            let hdr = u32::from_ne_bytes(buf.get(pos + 4..pos + 8)?.try_into().ok()?);
            let size = (hdr >> 16) as usize;
            let opcode = hdr & 0xFFFF;
            if size < 8 || pos + size > buf.len() {
                break;
            }
            if obj_id == 2 && opcode == 0 && size >= 20 {
                let global_name = u32::from_ne_bytes(buf.get(pos + 8..pos + 12)?.try_into().ok()?);
                let slen =
                    u32::from_ne_bytes(buf.get(pos + 12..pos + 16)?.try_into().ok()?) as usize;
                let str_start = pos + 16;
                let str_end = str_start + slen.saturating_sub(1);
                if str_end <= pos + size
                    && let Some(s_bytes) = buf.get(str_start..str_end)
                    && std::str::from_utf8(s_bytes).ok() == Some(target_iface)
                {
                    return Some(global_name);
                }
            }
            pos += size;
        }
        None
    }

    /// Checks whether object `target_obj` emitted event `target_opcode` in raw Wayland wire bytes.
    fn wire_contains_event(buf: &[u8], target_obj: u32, target_opcode: u16) -> bool {
        let mut pos = 0_usize;
        while pos + 8 <= buf.len() {
            let Some(obj_b) = buf.get(pos..pos + 4) else {
                break;
            };
            let Some(hdr_b) = buf.get(pos + 4..pos + 8) else {
                break;
            };
            let obj_id = u32::from_ne_bytes(obj_b.try_into().unwrap_or([0; 4]));
            let hdr = u32::from_ne_bytes(hdr_b.try_into().unwrap_or([0; 4]));
            let size = (hdr >> 16) as usize;
            let opcode = (hdr & 0xFFFF) as u16;
            if size < 8 || pos + size > buf.len() {
                break;
            }
            if obj_id == target_obj && opcode == target_opcode {
                return true;
            }
            pos += size;
        }
        false
    }

    fn build_bind_session_lock_manager_and_lock_packets(global_name: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        // 1. `wl_registry.bind(name, "ext_session_lock_manager_v1\0" [28 bytes], version = 1, new_id = 3)` (52 bytes)
        out.extend_from_slice(&2_u32.to_ne_bytes());
        out.extend_from_slice(&(52_u32 << 16).to_ne_bytes());
        out.extend_from_slice(&global_name.to_ne_bytes());
        out.extend_from_slice(&28_u32.to_ne_bytes());
        out.extend_from_slice(b"ext_session_lock_manager_v1\0");
        out.extend_from_slice(&1_u32.to_ne_bytes());
        out.extend_from_slice(&3_u32.to_ne_bytes());
        // 2. `ext_session_lock_manager_v1.lock(new_id = 4)` (object = 3, opcode = 1, 12 bytes)
        out.extend_from_slice(&3_u32.to_ne_bytes());
        out.extend_from_slice(&((12_u32 << 16) | 1_u32).to_ne_bytes());
        out.extend_from_slice(&4_u32.to_ne_bytes());
        out
    }

    #[test]
    fn ext_session_lock_end_to_end_concurrent_rejection_crash_fail_closed_and_recovery()
    -> Result<(), String> {
        let (_evt_loop, mut display, mut state) = State::new_headless_for_test()?;
        let mut dh = display.handle();
        assert!(!state.is_session_locked());

        let get_registry_pkt = [
            1_u32.to_ne_bytes(),
            ((12_u32 << 16) | 1_u32).to_ne_bytes(),
            2_u32.to_ne_bytes(),
        ]
        .concat();

        // 1. Connect Locker Client A and lock the session!
        let (srv_a, mut peer_a) = UnixStream::pair().map_err(|e| e.to_string())?;
        peer_a.set_nonblocking(true).map_err(|e| e.to_string())?;
        dh.insert_client(srv_a, Arc::new(ClientState::default()))
            .map_err(|e| e.to_string())?;
        peer_a
            .write_all(&get_registry_pkt)
            .map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        let mut reg_buf = vec![0_u8; 16_384];
        let rn = peer_a.read(&mut reg_buf).map_err(|e| e.to_string())?;
        let lock_mgr_name = find_global_name(
            reg_buf.get(..rn).unwrap_or(&[]),
            "ext_session_lock_manager_v1",
        )
        .ok_or_else(|| String::from("ext_session_lock_manager_v1 global missing"))?;

        peer_a
            .write_all(&build_bind_session_lock_manager_and_lock_packets(
                lock_mgr_name,
            ))
            .map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        assert!(state.is_session_locked());
        let mut ev_a = [0_u8; 256];
        let na = peer_a.read(&mut ev_a).map_err(|e| e.to_string())?;
        // `ext_session_lock_v1` (id = 4) event opcode 0 = `locked()`!
        assert!(wire_contains_event(ev_a.get(..na).unwrap_or(&[]), 4, 0));

        // 2. Connect concurrent Locker Client B while Client A owns the lock: MUST be rejected with `finished()`!
        let (srv_b, mut peer_b) = UnixStream::pair().map_err(|e| e.to_string())?;
        peer_b.set_nonblocking(true).map_err(|e| e.to_string())?;
        dh.insert_client(srv_b, Arc::new(ClientState::default()))
            .map_err(|e| e.to_string())?;
        peer_b
            .write_all(&get_registry_pkt)
            .map_err(|e| e.to_string())?;
        peer_b
            .write_all(&build_bind_session_lock_manager_and_lock_packets(
                lock_mgr_name,
            ))
            .map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        let mut ev_b = vec![0_u8; 16_384];
        let nb = peer_b.read(&mut ev_b).map_err(|e| e.to_string())?;
        let ev_b_slice = ev_b.get(..nb).unwrap_or(&[]);
        // `ext_session_lock_v1` (id = 4) event opcode 1 = `finished()` (and NOT `locked` opcode 0)!
        assert!(wire_contains_event(ev_b_slice, 4, 1));
        assert!(!wire_contains_event(ev_b_slice, 4, 0));
        assert!(state.is_session_locked());

        // 3. Simulate Locker Client A CRASHING suddenly while locked (drop socket without `unlock_and_destroy`)!
        drop(peer_a);
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        state.refresh_session_lock_liveness();

        // CRITICAL FAIL-CLOSED INVARIANT: Compositor MUST stay locked in `SessionLockPhase::Defunct`!
        assert!(state.is_session_locked());
        assert!(matches!(
            state.core.session_lock.phase,
            SessionLockPhase::Defunct
        ));

        // 4. Recovery Locker Client C connects, takes over from `Defunct`, and cleanly calls `unlock_and_destroy`!
        let (srv_c, mut peer_c) = UnixStream::pair().map_err(|e| e.to_string())?;
        peer_c.set_nonblocking(true).map_err(|e| e.to_string())?;
        dh.insert_client(srv_c, Arc::new(ClientState::default()))
            .map_err(|e| e.to_string())?;
        peer_c
            .write_all(&get_registry_pkt)
            .map_err(|e| e.to_string())?;
        peer_c
            .write_all(&build_bind_session_lock_manager_and_lock_packets(
                lock_mgr_name,
            ))
            .map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        let mut ev_c = vec![0_u8; 16_384];
        let nc = peer_c.read(&mut ev_c).map_err(|e| e.to_string())?;
        assert!(wire_contains_event(ev_c.get(..nc).unwrap_or(&[]), 4, 0));
        assert!(state.is_session_locked());

        // Send `ext_session_lock_v1.unlock_and_destroy` (object = 4, opcode = 2, 8 bytes):
        let unlock_pkt = [4_u32.to_ne_bytes(), ((8_u32 << 16) | 2_u32).to_ne_bytes()].concat();
        peer_c.write_all(&unlock_pkt).map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;

        assert!(!state.is_session_locked());
        assert!(matches!(
            state.core.session_lock.phase,
            SessionLockPhase::Unlocked
        ));
        Ok(())
    }

    #[test]
    fn unmapped_surface_idle_inhibitor_is_ignored_until_visible() -> Result<(), String> {
        use smithay::wayland::idle_inhibit::IdleInhibitHandler;

        let (_evt_loop, mut display, mut state) = State::new_headless_for_test()?;
        let (_peer, unmapped_surf) = spawn_test_client_surface(&mut display, &mut state)?;

        // Creating an inhibitor on an unmapped/invisible surface must NOT inhibit idle!
        IdleInhibitHandler::inhibit(&mut state, unmapped_surf.clone());
        assert_eq!(state.core.idle.inhibitors.len(), 1);
        assert!(!state.core.idle.effective_inhibited);
        assert!(!state.core.protocols.idle_notifier_state.is_inhibited());

        IdleInhibitHandler::uninhibit(&mut state, unmapped_surf);
        assert!(state.core.idle.inhibitors.is_empty());
        Ok(())
    }

    #[test]
    fn keybinds_and_hotplugged_output_isolate_strictly_while_session_locked() -> Result<(), String>
    {
        use smithay::{
            backend::renderer::{damage::OutputDamageTracker, element::solid::SolidColorBuffer},
            input::keyboard::keysyms as xkb,
            output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
            utils::Transform,
        };
        use soopr_config::{KeyLookupQuery, ModifiersMask, parse_and_validate_str};
        use soopr_core::{
            animation::AnimTrack,
            geometry::{LogicalRect, OutputScale},
            layout::LayoutOp,
        };

        use crate::{
            backend::RedrawState, render::blur::OutputBlurState, render::init_output_scratch,
            state::OutputRuntime,
        };

        let (_evt_loop, _display, mut state) = State::new_headless_for_test()?;
        let custom_toml = r#"
[[bind]]
mods = ["SUPER"]
key = "Return"
action = { spawn = ["foot"] }

[[bindl]]
mods = []
key = "XF86AudioMute"
action = { spawn = ["wpctl", "set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"] }

[[bindm]]
mods = ["SUPER"]
button = "left"
action = "move_window"
"#;
        let validated = parse_and_validate_str(custom_toml, std::path::Path::new("test.toml"))
            .map_err(|e| e.to_string())?;
        state.apply_validated_config(validated);

        let super_mask = ModifiersMask {
            ctrl: false,
            alt: false,
            shift: false,
            logo: true,
        };

        // Unlocked: `Super+Return` and `Super+MouseLeft` match normally.
        assert!(
            state
                .core
                .keymap
                .match_key(KeyLookupQuery {
                    submap: "default",
                    mods: super_mask,
                    modified_keysym: xkb::KEY_Return,
                    raw_keysym: xkb::KEY_Return,
                    raw_keycode: 28,
                    on_release: false,
                    is_repeat: false,
                    session_locked: state.is_session_locked(),
                })
                .is_some()
        );
        assert!(
            state
                .core
                .keymap
                .match_mouse("default", super_mask, 0x110, state.is_session_locked())
                .is_some()
        );

        // Engage fail-closed lock (`Defunct` / active lock):
        state.core.session_lock.phase = SessionLockPhase::Defunct;
        assert!(state.is_session_locked());

        // Locked: `bind` (`Super+Return`) and `bindm` (`Super+MouseLeft`) are 100% blocked!
        assert!(
            state
                .core
                .keymap
                .match_key(KeyLookupQuery {
                    submap: "default",
                    mods: super_mask,
                    modified_keysym: xkb::KEY_Return,
                    raw_keysym: xkb::KEY_Return,
                    raw_keycode: 28,
                    on_release: false,
                    is_repeat: false,
                    session_locked: state.is_session_locked(),
                })
                .is_none()
        );
        assert!(
            state
                .core
                .keymap
                .match_mouse("default", super_mask, 0x110, state.is_session_locked())
                .is_none()
        );

        // Locked-safe `bindl` (`XF86AudioMute`) continues to execute per `02_WM_SPEC.md` §3.1!
        assert!(
            state
                .core
                .keymap
                .match_key(KeyLookupQuery {
                    submap: "default",
                    mods: ModifiersMask::default(),
                    modified_keysym: xkb::KEY_XF86AudioMute,
                    raw_keysym: xkb::KEY_XF86AudioMute,
                    raw_keycode: 113,
                    on_release: false,
                    is_repeat: false,
                    session_locked: state.is_session_locked(),
                })
                .is_some()
        );

        // Simulate hotplugging a new monitor while locked: focus MUST remain `None` (zero leakage!).
        let output = Output::new(
            String::from("HDMI-A-1"),
            PhysicalProperties {
                size: (600, 340).into(),
                subpixel: Subpixel::Unknown,
                make: String::from("Test"),
                model: String::from("Hotplug"),
                serial_number: String::from("1"),
            },
        );
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        let global = output.create_global::<State>(&state.core.display_handle);
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Fractional(1.0)),
            Some((0, 0).into()),
        );
        let dt = OutputDamageTracker::from_output(&output);
        let (render_elements_scratch, windows_scratch) = init_output_scratch();
        let out_id = state.core.outputs.insert(OutputRuntime {
            output,
            global,
            damage_tracker: dt,
            redraw_state: RedrawState::Idle,
            dpms_on: true,
            lock_surface: None,
            lock_backdrop_buffer: SolidColorBuffer::default(),
            special_dim_buffer: SolidColorBuffer::default(),
            render_elements_scratch,
            windows_scratch,
            outgoing_windows_scratch: Vec::new(),
            blur_state: OutputBlurState::default(),
            workspace_anim: None,
            special_dim_anim: AnimTrack::settled(0.0),
            has_active_animations: false,
            xray_throttle_timer_armed: false,
        });
        state.core.layout.apply(LayoutOp::AddOutput {
            id: out_id,
            logical_rect: LogicalRect::new(0.0, 0.0, 1920.0, 1080.0),
            scale: OutputScale::new(1.0),
        });

        assert_eq!(state.resolve_desired_keyboard_focus(None), None);
        Ok(())
    }

    fn find_first_u32_event_arg(buf: &[u8], target_obj: u32, target_opcode: u16) -> Option<u32> {
        let mut pos = 0_usize;
        while pos + 8 <= buf.len() {
            let obj_id = u32::from_ne_bytes(buf.get(pos..pos + 4)?.try_into().ok()?);
            let hdr = u32::from_ne_bytes(buf.get(pos + 4..pos + 8)?.try_into().ok()?);
            let size = (hdr >> 16) as usize;
            let opcode = (hdr & 0xFFFF) as u16;
            if size < 8 || pos + size > buf.len() {
                break;
            }
            if obj_id == target_obj && opcode == target_opcode && size >= 12 {
                return Some(u32::from_ne_bytes(
                    buf.get(pos + 8..pos + 12)?.try_into().ok()?,
                ));
            }
            pos += size;
        }
        None
    }

    #[test]
    fn mapped_window_idle_inhibitor_tracks_workspace_visibility_dpms_and_session_lock()
    -> Result<(), String> {
        use smithay::{
            backend::renderer::{damage::OutputDamageTracker, element::solid::SolidColorBuffer},
            output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
            utils::Transform,
            wayland::idle_inhibit::IdleInhibitHandler,
        };
        use soopr_core::{
            animation::AnimTrack,
            geometry::{LogicalRect, OutputScale},
            layout::LayoutOp,
        };

        use crate::{
            backend::RedrawState, render::blur::OutputBlurState, render::init_output_scratch,
            state::OutputRuntime,
        };

        let (_evt_loop, mut display, mut state) = State::new_headless_for_test()?;

        // Add an awake headless output so Workspace 1 is visible.
        let output = Output::new(
            String::from("eDP-1"),
            PhysicalProperties {
                size: (300, 190).into(),
                subpixel: Subpixel::Unknown,
                make: String::from("Test"),
                model: String::from("Panel"),
                serial_number: String::from("1"),
            },
        );
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        let global = output.create_global::<State>(&state.core.display_handle);
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Fractional(1.0)),
            Some((0, 0).into()),
        );
        let dt = OutputDamageTracker::from_output(&output);
        let (render_elements_scratch, windows_scratch) = init_output_scratch();
        let out_id = state.core.outputs.insert(OutputRuntime {
            output,
            global,
            damage_tracker: dt,
            redraw_state: RedrawState::Idle,
            dpms_on: true,
            lock_surface: None,
            lock_backdrop_buffer: SolidColorBuffer::default(),
            special_dim_buffer: SolidColorBuffer::default(),
            render_elements_scratch,
            windows_scratch,
            outgoing_windows_scratch: Vec::new(),
            blur_state: OutputBlurState::default(),
            workspace_anim: None,
            special_dim_anim: AnimTrack::settled(0.0),
            has_active_animations: false,
            xray_throttle_timer_armed: false,
        });
        state.core.layout.apply(LayoutOp::AddOutput {
            id: out_id,
            logical_rect: LogicalRect::new(0.0, 0.0, 1920.0, 1080.0),
            scale: OutputScale::new(1.0),
        });

        let (mut peer, wl_surface) = spawn_test_client_surface(&mut display, &mut state)?;

        // Query registry sequentially on `new_id = 5` (since client allocated 1..=4 so far).
        let get_reg = [
            1_u32.to_ne_bytes(),
            ((12_u32 << 16) | 1_u32).to_ne_bytes(),
            5_u32.to_ne_bytes(),
        ]
        .concat();
        peer.write_all(&get_reg).map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        let mut reg_buf = vec![0_u8; 16_384];
        let rn = peer.read(&mut reg_buf).map_err(|e| e.to_string())?;
        let find_on_5 = |iface: &str| -> Option<u32> {
            let buf = reg_buf.get(..rn).unwrap_or(&[]);
            let mut pos = 0_usize;
            while pos + 8 <= buf.len() {
                let obj_id = u32::from_ne_bytes(buf.get(pos..pos + 4)?.try_into().ok()?);
                let hdr = u32::from_ne_bytes(buf.get(pos + 4..pos + 8)?.try_into().ok()?);
                let size = (hdr >> 16) as usize;
                let opcode = hdr & 0xFFFF;
                if size < 8 || pos + size > buf.len() {
                    break;
                }
                if obj_id == 5 && opcode == 0 && size >= 20 {
                    let gname = u32::from_ne_bytes(buf.get(pos + 8..pos + 12)?.try_into().ok()?);
                    let slen =
                        u32::from_ne_bytes(buf.get(pos + 12..pos + 16)?.try_into().ok()?) as usize;
                    let s_start = pos + 16;
                    let s_end = s_start + slen.saturating_sub(1);
                    if s_end <= pos + size
                        && std::str::from_utf8(buf.get(s_start..s_end)?).ok() == Some(iface)
                    {
                        return Some(gname);
                    }
                }
                pos += size;
            }
            None
        };

        let spb_global = find_on_5("wp_single_pixel_buffer_manager_v1")
            .ok_or_else(|| String::from("wp_single_pixel_buffer_manager_v1 missing"))?;
        let xdg_global =
            find_on_5("xdg_wm_base").ok_or_else(|| String::from("xdg_wm_base missing"))?;

        // Bind `wp_single_pixel_buffer_manager_v1` (id = 6) and `xdg_wm_base` (id = 7),
        // create `xdg_surface` (id = 8) + `xdg_toplevel` (id = 9), and send initial empty commit!
        let mut setup = Vec::with_capacity(140);
        setup.extend_from_slice(&5_u32.to_ne_bytes());
        setup.extend_from_slice(&(60_u32 << 16).to_ne_bytes());
        setup.extend_from_slice(&spb_global.to_ne_bytes());
        setup.extend_from_slice(&34_u32.to_ne_bytes());
        setup.extend_from_slice(b"wp_single_pixel_buffer_manager_v1\0\0\0");
        setup.extend_from_slice(&1_u32.to_ne_bytes());
        setup.extend_from_slice(&6_u32.to_ne_bytes());

        setup.extend_from_slice(&5_u32.to_ne_bytes());
        setup.extend_from_slice(&(36_u32 << 16).to_ne_bytes());
        setup.extend_from_slice(&xdg_global.to_ne_bytes());
        setup.extend_from_slice(&12_u32.to_ne_bytes());
        setup.extend_from_slice(b"xdg_wm_base\0");
        setup.extend_from_slice(&6_u32.to_ne_bytes());
        setup.extend_from_slice(&7_u32.to_ne_bytes());

        setup.extend_from_slice(&7_u32.to_ne_bytes());
        setup.extend_from_slice(&((16_u32 << 16) | 2_u32).to_ne_bytes());
        setup.extend_from_slice(&8_u32.to_ne_bytes());
        setup.extend_from_slice(&4_u32.to_ne_bytes());

        setup.extend_from_slice(&8_u32.to_ne_bytes());
        setup.extend_from_slice(&((12_u32 << 16) | 1_u32).to_ne_bytes());
        setup.extend_from_slice(&9_u32.to_ne_bytes());

        setup.extend_from_slice(&4_u32.to_ne_bytes());
        setup.extend_from_slice(&((8_u32 << 16) | 6_u32).to_ne_bytes());

        peer.write_all(&setup).map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        let mut cfg_buf = [0_u8; 1024];
        let cn = peer.read(&mut cfg_buf).map_err(|e| e.to_string())?;
        let serial = find_first_u32_event_arg(cfg_buf.get(..cn).unwrap_or(&[]), 8, 0)
            .ok_or_else(|| String::from("xdg_surface.configure serial missing"))?;

        // Ack configure + create 1x1 RGBA buffer (id = 10) + attach + commit to map window on Workspace 1!
        let mut map_pkt = Vec::with_capacity(68);
        map_pkt.extend_from_slice(&8_u32.to_ne_bytes());
        map_pkt.extend_from_slice(&((12_u32 << 16) | 4_u32).to_ne_bytes());
        map_pkt.extend_from_slice(&serial.to_ne_bytes());

        map_pkt.extend_from_slice(&6_u32.to_ne_bytes());
        map_pkt.extend_from_slice(&((28_u32 << 16) | 1_u32).to_ne_bytes());
        map_pkt.extend_from_slice(&10_u32.to_ne_bytes());
        map_pkt.extend_from_slice(&u32::MAX.to_ne_bytes());
        map_pkt.extend_from_slice(&0_u32.to_ne_bytes());
        map_pkt.extend_from_slice(&0_u32.to_ne_bytes());
        map_pkt.extend_from_slice(&u32::MAX.to_ne_bytes());

        map_pkt.extend_from_slice(&4_u32.to_ne_bytes());
        map_pkt.extend_from_slice(&((20_u32 << 16) | 1_u32).to_ne_bytes());
        map_pkt.extend_from_slice(&10_u32.to_ne_bytes());
        map_pkt.extend_from_slice(&0_i32.to_ne_bytes());
        map_pkt.extend_from_slice(&0_i32.to_ne_bytes());

        map_pkt.extend_from_slice(&4_u32.to_ne_bytes());
        map_pkt.extend_from_slice(&((8_u32 << 16) | 6_u32).to_ne_bytes());

        peer.write_all(&map_pkt).map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;

        // 1. Create idle inhibitor on mapped visible window on Workspace 1 -> INHIBITED!
        IdleInhibitHandler::inhibit(&mut state, wl_surface);
        assert!(state.core.idle.effective_inhibited);
        assert!(state.core.protocols.idle_notifier_state.is_inhibited());

        // 2. Switch to Workspace 2 (Workspace 1 now hidden!) -> NOT inhibited!
        state.apply_workspace_layout_op_animated(LayoutOp::SwitchWorkspace {
            output: Some(out_id),
            index: 2,
        });
        assert!(!state.core.idle.effective_inhibited);
        assert!(!state.core.protocols.idle_notifier_state.is_inhibited());

        // 3. Switch back to Workspace 1 -> INHIBITED again!
        state.apply_workspace_layout_op_animated(LayoutOp::SwitchWorkspace {
            output: Some(out_id),
            index: 1,
        });
        assert!(state.core.idle.effective_inhibited);
        assert!(state.core.protocols.idle_notifier_state.is_inhibited());

        // 4. Turn DPMS off -> NOT inhibited!
        if let Some(rt) = state.core.outputs.get_mut(out_id) {
            rt.dpms_on = false;
        }
        state.refresh_idle_inhibition();
        assert!(!state.core.idle.effective_inhibited);

        // 5. Turn DPMS back on -> INHIBITED!
        if let Some(rt) = state.core.outputs.get_mut(out_id) {
            rt.dpms_on = true;
        }
        state.refresh_idle_inhibition();
        assert!(state.core.idle.effective_inhibited);

        // 6. Lock session (`ext-session-lock-v1`) -> background window occluded -> NOT inhibited!
        state.core.session_lock.phase = SessionLockPhase::Defunct;
        state.refresh_idle_inhibition();
        assert!(!state.core.idle.effective_inhibited);
        assert!(!state.core.protocols.idle_notifier_state.is_inhibited());

        // 7. Unlock session -> visible again -> INHIBITED!
        state.core.session_lock.phase = SessionLockPhase::Unlocked;
        state.refresh_idle_inhibition();
        assert!(state.core.idle.effective_inhibited);
        assert!(state.core.protocols.idle_notifier_state.is_inhibited());
        Ok(())
    }
}
