//! 6-Step S3 Suspend/Resume & `systemd-logind` Inhibitor Coordinator (`01_ARCHITECTURE.md` §4.1, M4).
//!
//! `libseat::SessionEvent::PauseSession` does NOT fire when Linux enters S3 / `s2idle` sleep.
//! Without explicit coordination against `org.freedesktop.login1.Manager.PrepareForSleep`:
//! 1. `nvidia-suspend.service` revokes GPU access while KMS commits are still in flight (`os error 13`);
//! 2. Laptop lid bounce on wake can trigger an un-inhibited double-sleep if `Inhibit` is deferred;
//! 3. Lockscreen / statusbar clients freeze if `frame_callbacks` sitting in `PENDING` state are not drained.

use std::{
    os::fd::OwnedFd,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::Duration,
};

use smithay::{
    backend::renderer::damage::OutputDamageTracker,
    reexports::calloop::{
        LoopHandle, RegistrationToken,
        channel::{Event as ChannelEvent, Sender as CalloopSender, channel},
        timer::{TimeoutAction, Timer},
    },
};
use zbus::{
    MatchRule,
    blocking::{Connection, MessageIterator},
    message::Type as MessageType,
};

use crate::{backend::Backend, render::drain_current_and_pending_frame_callbacks, state::State};

/// Hard ceiling (`5 seconds`) allowed for KMS/libinput pre-sleep cleanup before dropping the
/// `systemd-logind` delay inhibitor FD (`01_ARCHITECTURE.md` §4.1 item 2).
pub const PRE_SLEEP_KMS_TIMEOUT: Duration = Duration::from_secs(5);

/// Delay after wake (`250 ms`) to re-probe connectors & schedule a follow-up full-frame redraw
/// once DisplayPort SST/MST link training stabilizes (`01_ARCHITECTURE.md` §4.1 Step 6).
const POST_WAKE_DP_LINK_TRAINING_DELAY: Duration = Duration::from_millis(250);

/// Events delivered from the `systemd-logind` D-Bus listener to the single-threaded `calloop` loop.
#[derive(Debug)]
pub enum SleepSignalEvent {
    /// `PrepareForSleep(true)`: pause KMS/leases/libinput and send `()` on `ack` when quiescent.
    GoingToSleep { ack: SyncSender<()> },
    /// `PrepareForSleep(false)`: new delay inhibitor has ALREADY been synchronously acquired!
    WokeUp,
}

/// Trait abstracting the `org.freedesktop.login1.Manager` inhibitor & signal stream so the 6-step
/// coordinator and 5-second hard timeout can be deterministically unit-tested without root D-Bus.
pub trait SleepBackendOps: Send + 'static {
    type InhibitorToken: Send;

    fn acquire_delay_inhibitor(&mut self) -> Result<Self::InhibitorToken, String>;
    fn next_prepare_for_sleep(&mut self) -> Option<bool>;
}

struct LogindDbusOps {
    conn: Connection,
    signals: MessageIterator,
}

impl LogindDbusOps {
    fn connect() -> Result<Self, String> {
        let conn = Connection::system()
            .map_err(|err| format!("failed to connect to system D-Bus: {err}"))?;
        let rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .interface("org.freedesktop.login1.Manager")
            .map_err(|err| format!("invalid D-Bus interface match: {err}"))?
            .member("PrepareForSleep")
            .map_err(|err| format!("invalid D-Bus member match: {err}"))?
            .path("/org/freedesktop/login1")
            .map_err(|err| format!("invalid D-Bus path match: {err}"))?
            .build();
        let signals = MessageIterator::for_match_rule(rule, &conn, Some(16))
            .map_err(|err| format!("failed to subscribe to PrepareForSleep signal: {err}"))?;
        Ok(Self { conn, signals })
    }
}

fn inhibit(conn: &Connection, what: &str, why: &str, mode: &str) -> Result<OwnedFd, String> {
    let reply = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &(what, "sooprwm", why, mode),
        )
        .map_err(|err| format!("logind Inhibit({what}, {mode}) failed: {err}"))?;
    let fd: zbus::zvariant::OwnedFd = reply.body().deserialize().map_err(|err| err.to_string())?;
    Ok(fd.into())
}

/// Never wait for the system bus on the compositor thread. Dropping the last
/// handle releases logind, even if the user toggles off before the reply.
pub fn block_idle_sleep() -> Arc<OnceLock<OwnedFd>> {
    let token = Arc::new(OnceLock::new());
    let pending = Arc::downgrade(&token);
    let acquire = move || {
        let result = Connection::system()
            .map_err(|err| err.to_string())
            .and_then(|conn| inhibit(&conn, "idle:sleep", "Caffeine", "block"));
        match result {
            Ok(fd) => {
                if let Some(slot) = pending.upgrade() {
                    let _ = slot.set(fd);
                }
            }
            Err(error) => tracing::warn!(%error, "Caffeine limited to compositor idle inhibition"),
        }
    };
    if let Err(error) = thread::Builder::new()
        .name("caffeine".into())
        .spawn(acquire)
    {
        tracing::warn!(%error, "Could not request logind inhibitor");
    }
    token
}

impl SleepBackendOps for LogindDbusOps {
    type InhibitorToken = OwnedFd;

    fn acquire_delay_inhibitor(&mut self) -> Result<Self::InhibitorToken, String> {
        inhibit(
            &self.conn,
            "sleep",
            "Release DRM/KMS resources before sleep",
            "delay",
        )
    }

    fn next_prepare_for_sleep(&mut self) -> Option<bool> {
        for msg_res in &mut self.signals {
            match msg_res {
                Ok(msg) => {
                    if let Ok(going_down) = msg.body().deserialize::<bool>() {
                        return Some(going_down);
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "D-Bus PrepareForSleep stream ended");
                    return None;
                }
            }
        }
        None
    }
}

/// Active `systemd-logind` S3 sleep coordinator registered on `calloop`.
pub struct SleepMonitor {
    shutdown: Arc<AtomicBool>,
    channel_token: Option<RegistrationToken>,
}

impl Drop for SleepMonitor {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

impl SleepMonitor {
    /// Connects to `systemd-logind`, acquires the startup `"sleep"` `"delay"` inhibitor (Step 1),
    /// and registers the `calloop` handler for `PrepareForSleep` transitions.
    pub fn start(loop_handle: &LoopHandle<'static, State>) -> Option<Self> {
        let mut ops = match LogindDbusOps::connect() {
            Ok(ops) => ops,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "systemd-logind D-Bus unavailable; S3 PrepareForSleep inhibitor disabled"
                );
                return None;
            }
        };

        // Step 1: Acquire startup delay inhibitor synchronously before entering the event loop.
        let initial_inhibitor = match ops.acquire_delay_inhibitor() {
            Ok(fd) => {
                tracing::info!("Acquired systemd-logind S3 sleep delay inhibitor");
                Some(fd)
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Could not acquire initial logind sleep inhibitor; continuing to listen for PrepareForSleep"
                );
                None
            }
        };

        let (tx, rx) = channel::<SleepSignalEvent>();
        let channel_token = match loop_handle.insert_source(rx, |evt, (), state| {
            if let ChannelEvent::Msg(sig) = evt {
                match sig {
                    SleepSignalEvent::GoingToSleep { ack } => {
                        handle_prepare_for_sleep_enter(state);
                        let _ = ack.send(());
                    }
                    SleepSignalEvent::WokeUp => {
                        handle_prepare_for_sleep_wake(state);
                    }
                }
            }
        }) {
            Ok(tok) => tok,
            Err(err) => {
                tracing::warn!(error = %err, "Failed to register SleepMonitor channel in calloop");
                return None;
            }
        };

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_worker = Arc::clone(&shutdown);

        if let Err(err) = thread::Builder::new()
            .name(String::from("soopr-sleep"))
            .spawn(move || {
                run_sleep_coordinator_loop(
                    ops,
                    initial_inhibitor,
                    tx,
                    PRE_SLEEP_KMS_TIMEOUT,
                    &shutdown_worker,
                );
            })
        {
            tracing::warn!(error = %err, "Failed to spawn S3 sleep coordinator thread");
            loop_handle.remove(channel_token);
            return None;
        }

        Some(Self {
            shutdown,
            channel_token: Some(channel_token),
        })
    }

    pub fn unregister(&mut self, loop_handle: &LoopHandle<'static, State>) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(tok) = self.channel_token.take() {
            loop_handle.remove(tok);
        }
    }
}

/// Core 6-step sleep inhibitor state machine loop (`01_ARCHITECTURE.md` §4.1 Steps 1–3).
pub fn run_sleep_coordinator_loop<B: SleepBackendOps>(
    mut ops: B,
    mut held_inhibitor: Option<B::InhibitorToken>,
    tx: CalloopSender<SleepSignalEvent>,
    kms_cleanup_timeout: Duration,
    shutdown: &AtomicBool,
) {
    while !shutdown.load(Ordering::Acquire) {
        let Some(going_down) = ops.next_prepare_for_sleep() else {
            break;
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        if going_down {
            // Step 2: Notify main `calloop` thread to wake DPMS-off CRTCs briefly and pause
            // DRM leases + libinput + KMS surfaces, bounded by a hard 5-second timeout!
            let (ack_tx, ack_rx) = mpsc::sync_channel::<()>(1);
            if tx
                .send(SleepSignalEvent::GoingToSleep { ack: ack_tx })
                .is_ok()
                && ack_rx.recv_timeout(kms_cleanup_timeout).is_err()
            {
                tracing::warn!(
                    timeout_ms = kms_cleanup_timeout.as_millis(),
                    "Pre-sleep KMS cleanup hit hard timeout; force-dropping sleep inhibitor FD so OS can suspend"
                );
            }
            // Drop inhibitor FD unconditionally so kernel enters S3 / s2idle.
            drop(held_inhibitor.take());
            tracing::info!("Released systemd-logind sleep delay inhibitor; system entering S3");
        } else {
            // Step 3: SYNCHRONOUSLY re-acquire delay inhibitor right inside the signal handler
            // BEFORE notifying the event loop (zero gap against lid-bounce double-sleep!).
            match ops.acquire_delay_inhibitor() {
                Ok(new_token) => {
                    held_inhibitor = Some(new_token);
                    tracing::info!(
                        "Synchronously re-acquired systemd-logind sleep inhibitor on wake"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Failed to re-acquire systemd-logind sleep inhibitor after wake"
                    );
                }
            }
            if tx.send(SleepSignalEvent::WokeUp).is_err() {
                break;
            }
        }
    }
}

/// Executes Step 2 on the `calloop` thread when `PrepareForSleep(true)` arrives.
pub fn handle_prepare_for_sleep_enter(state: &mut State) {
    if !matches!(&state.backend, Backend::Tty(tty) if !tty.is_suspending) {
        return;
    }

    tracing::info!("PrepareForSleep(true): stabilizing DPMS and pausing KMS/leases/libinput");
    state.release_all_pressed_keys();
    state.confirm_pending_session_lock_all();

    let Backend::Tty(ref mut tty) = state.backend else {
        return;
    };

    // Step 2a (`01_ARCHITECTURE.md` §4.1): If monitors have been in DPMS-off (`dpms_on == false`),
    // briefly wake/reset CRTC state on active devices prior to suspending GPU access so NVIDIA GSP
    // firmware does not hang when `nvidia-suspend.service` runs.
    let had_dpms_off = state.core.outputs.values().any(|rt| !rt.dpms_on);
    if had_dpms_off && tty.session_active {
        for dev in tty.devices.values_mut() {
            if dev.drm_output_manager.device().is_active() {
                for surf in dev.surfaces.values_mut() {
                    let _ = surf.drm_output.commit_frame();
                }
            }
        }
    }

    tty.is_suspending = true;
    tty.any_output_awake = false;

    // Cancel any pending estimated-VBlank timers so nothing fires while suspended.
    for (_, out_rt) in &mut state.core.outputs {
        out_rt.redraw_state.reset_to_idle(&state.core.loop_handle);
    }

    // Suspend all active VR `wp-drm-lease-v1` leases, pause `libinput`, and pause `DrmOutputManager`s.
    tty.libinput.suspend();

    for (node, dev) in &mut tty.devices {
        dev.active_leases.clear();
        if let Some(lease_state) = state.core.protocols.drm_lease_states.get_mut(node) {
            lease_state.suspend();
        }
        dev.drm_output_manager.pause();
    }
}

/// Executes Steps 4, 5, and 6 on the `calloop` thread when `PrepareForSleep(false)` arrives.
pub fn handle_prepare_for_sleep_wake(state: &mut State) {
    {
        let Backend::Tty(ref mut tty) = state.backend else {
            return;
        };
        tracing::info!(
            "PrepareForSleep(false): resetting KMS swapchains, draining dual frame callbacks, and resuming"
        );

        tty.is_suspending = false;
        // Step 4: Guard against stale post-resume kernel VBlank events until first valid commit!
        tty.ignore_bogus_vblank = true;

        if tty.session_active {
            if let Err(err) = tty.libinput.resume() {
                tracing::error!(error = ?err, "Failed to resume libinput after S3 wake");
            }

            for (node, dev) in &mut tty.devices {
                let mut locked = dev.drm_output_manager.lock();
                if let Err(err) = locked.activate(false) {
                    tracing::warn!(
                        ?node,
                        error = %err,
                        "Optimistic DRM activate(false) failed post-resume; retrying with state reset"
                    );
                    if let Err(reset_err) = locked.activate(true) {
                        tracing::error!(?node, error = %reset_err, "DRM activate(true) failed post-resume");
                    }
                }
                drop(locked);

                if let Some(lease_state) = state.core.protocols.drm_lease_states.get_mut(node) {
                    lease_state.resume::<State>();
                }

                for surf in dev.surfaces.values_mut() {
                    surf.drm_output.reset_buffers();
                    surf.direct_scanout_active = false;
                }
            }
        }

        for (_, out_rt) in &mut state.core.outputs {
            out_rt.damage_tracker = OutputDamageTracker::from_output(&out_rt.output);
            out_rt.redraw_state.reset_to_idle(&state.core.loop_handle);
        }

        tty.any_output_awake = state.core.outputs.values().any(|rt| rt.dpms_on);
    }

    // Step 5: Drain frame callbacks from BOTH `CURRENT` and `PENDING` surface states!
    drain_current_and_pending_frame_callbacks(&state.core);

    // Step 6: Schedule immediate full-frame redraw + delayed DisplayPort link-training rescan.
    state.schedule_all_outputs_redraw();

    let _ = state.core.loop_handle.insert_source(
        Timer::from_duration(POST_WAKE_DP_LINK_TRAINING_DELAY),
        |_, (), state| {
            if let Backend::Tty(ref tty) = state.backend
                && tty.session_active
                && !tty.is_suspending
            {
                let nodes: Vec<_> = tty.devices.keys().copied().collect();
                for node in nodes {
                    crate::backend::tty::kms::rescan_drm_device(state, node);
                }
                state.schedule_all_outputs_redraw();
            }
            TimeoutAction::Drop
        },
    );
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use smithay::reexports::calloop::{
        EventLoop,
        channel::{Event as ChannelEvent, channel},
    };

    use super::{SleepBackendOps, SleepSignalEvent, run_sleep_coordinator_loop};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RecordedOp {
        InhibitAcquired(u32),
        InhibitDropped(u32),
        EventLoopSawGoingToSleep,
        EventLoopSawWokeUp,
    }

    struct TrackedToken {
        id: u32,
        log: Arc<Mutex<Vec<RecordedOp>>>,
    }

    impl Drop for TrackedToken {
        fn drop(&mut self) {
            if let Ok(mut g) = self.log.lock() {
                g.push(RecordedOp::InhibitDropped(self.id));
            }
        }
    }

    struct MockSleepBackend {
        next_id: u32,
        signals: VecDeque<bool>,
        log: Arc<Mutex<Vec<RecordedOp>>>,
        shutdown_gate: Option<Arc<AtomicBool>>,
    }

    impl SleepBackendOps for MockSleepBackend {
        type InhibitorToken = TrackedToken;

        fn acquire_delay_inhibitor(&mut self) -> Result<Self::InhibitorToken, String> {
            self.next_id += 1;
            let id = self.next_id;
            if let Ok(mut g) = self.log.lock() {
                g.push(RecordedOp::InhibitAcquired(id));
            }
            Ok(TrackedToken {
                id,
                log: Arc::clone(&self.log),
            })
        }

        fn next_prepare_for_sleep(&mut self) -> Option<bool> {
            if let Some(sig) = self.signals.pop_front() {
                return Some(sig);
            }
            if let Some(ref gate) = self.shutdown_gate {
                while !gate.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            None
        }
    }

    #[test]
    fn six_step_sleep_protocol_reacquires_inhibitor_synchronously_before_wake_event()
    -> Result<(), String> {
        let log = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut backend = MockSleepBackend {
            next_id: 0,
            signals: VecDeque::from([true, false]),
            log: Arc::clone(&log),
            shutdown_gate: Some(Arc::clone(&shutdown)),
        };
        let initial = Some(backend.acquire_delay_inhibitor()?);

        let mut event_loop: EventLoop<'static, ()> =
            EventLoop::try_new().map_err(|e| e.to_string())?;
        let (tx, rx) = channel::<SleepSignalEvent>();
        let log_cb = Arc::clone(&log);

        event_loop
            .handle()
            .insert_source(rx, move |evt, (), ()| {
                if let ChannelEvent::Msg(sig) = evt {
                    match sig {
                        SleepSignalEvent::GoingToSleep { ack } => {
                            if let Ok(mut g) = log_cb.lock() {
                                g.push(RecordedOp::EventLoopSawGoingToSleep);
                            }
                            let _ = ack.send(());
                        }
                        SleepSignalEvent::WokeUp => {
                            if let Ok(mut g) = log_cb.lock() {
                                g.push(RecordedOp::EventLoopSawWokeUp);
                            }
                        }
                    }
                }
            })
            .map_err(|e| e.to_string())?;

        let shutdown_worker = Arc::clone(&shutdown);
        let worker = thread::spawn(move || {
            run_sleep_coordinator_loop(
                backend,
                initial,
                tx,
                Duration::from_secs(1),
                &shutdown_worker,
            );
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut ())
                .map_err(|e| e.to_string())?;
            let done = log
                .lock()
                .map(|g| g.contains(&RecordedOp::EventLoopSawWokeUp))
                .unwrap_or(false);
            if done {
                break;
            }
        }
        shutdown.store(true, Ordering::Release);
        let _ = worker.join();

        let recorded = log.lock().map_err(|e| e.to_string())?.clone();
        // Exact required causal ordering:
        // 1. Startup Inhibit(1) acquired
        // 2. PrepareForSleep(true) -> EventLoop cleans up KMS -> Inhibit(1) dropped
        // 3. PrepareForSleep(false) -> Inhibit(2) synchronously acquired BEFORE EventLoopSawWokeUp!
        // 4. Worker exit drops Inhibit(2)
        assert_eq!(
            recorded,
            vec![
                RecordedOp::InhibitAcquired(1),
                RecordedOp::EventLoopSawGoingToSleep,
                RecordedOp::InhibitDropped(1),
                RecordedOp::InhibitAcquired(2),
                RecordedOp::EventLoopSawWokeUp,
                RecordedOp::InhibitDropped(2),
            ]
        );
        Ok(())
    }

    #[test]
    fn stalled_kms_cleanup_enforces_hard_timeout_and_releases_inhibitor() -> Result<(), String> {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut backend = MockSleepBackend {
            next_id: 0,
            signals: VecDeque::from([true]),
            log: Arc::clone(&log),
            shutdown_gate: None,
        };
        let initial = Some(backend.acquire_delay_inhibitor()?);
        let (tx, _rx_stalled) = channel::<SleepSignalEvent>();
        let shutdown = AtomicBool::new(false);

        let started = Instant::now();
        run_sleep_coordinator_loop(backend, initial, tx, Duration::from_millis(45), &shutdown);
        let elapsed = started.elapsed();

        assert!(
            elapsed >= Duration::from_millis(40) && elapsed < Duration::from_secs(2),
            "expected hard timeout around 45ms, got {elapsed:?}"
        );
        let recorded = log.lock().map_err(|e| e.to_string())?.clone();
        assert_eq!(
            recorded,
            vec![
                RecordedOp::InhibitAcquired(1),
                RecordedOp::InhibitDropped(1),
            ]
        );
        Ok(())
    }
}
