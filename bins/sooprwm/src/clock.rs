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
        }
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn new_mock(initial: Duration) -> Self {
        Self {
            inner: Rc::new(Cell::new(initial)),
            mono_origin: Instant::now(),
        }
    }

    /// Synchronizes the cached timestamp with monotonic wall elapsed time once per event-loop tick.
    pub fn sync_live(&self) {
        self.inner.set(self.mono_origin.elapsed());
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
    fn live_clock_sync_is_monotonic() {
        let clock = CompositorClock::new_live();
        let t0 = clock.now();
        clock.sync_live();
        let t1 = clock.now();
        assert!(t1 >= t0);
    }
}
