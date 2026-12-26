use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use soopr_core::animation::ClockSource;

/// Deterministic compositor clock synchronized once per `calloop` dispatch cycle
/// so all animation tracks within a single frame observe an identical timestamp.
#[derive(Debug, Clone)]
pub struct CompositorClock {
    inner: Rc<Cell<Duration>>,
    mono_origin: Instant,
    // Wall and animation time at the last speed change, plus duration multiplier.
    motion: Rc<Cell<(Duration, Duration, f64)>>,
}

impl ClockSource for CompositorClock {
    #[inline]
    fn now(&self) -> Duration {
        self.inner.get()
    }
}

impl CompositorClock {
    #[must_use]
    pub fn new_live() -> Self {
        Self {
            inner: Rc::new(Cell::new(Duration::ZERO)),
            mono_origin: Instant::now(),
            motion: Rc::new(Cell::new((Duration::ZERO, Duration::ZERO, 1.))),
        }
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn new_mock(initial: Duration) -> Self {
        Self {
            inner: Rc::new(Cell::new(initial)),
            mono_origin: Instant::now(),
            motion: Rc::new(Cell::new((Duration::ZERO, Duration::ZERO, 1.))),
        }
    }

    /// Synchronizes the cached timestamp with monotonic wall elapsed time once per event-loop tick.
    pub fn sync_live(&self) {
        self.inner
            .set(self.inner.get().max(self.mono_origin.elapsed()));
    }

    /// Animation tracks keep their baseline durations. Rebase their monotonic
    /// timeline at the exact current sample, including during reversals.
    pub fn animation_now(&self) -> Duration {
        let (wall, visual, scale) = self.motion.get();
        visual.saturating_add(self.now().saturating_sub(wall).div_f64(scale))
    }

    pub fn set_scale(&self, scale: f64) {
        if self.motion.get().2 != scale {
            self.motion.set((self.now(), self.animation_now(), scale));
        }
    }

    pub fn wall_duration(&self, baseline: Duration) -> Duration {
        baseline.mul_f64(self.motion.get().2)
    }

    /// Advances the clock manually for deterministic unit/property tests.
    #[allow(dead_code)]
    pub fn advance_mock(&self, delta: Duration) {
        self.inner.set(self.inner.get().saturating_add(delta));
    }

    #[inline]
    #[must_use]
    pub fn now(&self) -> Duration {
        self.inner.get()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::CompositorClock;

    #[test]
    fn mock_clock_advances_deterministically() {
        let clock = CompositorClock::new_mock(Duration::from_millis(10));
        assert_eq!(clock.now(), Duration::from_millis(10));
        clock.advance_mock(Duration::from_millis(16));
        assert_eq!(clock.now(), Duration::from_millis(26));
    }

    #[test]
    fn scale_changes_preserve_progress_and_real_deadlines() {
        use soopr_core::animation::{AnimTrack, CubicBezier};
        let ms = Duration::from_millis;
        let clock = CompositorClock::new_mock(ms(0));
        for scale in [0.25, 0.5, 1., 1.5, 2., 4., 8.] {
            let start = clock.animation_now();
            clock.set_scale(scale);
            let mut track = AnimTrack::start(0_f32, 1., start, ms(200), CubicBezier::LINEAR);
            let wall = clock.now();
            clock.advance_mock(ms(100).mul_f64(scale));
            let mid = clock.animation_now();
            assert_eq!(mid, start + ms(100));
            assert_eq!(clock.now() - wall, ms(100).mul_f64(scale));
            let sample = track.tick(mid);
            clock.set_scale(1.5);
            track.retarget(0., clock.animation_now(), ms(200), CubicBezier::LINEAR);
            assert_eq!(track.tick(clock.animation_now()), sample);
            clock.advance_mock(ms(299));
            assert!(!track.is_complete_at(clock.animation_now()));
            clock.advance_mock(ms(1));
            assert_eq!(track.tick(clock.animation_now()), 0.);
            assert!(track.is_complete());
        }
    }

    #[test]
    fn live_clock_sync_is_monotonic() {
        let clock = CompositorClock::new_live();
        let t0 = clock.now();
        clock.sync_live();
        let t1 = clock.now();
        assert!(t1 >= t0);
    }
}
