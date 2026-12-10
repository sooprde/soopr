pub mod tty;
pub mod winit;

use smithay::reexports::{
    calloop::{LoopHandle, RegistrationToken},
    wayland_server::protocol::wl_surface::WlSurface,
};

use self::{tty::TtyBackend, winit::WinitBackend};

/// Static backend enum (avoiding `Box<dyn Backend>` dynamic dispatch and lifetime erasure).
#[expect(
    clippy::large_enum_variant,
    reason = "Static enum stored once inside top-level `State` (`01_ARCHITECTURE.md` §3.1)"
)]
pub enum Backend {
    Winit(WinitBackend),
    Tty(TtyBackend),
    #[cfg(test)]
    Headless,
}

impl Backend {
    pub fn early_import(&mut self, surface: &WlSurface) {
        match self {
            Self::Winit(_) => {}
            Self::Tty(tty) => tty.early_import_if_awake(surface),
            #[cfg(test)]
            Self::Headless => {}
        }
    }
}

/// Per-output independent refresh state machine supporting mixed-Hz setups without global locks.
#[derive(Debug, Default)]
pub enum RedrawState {
    #[default]
    Idle,
    /// Redraw is scheduled to execute at the end of the current `calloop` dispatch tick.
    Queued,
    /// Atomic page-flip has been submitted; awaiting hardware VBlank completion.
    WaitingForVBlank { redraw_needed: bool },
    /// Previous frame produced zero damage (`EmptyFrame`); pacing timer active.
    WaitingForEstimatedVBlank {
        token: RegistrationToken,
        redraw_needed: bool,
    },
}

impl RedrawState {
    /// Requests a redraw on this output. Returns `true` when the caller should schedule an
    /// immediate/end-of-tick render callback.
    pub fn queue_redraw<T>(&mut self, loop_handle: &LoopHandle<'_, T>) -> bool {
        match std::mem::take(self) {
            Self::Idle => {
                *self = Self::Queued;
                true
            }
            Self::Queued => {
                *self = Self::Queued;
                false
            }
            Self::WaitingForVBlank { .. } => {
                *self = Self::WaitingForVBlank {
                    redraw_needed: true,
                };
                false
            }
            Self::WaitingForEstimatedVBlank { token, .. } => {
                loop_handle.remove(token);
                *self = Self::Queued;
                true
            }
        }
    }

    /// Cancels any active estimated-VBlank timer and resets the state machine to `Idle`.
    pub fn reset_to_idle<T>(&mut self, loop_handle: &LoopHandle<'_, T>) {
        if let Self::WaitingForEstimatedVBlank { token, .. } = std::mem::take(self) {
            loop_handle.remove(token);
        }
        *self = Self::Idle;
    }

    /// Marks that a frame was submitted and is awaiting VBlank completion.
    pub fn mark_waiting_for_vblank(&mut self) {
        *self = Self::WaitingForVBlank {
            redraw_needed: false,
        };
    }

    /// Marks that the frame had zero damage and an estimated VBlank timer is active.
    pub fn mark_waiting_for_estimated_vblank(&mut self, token: RegistrationToken) {
        *self = Self::WaitingForEstimatedVBlank {
            token,
            redraw_needed: false,
        };
    }

    /// Flags that another frame is required for active animations at the next real or estimated
    /// VBlank without cancelling an already-armed estimated VBlank pacing timer.
    pub fn mark_animation_redraw_needed(&mut self) {
        match self {
            Self::WaitingForVBlank { redraw_needed }
            | Self::WaitingForEstimatedVBlank { redraw_needed, .. } => {
                *redraw_needed = true;
            }
            Self::Idle => {
                *self = Self::Queued;
            }
            Self::Queued => {}
        }
    }

    /// Completes a real or estimated VBlank cycle. Returns `true` if another redraw was queued
    /// while waiting and must now be scheduled.
    pub fn on_vblank(&mut self) -> bool {
        match std::mem::take(self) {
            Self::WaitingForVBlank { redraw_needed }
            | Self::WaitingForEstimatedVBlank { redraw_needed, .. } => {
                if redraw_needed {
                    *self = Self::Queued;
                    true
                } else {
                    *self = Self::Idle;
                    false
                }
            }
            other => {
                *self = other;
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use smithay::reexports::calloop::{
        EventLoop,
        timer::{TimeoutAction, Timer},
    };

    use super::RedrawState;

    #[test]
    fn redraw_state_machine_transitions_cleanly() -> Result<(), smithay::reexports::calloop::Error>
    {
        let event_loop: EventLoop<'static, ()> = EventLoop::try_new()?;
        let handle = event_loop.handle();

        let mut state = RedrawState::default();
        assert!(state.queue_redraw(&handle));
        assert!(!state.queue_redraw(&handle));

        state.mark_waiting_for_vblank();
        assert!(!state.queue_redraw(&handle));
        assert!(state.on_vblank());

        let token = handle.insert_source(
            Timer::from_duration(Duration::from_millis(16)),
            |_, (), ()| TimeoutAction::Drop,
        )?;
        state.mark_waiting_for_estimated_vblank(token);
        assert!(state.queue_redraw(&handle));

        let token2 = handle.insert_source(
            Timer::from_duration(Duration::from_millis(4)),
            |_, (), ()| TimeoutAction::Drop,
        )?;
        state.mark_waiting_for_estimated_vblank(token2);
        state.reset_to_idle(&handle);
        assert!(matches!(state, RedrawState::Idle));

        state.mark_waiting_for_vblank();
        assert!(!state.on_vblank());
        Ok(())
    }

    #[test]
    fn animation_vblank_loop_reaches_zero_fps_idle_on_completion() {
        use soopr_core::{
            animation::{ClockSource, CubicBezier, MockClock, PopinStyle, WindowAnimTrack},
            geometry::LogicalRect,
        };

        let clock = MockClock::new(Duration::ZERO);
        let target = LogicalRect::new(0.0, 0.0, 960.0, 1080.0);
        let mut track = WindowAnimTrack::new_open(
            target,
            1.0,
            [0.5, 0.6, 0.9, 1.0],
            [0.8, 0.6, 0.9, 1.0],
            clock.now(),
            Duration::from_millis(48),
            CubicBezier::SNAPPY,
            PopinStyle::Popin(0.85),
            Duration::from_millis(32),
            CubicBezier::SMOOTH,
        );

        let mut redraw = RedrawState::Queued;
        let mut frame_count = 0_u32;

        loop {
            let active = !track.is_complete_at(clock.now());
            let _sampled = track.tick(clock.now());
            frame_count += 1;

            redraw.mark_waiting_for_vblank();
            if active {
                redraw.mark_animation_redraw_needed();
            }

            if !redraw.on_vblank() {
                break;
            }
            clock.advance(Duration::from_millis(16));
            assert!(frame_count < 16);
        }

        assert!(frame_count >= 4);
        assert!(track.is_complete());
        assert!(matches!(redraw, RedrawState::Idle));
        assert!(!redraw.on_vblank());
    }
}
