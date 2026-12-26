//! A shake consists of five deliberate strokes on the same axis in 420 ms.
use std::{collections::VecDeque, time::Duration};

const WINDOW: Duration = Duration::from_millis(420);
const HOLD: Duration = Duration::from_millis(350);
const RISE: Duration = Duration::from_millis(110);
const FALL: Duration = Duration::from_millis(240);

#[derive(Default, Debug)]
struct Axis {
    strokes: VecDeque<(Duration, f64)>,
    pending: f64,
    last: Duration,
}

impl Axis {
    fn motion(&mut self, now: Duration, delta: f64) -> bool {
        if delta == 0. || !delta.is_finite() {
            return false;
        }
        if now.saturating_sub(self.last) > WINDOW {
            self.pending = 0.;
        }
        self.last = now;
        while self
            .strokes
            .front()
            .is_some_and(|(time, _)| now.saturating_sub(*time) > WINDOW)
        {
            self.strokes.pop_front();
        }
        // Integrate high-rate small events. An opposite excursion must cross
        // the dead band before it can count as a new stroke.
        self.pending += delta;
        if let Some((_, distance)) = self.strokes.back_mut()
            && self.pending.signum() == distance.signum()
        {
            *distance += self.pending;
            self.pending = 0.;
            return self.qualifies();
        }
        if self.pending.abs() < 24. {
            return false;
        }
        if self.strokes.len() == 5 {
            self.strokes.pop_front();
        }
        self.strokes
            .push_back((now, std::mem::take(&mut self.pending)));
        self.qualifies()
    }

    fn qualifies(&self) -> bool {
        self.strokes.len() == 5 && self.strokes.iter().map(|(_, d)| d.abs()).sum::<f64>() >= 180.
    }
}

#[derive(Default, Debug)]
pub(crate) struct Shake {
    x: Axis,
    y: Axis,
    animation: Option<Animation>,
}

#[derive(Debug)]
struct Animation {
    start: Duration,
    from: f64,
    last: Duration,
}

impl Shake {
    pub fn motion(&mut self, now: Duration, dx: f64, dy: f64, enabled: bool, constrained: bool) {
        if !enabled || constrained {
            *self = Self::default();
            return;
        }
        if self.x.motion(now, dx) | self.y.motion(now, dy) {
            if let Some(anim) = self.animation.as_mut()
                && now.saturating_sub(anim.last) <= HOLD
            {
                anim.last = now;
            } else {
                self.animation = Some(Animation {
                    start: now,
                    from: self.progress(now),
                    last: now,
                });
            }
        }
    }

    fn progress(&self, now: Duration) -> f64 {
        let Some(anim) = &self.animation else {
            return 0.;
        };
        let elapsed = now.saturating_sub(anim.last);
        if elapsed >= HOLD + FALL {
            return 0.;
        }
        if elapsed > HOLD {
            let t = (elapsed - HOLD).as_secs_f64() / FALL.as_secs_f64();
            return 1. - t * t * (3. - 2. * t);
        }
        let t = now.saturating_sub(anim.start).min(RISE).as_secs_f64() / RISE.as_secs_f64();
        1. - (1. - anim.from) * (1. - t).powi(3)
    }

    pub fn needs_redraw(&self, now: Duration) -> bool {
        self.animation
            .as_ref()
            .is_some_and(|a| now.saturating_sub(a.last) < HOLD + FALL)
    }

    pub fn cursor_visual_scale(&self, now: Duration, base: u32, maximum: u32) -> f64 {
        let factor = f64::from(maximum.clamp(96, 320)) / f64::from(base.max(1));
        1. + (factor - 1.).max(0.) * self.progress(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_linear_jitter_slow_disabled_and_constrained_motion() {
        for (delta, reverse, step, enabled, locked) in [
            (80., false, 10, true, false),
            (3., true, 8, true, false),
            (60., true, 120, true, false),
            (60., true, 50, false, false),
            (60., true, 50, true, true),
        ] {
            let mut shake = Shake::default();
            for i in 0..50 {
                let t = Duration::from_millis(i * step);
                shake.motion(
                    t,
                    if reverse && i % 2 == 0 { -delta } else { delta },
                    0.,
                    enabled,
                    locked,
                );
                assert!(!shake.needs_redraw(t));
            }
        }
    }

    #[test]
    fn small_motion_events_form_strokes_and_lock_cancels_mid_rise() {
        let mut shake = Shake::default();
        for i in 0..30 {
            let dx = if i / 6 % 2 == 0 { 6. } else { -6. };
            shake.motion(Duration::from_millis(i * 5), dx, 0., true, false);
        }
        let now = Duration::from_millis(180);
        assert!(shake.cursor_visual_scale(now, 24, 240) > 1.);
        shake.motion(now, 0., 0., true, true);
        assert!(!shake.needs_redraw(now));
        assert_eq!(shake.cursor_visual_scale(now, 24, 240), 1.);
    }

    #[test]
    fn scales_holds_and_stops_on_both_axes() {
        for vertical in [false, true] {
            let mut shake = Shake::default();
            for i in 0..5 {
                let d = if i % 2 == 0 { 60. } else { -60. };
                let (x, y) = if vertical { (0., d) } else { (d, 0.) };
                let t = Duration::from_millis(i * 50);
                shake.motion(t, x, y, true, false);
                assert_eq!(shake.needs_redraw(t), i == 4);
            }
            let t = Duration::from_millis;
            let size = |ms| shake.cursor_visual_scale(t(ms), 24, 300) * 24.;
            assert!((24.1..300.).contains(&size(240)));
            assert_eq!(size(550), 300.);
            assert!((24.1..300.).contains(&size(650)));
            assert_eq!(size(790), 24.);
            assert!(!shake.needs_redraw(t(790)));
            shake.motion(t(800), 60., 0., true, true);
            assert_eq!(shake.cursor_visual_scale(t(800), 24, 300), 1.);
        }
    }
}
