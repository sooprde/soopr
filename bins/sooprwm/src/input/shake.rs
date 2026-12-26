//! A shake consists of five deliberate strokes on the same axis in 420 ms.
use std::{collections::VecDeque, time::Duration};

const WINDOW: Duration = Duration::from_millis(420);
const HOLD: Duration = Duration::from_millis(350);
pub(crate) const RISE: Duration = Duration::from_millis(110);
pub(crate) const FALL: Duration = Duration::from_millis(240);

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

#[derive(Debug)]
pub(crate) struct Shake {
    x: Axis,
    y: Axis,
    animation: Option<Animation>,
    rise: Duration,
    fall: Duration,
}

impl Default for Shake {
    fn default() -> Self {
        Self {
            x: Axis::default(),
            y: Axis::default(),
            animation: None,
            rise: RISE,
            fall: FALL,
        }
    }
}

#[derive(Debug)]
struct Animation {
    peak: Duration,
    from: f64,
    release: Duration,
    end: Duration,
}

impl Shake {
    // Input detection and the steady hold use wall time. Only the two visual
    // ramps change speed. Preserve each ramp's remaining fraction on reload.
    pub fn retime(&mut self, now: Duration, rise: Duration, fall: Duration) {
        if let Some(anim) = self.animation.as_mut() {
            if now < anim.peak && !self.rise.is_zero() {
                let hold = anim.release.saturating_sub(anim.peak);
                anim.peak = now + rise.mul_f64((anim.peak - now).div_duration_f64(self.rise));
                anim.release = anim.peak + hold;
            }
            if now < anim.release {
                anim.end = anim.release + fall;
            } else if now < anim.end && !self.fall.is_zero() {
                anim.end = now + fall.mul_f64((anim.end - now).div_duration_f64(self.fall));
            }
        }
        self.rise = rise;
        self.fall = fall;
    }

    pub fn cancel(&mut self) {
        self.animation = None;
        self.x = Axis::default();
        self.y = Axis::default();
    }

    pub fn motion(&mut self, now: Duration, dx: f64, dy: f64, enabled: bool, constrained: bool) {
        if !enabled || constrained {
            self.cancel();
            return;
        }
        if self.x.motion(now, dx) | self.y.motion(now, dy) {
            let peak = now + self.rise;
            let release = peak + (HOLD - RISE);
            if let Some(anim) = self.animation.as_mut()
                && now <= anim.release
            {
                anim.release = release;
                anim.end = release + self.fall;
            } else {
                self.animation = Some(Animation {
                    peak,
                    from: self.progress(now),
                    release,
                    end: release + self.fall,
                });
            }
        }
    }

    fn progress(&self, now: Duration) -> f64 {
        let Some(anim) = &self.animation else {
            return 0.;
        };
        if now >= anim.end {
            return 0.;
        }
        if now >= anim.release {
            let t = (anim.end - now).div_duration_f64(self.fall);
            return t * t * (3. - 2. * t);
        }
        if now < anim.peak {
            let t = (anim.peak - now).div_duration_f64(self.rise);
            return 1. - (1. - anim.from) * t.powi(3);
        }
        1.
    }

    pub fn needs_redraw(&self, now: Duration) -> bool {
        self.animation.as_ref().is_some_and(|a| now < a.end)
    }

    pub fn cursor_visual_scale(&self, now: Duration, base: u32, maximum: u32) -> f64 {
        let factor = f64::from(maximum.clamp(96, soopr_config::schema::MAX_SHAKE_SIZE))
            / f64::from(base.max(1));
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
    fn scale_changes_only_visual_ramps() {
        let mut shake = Shake::default();
        let ms = Duration::from_millis;
        for i in 0..5 {
            shake.motion(
                ms(50 * i),
                if i % 2 == 0 { 60. } else { -60. },
                0.,
                true,
                false,
            );
        }
        let before = shake.progress(ms(255));
        shake.retime(ms(255), RISE * 8, FALL * 8);
        assert_eq!(before, shake.progress(ms(255)));
        assert_eq!(shake.progress(ms(695)), 1.);
        assert_eq!(shake.progress(ms(935)), 1.);
        let before = shake.progress(ms(1895));
        shake.retime(ms(1895), RISE, FALL);
        assert_eq!(before, shake.progress(ms(1895)));
        assert!(!shake.needs_redraw(ms(2015)));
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
    fn repeated_shake_reaches_target_and_settles() {
        for target in [450, 1000] {
            let mut shake = Shake::default();
            let ms = Duration::from_millis;
            for i in 0..15 {
                shake.motion(
                    ms(i * 50),
                    if i % 2 == 0 { 60. } else { -60. },
                    0.,
                    true,
                    false,
                );
            }
            assert!(
                (shake.cursor_visual_scale(ms(900), 34, target) * 34. - f64::from(target)).abs()
                    < 0.01
            );
            assert!(!shake.needs_redraw(ms(1500)));
            assert_eq!(shake.cursor_visual_scale(ms(1500), 34, target), 1.);
        }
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
