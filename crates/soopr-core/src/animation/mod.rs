pub mod bezier;

use std::{cell::Cell, time::Duration};

pub use bezier::CubicBezier;

use crate::{geometry::LogicalRect, id::WorkspaceId};

/// Abstract monotonic time source allowing deterministic frame-by-frame unit testing without wall-clock sleeps.
pub trait ClockSource {
    fn now(&self) -> Duration;
}

/// Deterministic manual clock for animation & curve unit tests.
#[derive(Debug, Clone)]
pub struct MockClock {
    now: Cell<Duration>,
}

impl MockClock {
    #[must_use]
    pub const fn new(initial: Duration) -> Self {
        Self {
            now: Cell::new(initial),
        }
    }

    pub fn advance(&self, delta: Duration) {
        self.now.set(self.now.get().saturating_add(delta));
    }

    pub fn set(&self, now: Duration) {
        self.now.set(now);
    }
}

impl ClockSource for MockClock {
    #[inline]
    fn now(&self) -> Duration {
        self.now.get()
    }
}

/// Value interpolated smoothly along a parametric Cubic Bezier track.
pub trait Animatable: Copy + PartialEq {
    fn lerp(from: Self, to: Self, progress: f64) -> Self;
}

impl Animatable for f32 {
    #[inline]
    fn lerp(from: Self, to: Self, progress: f64) -> Self {
        let p = progress as f32;
        from + (to - from) * p
    }
}

impl Animatable for f64 {
    #[inline]
    fn lerp(from: Self, to: Self, progress: f64) -> Self {
        from + (to - from) * progress
    }
}

impl Animatable for [f32; 4] {
    #[inline]
    fn lerp(from: Self, to: Self, progress: f64) -> Self {
        let p = progress as f32;
        let [r0, g0, b0, a0] = from;
        let [r1, g1, b1, a1] = to;
        [
            (r0 + (r1 - r0) * p).clamp(0.0, 1.0),
            (g0 + (g1 - g0) * p).clamp(0.0, 1.0),
            (b0 + (b1 - b0) * p).clamp(0.0, 1.0),
            (a0 + (a1 - a0) * p).clamp(0.0, 1.0),
        ]
    }
}

impl Animatable for LogicalRect {
    #[inline]
    fn lerp(from: Self, to: Self, progress: f64) -> Self {
        Self {
            x: from.x + (to.x - from.x) * progress,
            y: from.y + (to.y - from.y) * progress,
            width: (from.width + (to.width - from.width) * progress).max(1.0),
            height: (from.height + (to.height - from.height) * progress).max(1.0),
        }
    }
}

/// Parsed `[animations].window_open.style` / `window_close.style` modifier.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PopinStyle {
    None,
    Popin(f64),
    Slide,
}

impl PopinStyle {
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw_str) = raw else {
            return Self::None;
        };
        let norm = raw_str.trim().to_ascii_lowercase();
        if norm.is_empty() || norm == "none" {
            return Self::None;
        }
        if norm == "slide" {
            return Self::Slide;
        }
        if norm == "popin" {
            return Self::Popin(0.85);
        }
        if let Some(pct_str) = norm
            .strip_prefix("popin-")
            .or_else(|| norm.strip_prefix("popin_"))
            && let Ok(pct) = pct_str.trim().parse::<f64>()
            && pct.is_finite()
        {
            return Self::Popin((pct / 100.0).clamp(0.10, 1.0));
        }
        Self::None
    }
}

/// Scales `rect` symmetrically around its center by `factor`.
#[must_use]
pub fn scaled_rect_around_center(rect: LogicalRect, factor: f64) -> LogicalRect {
    let f = if factor.is_finite() {
        factor.clamp(0.05, 2.0)
    } else {
        1.0
    };
    let width = (rect.width * f).max(1.0);
    let height = (rect.height * f).max(1.0);
    let x = rect.x + (rect.width - width) * 0.5;
    let y = rect.y + (rect.height - height) * 0.5;
    LogicalRect::new(x, y, width, height)
}

/// Single-property deterministic Bezier track supporting smooth mid-flight retargeting and
/// exact zero-CPU-idle completion (`is_complete()`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnimTrack<T: Animatable> {
    from: T,
    to: T,
    start_time: Duration,
    duration: Duration,
    curve: CubicBezier,
    completed: bool,
}

impl<T: Animatable> AnimTrack<T> {
    #[must_use]
    pub const fn settled(value: T) -> Self {
        Self {
            from: value,
            to: value,
            start_time: Duration::ZERO,
            duration: Duration::ZERO,
            curve: CubicBezier::LINEAR,
            completed: true,
        }
    }

    #[must_use]
    pub fn start(from: T, to: T, now: Duration, duration: Duration, curve: CubicBezier) -> Self {
        if duration.is_zero() || from == to {
            return Self::settled(to);
        }
        Self {
            from,
            to,
            start_time: now,
            duration,
            curve,
            completed: false,
        }
    }

    /// Snaps immediately to `value` and marks the track complete (`0` pending redraws).
    pub fn snap_to(&mut self, value: T) {
        self.from = value;
        self.to = value;
        self.duration = Duration::ZERO;
        self.completed = true;
    }

    /// Smoothly redirects this track from its current interpolated value to `new_to`.
    /// No-ops if `new_to` already equals the current target.
    pub fn retarget(&mut self, new_to: T, now: Duration, duration: Duration, curve: CubicBezier) {
        if duration.is_zero() {
            self.snap_to(new_to);
            return;
        }
        if self.to == new_to {
            return;
        }
        let current = self.value_at(now);
        if current == new_to {
            self.snap_to(new_to);
            return;
        }
        self.from = current;
        self.to = new_to;
        self.start_time = now;
        self.duration = duration;
        self.curve = curve;
        self.completed = false;
    }

    #[inline]
    #[must_use]
    pub const fn target(&self) -> T {
        self.to
    }

    #[inline]
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.completed
    }

    #[inline]
    #[must_use]
    pub fn is_complete_at(&self, now: Duration) -> bool {
        self.completed
            || self.duration.is_zero()
            || now.saturating_sub(self.start_time) >= self.duration
    }

    #[must_use]
    pub fn remaining(&self, now: Duration) -> Duration {
        self.duration
            .saturating_sub(now.saturating_sub(self.start_time))
    }

    /// Pure sample without mutating `completed`.
    #[must_use]
    pub fn value_at(&self, now: Duration) -> T {
        if self.completed || self.duration.is_zero() {
            return self.to;
        }
        let elapsed = now.saturating_sub(self.start_time);
        if elapsed >= self.duration {
            return self.to;
        }
        let t = elapsed.as_secs_f64() / self.duration.as_secs_f64();
        let eased = self.curve.sample(t);
        T::lerp(self.from, self.to, eased)
    }

    /// Evaluates the track at `now`, locking `completed = true` once `elapsed >= duration`.
    pub fn tick(&mut self, now: Duration) -> T {
        if self.completed || self.duration.is_zero() {
            self.completed = true;
            return self.to;
        }
        let elapsed = now.saturating_sub(self.start_time);
        if elapsed >= self.duration {
            self.from = self.to;
            self.completed = true;
            return self.to;
        }
        let t = elapsed.as_secs_f64() / self.duration.as_secs_f64();
        let eased = self.curve.sample(t);
        T::lerp(self.from, self.to, eased)
    }
}

/// Sampled per-frame animation values for a live mapped window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SampledWindowAnim {
    pub rect: LogicalRect,
    pub opacity: f32,
    pub border_start: [f32; 4],
    pub border_end: [f32; 4],
}

/// Per-window composite animation tracks (`window_open`, `window_move`/resize, `fade`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowAnimTrack {
    pub rect: AnimTrack<LogicalRect>,
    pub opacity: AnimTrack<f32>,
    pub border_start: AnimTrack<[f32; 4]>,
    pub border_end: AnimTrack<[f32; 4]>,
}

impl WindowAnimTrack {
    #[must_use]
    pub const fn settled(
        rect: LogicalRect,
        opacity: f32,
        border_start: [f32; 4],
        border_end: [f32; 4],
    ) -> Self {
        Self {
            rect: AnimTrack::settled(rect),
            opacity: AnimTrack::settled(opacity),
            border_start: AnimTrack::settled(border_start),
            border_end: AnimTrack::settled(border_end),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Explicit parameters avoid config-type coupling inside soopr-core"
    )]
    #[must_use]
    pub fn new_open(
        target_rect: LogicalRect,
        target_opacity: f32,
        border_start: [f32; 4],
        border_end: [f32; 4],
        now: Duration,
        open_duration: Duration,
        open_curve: CubicBezier,
        open_style: PopinStyle,
        fade_duration: Duration,
        fade_curve: CubicBezier,
    ) -> Self {
        let rect_from = match open_style {
            PopinStyle::Popin(factor) => scaled_rect_around_center(target_rect, factor),
            PopinStyle::Slide => {
                let offset_y = (target_rect.height * 0.10).min(48.0);
                LogicalRect::new(
                    target_rect.x,
                    target_rect.y + offset_y,
                    target_rect.width,
                    target_rect.height,
                )
            }
            PopinStyle::None => target_rect,
        };
        let rect = if open_duration.is_zero() || rect_from == target_rect {
            AnimTrack::settled(target_rect)
        } else {
            AnimTrack::start(rect_from, target_rect, now, open_duration, open_curve)
        };
        let opacity = if fade_duration.is_zero() {
            AnimTrack::settled(target_opacity)
        } else {
            AnimTrack::start(0.0, target_opacity, now, fade_duration, fade_curve)
        };
        Self {
            rect,
            opacity,
            border_start: AnimTrack::settled(border_start),
            border_end: AnimTrack::settled(border_end),
        }
    }

    pub fn retarget_rect(
        &mut self,
        new_to: LogicalRect,
        now: Duration,
        duration: Duration,
        curve: CubicBezier,
    ) {
        self.rect.retarget(new_to, now, duration, curve);
    }

    pub fn snap_rect(&mut self, rect: LogicalRect) {
        self.rect.snap_to(rect);
    }

    pub fn retarget_opacity(
        &mut self,
        new_to: f32,
        now: Duration,
        duration: Duration,
        curve: CubicBezier,
    ) {
        self.opacity.retarget(new_to, now, duration, curve);
    }

    pub fn retarget_border(
        &mut self,
        start_to: [f32; 4],
        end_to: [f32; 4],
        now: Duration,
        duration: Duration,
        curve: CubicBezier,
    ) {
        self.border_start.retarget(start_to, now, duration, curve);
        self.border_end.retarget(end_to, now, duration, curve);
    }

    pub fn snap_all(
        &mut self,
        rect: LogicalRect,
        opacity: f32,
        border_start: [f32; 4],
        border_end: [f32; 4],
    ) {
        self.rect.snap_to(rect);
        self.opacity.snap_to(opacity);
        self.border_start.snap_to(border_start);
        self.border_end.snap_to(border_end);
    }

    pub fn tick(&mut self, now: Duration) -> SampledWindowAnim {
        SampledWindowAnim {
            rect: self.rect.tick(now),
            opacity: self.opacity.tick(now).clamp(0.0, 1.0),
            border_start: self.border_start.tick(now),
            border_end: self.border_end.tick(now),
        }
    }

    #[inline]
    #[must_use]
    pub fn is_complete_at(&self, now: Duration) -> bool {
        self.rect.is_complete_at(now)
            && self.opacity.is_complete_at(now)
            && self.border_start.is_complete_at(now)
            && self.border_end.is_complete_at(now)
    }

    #[inline]
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.rect.is_complete()
            && self.opacity.is_complete()
            && self.border_start.is_complete()
            && self.border_end.is_complete()
    }
}

/// Animation track for a closed/unmapped window rendered via lightweight cached texture snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClosingAnimTrack {
    pub rect: AnimTrack<LogicalRect>,
    pub opacity: AnimTrack<f32>,
}

impl ClosingAnimTrack {
    #[must_use]
    pub fn new(
        last_rect: LogicalRect,
        last_opacity: f32,
        now: Duration,
        duration: Duration,
        curve: CubicBezier,
        style: PopinStyle,
    ) -> Self {
        let target_rect = match style {
            PopinStyle::Popin(factor) => scaled_rect_around_center(last_rect, factor),
            PopinStyle::Slide => LogicalRect::new(
                last_rect.x,
                last_rect.y + (last_rect.height * 0.08).min(40.0),
                last_rect.width,
                last_rect.height,
            ),
            PopinStyle::None => last_rect,
        };
        Self {
            rect: AnimTrack::start(last_rect, target_rect, now, duration, curve),
            opacity: AnimTrack::start(last_opacity.clamp(0.0, 1.0), 0.0, now, duration, curve),
        }
    }

    pub fn tick(&mut self, now: Duration) -> (LogicalRect, f32) {
        (self.rect.tick(now), self.opacity.tick(now).clamp(0.0, 1.0))
    }

    #[inline]
    #[must_use]
    pub fn is_complete_at(&self, now: Duration) -> bool {
        self.rect.is_complete_at(now) && self.opacity.is_complete_at(now)
    }
}

/// Workspace switch animation style (`[animations].workspace.style`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceSlideStyle {
    #[default]
    SlideHorizontal,
    SlideVertical,
    Fade,
}

impl WorkspaceSlideStyle {
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(s) = raw else {
            return Self::SlideHorizontal;
        };
        match s.trim().to_ascii_lowercase().as_str() {
            "slidevert" | "slide-vert" | "slide-vertical" | "vertical" => Self::SlideVertical,
            "fade" => Self::Fade,
            _ => Self::SlideHorizontal,
        }
    }
}

/// Sampled workspace slide/fade offsets and opacities for incoming and outgoing workspaces.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SampledWorkspaceSlide {
    pub incoming_dx: f64,
    pub incoming_dy: f64,
    pub outgoing_dx: f64,
    pub outgoing_dy: f64,
    pub incoming_alpha: f32,
    pub outgoing_alpha: f32,
}

/// Per-output active workspace switch transition track.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkspaceSlideTrack {
    pub outgoing_workspace: WorkspaceId,
    pub incoming_offset: AnimTrack<f64>,
    pub span_signed: f64,
    pub fade: AnimTrack<f32>,
    pub style: WorkspaceSlideStyle,
}

impl WorkspaceSlideTrack {
    #[must_use]
    pub fn new(
        outgoing_workspace: WorkspaceId,
        direction_sign: f64,
        span: f64,
        now: Duration,
        duration: Duration,
        curve: CubicBezier,
        style: WorkspaceSlideStyle,
    ) -> Self {
        let sign = if direction_sign < 0.0 { -1.0 } else { 1.0 };
        let safe_span = span.max(1.0);
        match style {
            WorkspaceSlideStyle::SlideHorizontal | WorkspaceSlideStyle::SlideVertical => {
                let span_signed = sign * safe_span;
                Self {
                    outgoing_workspace,
                    incoming_offset: AnimTrack::start(span_signed, 0.0, now, duration, curve),
                    span_signed,
                    fade: AnimTrack::settled(1.0),
                    style,
                }
            }
            WorkspaceSlideStyle::Fade => Self {
                outgoing_workspace,
                incoming_offset: AnimTrack::settled(0.0),
                span_signed: 0.0,
                fade: AnimTrack::start(0.0, 1.0, now, duration, curve),
                style,
            },
        }
    }

    pub fn tick(&mut self, now: Duration) -> SampledWorkspaceSlide {
        let off = self.incoming_offset.tick(now);
        let alpha = self.fade.tick(now).clamp(0.0, 1.0);
        match self.style {
            WorkspaceSlideStyle::SlideHorizontal => SampledWorkspaceSlide {
                incoming_dx: off,
                incoming_dy: 0.0,
                outgoing_dx: off - self.span_signed,
                outgoing_dy: 0.0,
                incoming_alpha: 1.0,
                outgoing_alpha: 1.0,
            },
            WorkspaceSlideStyle::SlideVertical => SampledWorkspaceSlide {
                incoming_dx: 0.0,
                incoming_dy: off,
                outgoing_dx: 0.0,
                outgoing_dy: off - self.span_signed,
                incoming_alpha: 1.0,
                outgoing_alpha: 1.0,
            },
            WorkspaceSlideStyle::Fade => SampledWorkspaceSlide {
                incoming_dx: 0.0,
                incoming_dy: 0.0,
                outgoing_dx: 0.0,
                outgoing_dy: 0.0,
                incoming_alpha: alpha,
                outgoing_alpha: (1.0 - alpha).clamp(0.0, 1.0),
            },
        }
    }

    #[inline]
    #[must_use]
    pub fn is_complete_at(&self, now: Duration) -> bool {
        self.incoming_offset.is_complete_at(now) && self.fade.is_complete_at(now)
    }
}

/// Copyable sRGB GPU color palette driven by `ThemeGpuUniforms` (`03_THEME_SPEC.md` §3.2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeAnimPalette {
    pub active_border_start: [f32; 4],
    pub active_border_end: [f32; 4],
    pub inactive_border: [f32; 4],
    pub urgent_border: [f32; 4],
    pub shadow_color: [f32; 4],
    pub backdrop: [f32; 4],
}

/// Smooth `150 ms` theme color interpolation state for `ApplyTheme` (`03_THEME_SPEC.md` §3.2).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeColorAnim {
    pub active_border_start: AnimTrack<[f32; 4]>,
    pub active_border_end: AnimTrack<[f32; 4]>,
    pub inactive_border: AnimTrack<[f32; 4]>,
    pub urgent_border: AnimTrack<[f32; 4]>,
    pub shadow_color: AnimTrack<[f32; 4]>,
    pub backdrop: AnimTrack<[f32; 4]>,
}

impl ThemeColorAnim {
    #[must_use]
    pub const fn settled(palette: ThemeAnimPalette) -> Self {
        Self {
            active_border_start: AnimTrack::settled(palette.active_border_start),
            active_border_end: AnimTrack::settled(palette.active_border_end),
            inactive_border: AnimTrack::settled(palette.inactive_border),
            urgent_border: AnimTrack::settled(palette.urgent_border),
            shadow_color: AnimTrack::settled(palette.shadow_color),
            backdrop: AnimTrack::settled(palette.backdrop),
        }
    }

    pub fn retarget(
        &mut self,
        target: ThemeAnimPalette,
        now: Duration,
        duration: Duration,
        curve: CubicBezier,
    ) {
        self.active_border_start
            .retarget(target.active_border_start, now, duration, curve);
        self.active_border_end
            .retarget(target.active_border_end, now, duration, curve);
        self.inactive_border
            .retarget(target.inactive_border, now, duration, curve);
        self.urgent_border
            .retarget(target.urgent_border, now, duration, curve);
        self.shadow_color
            .retarget(target.shadow_color, now, duration, curve);
        self.backdrop
            .retarget(target.backdrop, now, duration, curve);
    }

    pub fn snap_to(&mut self, target: ThemeAnimPalette) {
        self.active_border_start.snap_to(target.active_border_start);
        self.active_border_end.snap_to(target.active_border_end);
        self.inactive_border.snap_to(target.inactive_border);
        self.urgent_border.snap_to(target.urgent_border);
        self.shadow_color.snap_to(target.shadow_color);
        self.backdrop.snap_to(target.backdrop);
    }

    pub fn tick(&mut self, now: Duration) -> ThemeAnimPalette {
        ThemeAnimPalette {
            active_border_start: self.active_border_start.tick(now),
            active_border_end: self.active_border_end.tick(now),
            inactive_border: self.inactive_border.tick(now),
            urgent_border: self.urgent_border.tick(now),
            shadow_color: self.shadow_color.tick(now),
            backdrop: self.backdrop.tick(now),
        }
    }

    #[inline]
    #[must_use]
    pub fn is_complete_at(&self, now: Duration) -> bool {
        self.active_border_start.is_complete_at(now)
            && self.active_border_end.is_complete_at(now)
            && self.inactive_border.is_complete_at(now)
            && self.urgent_border.is_complete_at(now)
            && self.shadow_color.is_complete_at(now)
            && self.backdrop.is_complete_at(now)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::geometry::LogicalRect;

    use super::{
        AnimTrack, ClockSource, ClosingAnimTrack, CubicBezier, MockClock, PopinStyle,
        ThemeAnimPalette, ThemeColorAnim, WindowAnimTrack,
    };

    #[test]
    fn mock_clock_drives_deterministic_window_open_and_idle_completion() {
        let clock = MockClock::new(Duration::from_millis(100));
        let target = LogicalRect::new(20.0, 20.0, 800.0, 600.0);

        let mut track = WindowAnimTrack::new_open(
            target,
            0.92,
            [0.5, 0.6, 0.9, 1.0],
            [0.8, 0.6, 0.9, 1.0],
            clock.now(),
            Duration::from_millis(220),
            CubicBezier::OVERSHOOT,
            PopinStyle::parse(Some("popin-85")),
            Duration::from_millis(150),
            CubicBezier::SMOOTH,
        );

        let start = track.tick(clock.now());
        assert!((start.rect.width - 680.0).abs() < 1e-6);
        assert_eq!(start.opacity, 0.0);
        assert!(!track.is_complete());

        clock.advance(Duration::from_millis(110));
        let mid = track.tick(clock.now());
        assert!(mid.rect.width > 680.0);
        assert!(mid.opacity > 0.0);
        assert!(!track.is_complete_at(clock.now()));

        // Advance past both 150ms fade and 220ms open durations.
        clock.advance(Duration::from_millis(110));
        let end = track.tick(clock.now());
        assert_eq!(end.rect, target);
        assert!((end.opacity - 0.92).abs() < 1e-6);
        assert!(track.is_complete());
        assert!(track.is_complete_at(clock.now()));
    }

    #[test]
    fn midflight_retargeting_preserves_continuity_without_jumps() {
        let clock = MockClock::new(Duration::ZERO);
        let mut rect_track = AnimTrack::start(
            LogicalRect::new(0.0, 0.0, 400.0, 400.0),
            LogicalRect::new(1000.0, 0.0, 400.0, 400.0),
            clock.now(),
            Duration::from_millis(200),
            CubicBezier::LINEAR,
        );

        // Advance to 40% (`x = 400.0`), then redirect target to `x = 200.0`.
        clock.advance(Duration::from_millis(80));
        let before_retarget = rect_track.tick(clock.now());
        assert!((before_retarget.x - 400.0).abs() < 1e-6);

        let new_target = LogicalRect::new(200.0, 0.0, 400.0, 400.0);
        rect_track.retarget(
            new_target,
            clock.now(),
            Duration::from_millis(200),
            CubicBezier::SNAPPY,
        );

        // Immediately at retarget timestamp, position must be identical (no discontinuity jump).
        let right_after = rect_track.tick(clock.now());
        assert!((right_after.x - 400.0).abs() < 1e-6);

        // Calling retarget again with identical target must NOT restart elapsed progress.
        clock.advance(Duration::from_millis(50));
        let halfway = rect_track.tick(clock.now());
        rect_track.retarget(
            new_target,
            clock.now(),
            Duration::from_millis(200),
            CubicBezier::SNAPPY,
        );
        let after_noop = rect_track.tick(clock.now());
        assert!((after_noop.x - halfway.x).abs() < 1e-6);

        clock.advance(Duration::from_millis(150));
        assert_eq!(rect_track.tick(clock.now()), new_target);
        assert!(rect_track.is_complete());
    }

    #[test]
    fn closing_track_and_theme_interpolation_settle_cleanly() {
        let clock = MockClock::new(Duration::from_secs(1));
        let mut close_track = ClosingAnimTrack::new(
            LogicalRect::new(100.0, 100.0, 500.0, 400.0),
            0.9,
            clock.now(),
            Duration::from_millis(160),
            CubicBezier::SNAPPY,
            PopinStyle::parse(Some("popin-90")),
        );
        clock.advance(Duration::from_millis(80));
        let (mid_r, mid_a) = close_track.tick(clock.now());
        assert!(mid_r.width < 500.0 && mid_r.width >= 450.0);
        assert!(mid_a > 0.0 && mid_a < 0.9);
        clock.advance(Duration::from_millis(80));
        let (end_r, end_a) = close_track.tick(clock.now());
        assert!((end_r.width - 450.0).abs() < 1e-6);
        assert_eq!(end_a, 0.0);
        assert!(close_track.is_complete_at(clock.now()));

        let pal_a = ThemeAnimPalette {
            active_border_start: [0.0, 0.0, 0.0, 1.0],
            active_border_end: [0.0, 0.0, 0.0, 1.0],
            inactive_border: [0.2, 0.2, 0.2, 1.0],
            urgent_border: [1.0, 0.0, 0.0, 1.0],
            shadow_color: [0.0, 0.0, 0.0, 0.4],
            backdrop: [0.1, 0.1, 0.1, 1.0],
        };
        let pal_b = ThemeAnimPalette {
            active_border_start: [1.0, 1.0, 1.0, 1.0],
            ..pal_a
        };
        let mut theme_anim = ThemeColorAnim::settled(pal_a);
        theme_anim.retarget(
            pal_b,
            clock.now(),
            Duration::from_millis(150),
            CubicBezier::LINEAR,
        );
        clock.advance(Duration::from_millis(75));
        let mid_pal = theme_anim.tick(clock.now());
        let [mid_r, ..] = mid_pal.active_border_start;
        assert!((mid_r - 0.5).abs() < 1e-4);
        clock.advance(Duration::from_millis(75));
        let end_pal = theme_anim.tick(clock.now());
        assert_eq!(end_pal, pal_b);
        assert!(theme_anim.is_complete_at(clock.now()));
    }
}
