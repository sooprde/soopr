use indexmap::IndexMap;

use crate::{
    geometry::{
        LogicalRect, OutputScale, ResizeEdge, SizeConstraints, snap_border_width, snap_gap,
        snap_to_physical_grid,
    },
    layout::{Direction, ElementInfo, LayoutElement},
};

/// Magnetic edge and window-gap snap threshold in logical pixels (`02_WM_SPEC.md` §1.4 & M2 checklist).
pub const MAGNETIC_SNAP_DISTANCE: f64 = 12.0;

/// Minimum allowed logical size `(width, height)` for floating windows.
pub const HARD_MIN_FLOATING_SIZE: (f64, f64) = (64.0, 48.0);

/// Cascade step offset in logical pixels for newly spawned non-centered floating windows.
const CASCADE_STEP: f64 = 28.0;

/// Tangent of the 65-degree half-angle directional cone (`tan(65°)`).
const CONE_TAN_65_DEG: f64 = 2.144_506_920_509_558_6;

/// Single window entry inside a [`FloatingStack`].
#[derive(Debug, Clone, PartialEq)]
pub struct FloatingEntry<W: LayoutElement> {
    pub window: W,
    /// Un-snapped logical rectangle relative to the owning output's origin `(0, 0)`.
    /// Preserves exact logical coordinates across mixed-DPI monitor switches without rounding drift.
    pub raw_local_rect: LogicalRect,
    /// Global logical rectangle snapped onto the owning output's physical pixel grid.
    pub snapped_rect: LogicalRect,
}

/// Z-ordered stack of floating windows on a single workspace (`bottom-to-top`: `last()` is frontmost).
#[derive(Debug, Clone)]
pub struct FloatingStack<W: LayoutElement> {
    entries: Vec<FloatingEntry<W>>,
    cascade_counter: u32,
}

impl<W: LayoutElement> Default for FloatingStack<W> {
    fn default() -> Self {
        Self::new()
    }
}

impl<W: LayoutElement> FloatingStack<W> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            cascade_counter: 0,
        }
    }

    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn contains(&self, window: &W) -> bool {
        self.entries.iter().any(|e| e.window == *window)
    }

    /// Iterates windows from bottom to top of the Z-order.
    pub fn windows(&self) -> impl Iterator<Item = W> + '_ {
        self.entries.iter().map(|e| e.window)
    }

    /// Iterates entries from top (frontmost) to bottom of the Z-order.
    pub fn entries_front_to_back(&self) -> impl Iterator<Item = &FloatingEntry<W>> + '_ {
        self.entries.iter().rev()
    }

    /// Iterates entries from bottom to top of the Z-order.
    pub fn entries(&self) -> &[FloatingEntry<W>] {
        &self.entries
    }

    /// Returns the frontmost floating window on this stack, if any.
    #[must_use]
    pub fn top_window(&self) -> Option<W> {
        self.entries.last().map(|e| e.window)
    }

    #[must_use]
    pub fn rect_of(&self, window: &W) -> Option<LogicalRect> {
        self.entries
            .iter()
            .find(|e| e.window == *window)
            .map(|e| e.snapped_rect)
    }

    #[must_use]
    pub fn raw_local_rect_of(&self, window: &W) -> Option<LogicalRect> {
        self.entries
            .iter()
            .find(|e| e.window == *window)
            .map(|e| e.raw_local_rect)
    }

    /// Predicts the snapped initial floating rectangle without mutating the stack.
    #[must_use]
    pub fn predict_insert_rect(
        &self,
        info: ElementInfo,
        explicit_rect: Option<LogicalRect>,
        center: bool,
        output_rect: LogicalRect,
        working_area: LogicalRect,
        scale: OutputScale,
    ) -> LogicalRect {
        let raw_global = self.compute_initial_global_rect(
            info,
            explicit_rect,
            center,
            output_rect,
            working_area,
            self.cascade_counter,
        );
        let min_unit = scale.min_logical_unit();
        raw_global.snap_edges(scale, (min_unit, min_unit))
    }

    /// Inserts `window` at the top of the floating Z-stack.
    /// Returns `false` without mutating if `window` is already present.
    #[expect(
        clippy::too_many_arguments,
        reason = "Pure layout helper receives explicit output, working area, and scale metrics"
    )]
    pub fn insert(
        &mut self,
        window: W,
        info: ElementInfo,
        explicit_rect: Option<LogicalRect>,
        center: bool,
        output_rect: LogicalRect,
        working_area: LogicalRect,
        scale: OutputScale,
    ) -> bool {
        if self.contains(&window) {
            return false;
        }

        let raw_global = self.compute_initial_global_rect(
            info,
            explicit_rect,
            center,
            output_rect,
            working_area,
            self.cascade_counter,
        );
        if explicit_rect.is_none() && !center {
            self.cascade_counter = self.cascade_counter.wrapping_add(1);
        }

        let raw_local_rect = LogicalRect::new(
            raw_global.x - output_rect.x,
            raw_global.y - output_rect.y,
            raw_global.width,
            raw_global.height,
        );
        let min_unit = scale.min_logical_unit();
        let snapped_rect = raw_global.snap_edges(scale, (min_unit, min_unit));

        self.entries.push(FloatingEntry {
            window,
            raw_local_rect,
            snapped_rect,
        });
        true
    }

    /// Inserts `window` restoring a previously saved output-local rectangle.
    pub fn insert_with_local_rect(
        &mut self,
        window: W,
        info: ElementInfo,
        local_rect: LogicalRect,
        output_rect: LogicalRect,
        working_area: LogicalRect,
        scale: OutputScale,
    ) -> bool {
        if self.contains(&window) {
            return false;
        }

        let (w, h) = info.constraints.clamp_size(
            local_rect.width,
            local_rect.height,
            HARD_MIN_FLOATING_SIZE,
        );
        let global = LogicalRect::new(
            output_rect.x + sanitize_coord(local_rect.x),
            output_rect.y + sanitize_coord(local_rect.y),
            w,
            h,
        )
        .clamp_within_bounds(working_area);

        let raw_local_rect = LogicalRect::new(
            global.x - output_rect.x,
            global.y - output_rect.y,
            global.width,
            global.height,
        );
        let min_unit = scale.min_logical_unit();
        let snapped_rect = global.snap_edges(scale, (min_unit, min_unit));

        self.entries.push(FloatingEntry {
            window,
            raw_local_rect,
            snapped_rect,
        });
        true
    }

    /// Removes `window` from the Z-stack, preserving the relative Z-order of remaining windows.
    pub fn remove(&mut self, window: &W) -> Option<FloatingEntry<W>> {
        let idx = self.entries.iter().position(|e| e.window == *window)?;
        Some(self.entries.remove(idx))
    }

    /// Raises `window` to the top (frontmost) position of the Z-stack.
    pub fn raise(&mut self, window: W) -> bool {
        let Some(idx) = self.entries.iter().position(|e| e.window == window) else {
            return false;
        };
        if idx + 1 < self.entries.len() {
            let entry = self.entries.remove(idx);
            self.entries.push(entry);
        }
        true
    }

    /// Moves `window` to `new_global_pos`, applying `12 px` magnetic snap-to-edge and snap-to-gap
    /// when `snap_magnetic` is enabled (`Super + LeftClick` drag).
    #[expect(
        clippy::too_many_arguments,
        reason = "Pure layout helper takes explicit output and spacing metrics without shared state"
    )]
    pub fn move_window(
        &mut self,
        window: W,
        new_global_pos: (f64, f64),
        snap_magnetic: bool,
        output_rect: LogicalRect,
        working_area: LogicalRect,
        scale: OutputScale,
        gaps_in: f64,
        border_width: f64,
    ) -> bool {
        let Some(idx) = self.entries.iter().position(|e| e.window == window) else {
            return false;
        };
        let Some(current) = self.entries.get(idx).cloned() else {
            return false;
        };

        let raw_x = if new_global_pos.0.is_finite() {
            new_global_pos.0
        } else {
            current.snapped_rect.x
        };
        let raw_y = if new_global_pos.1.is_finite() {
            new_global_pos.1
        } else {
            current.snapped_rect.y
        };

        let mut candidate = LogicalRect::new(
            raw_x,
            raw_y,
            current.raw_local_rect.width,
            current.raw_local_rect.height,
        )
        .clamp_within_bounds(output_rect);

        if snap_magnetic {
            let gap_in_s = snap_gap(gaps_in, scale);
            let border_s = snap_border_width(border_width, scale);
            candidate = apply_magnetic_snap(
                candidate,
                window,
                &self.entries,
                output_rect,
                working_area,
                gap_in_s,
                border_s,
            );
        }

        let min_unit = scale.min_logical_unit();
        let snapped_rect = candidate.snap_edges(scale, (min_unit, min_unit));
        let raw_local_rect = LogicalRect::new(
            candidate.x - output_rect.x,
            candidate.y - output_rect.y,
            candidate.width,
            candidate.height,
        );

        if let Some(slot) = self.entries.get_mut(idx) {
            slot.raw_local_rect = raw_local_rect;
            slot.snapped_rect = snapped_rect;
        }
        true
    }

    /// Resizes `window` relative to `initial_rect` along `edges` while obeying `constraints`.
    #[expect(
        clippy::too_many_arguments,
        reason = "Pure layout helper takes explicit grab snapshot, constraints, and output scale"
    )]
    pub fn resize_window(
        &mut self,
        window: W,
        initial_rect: LogicalRect,
        edges: ResizeEdge,
        dx: f64,
        dy: f64,
        constraints: SizeConstraints,
        output_rect: LogicalRect,
        scale: OutputScale,
    ) -> bool {
        let Some(slot) = self.entries.iter_mut().find(|e| e.window == window) else {
            return false;
        };

        let resized = initial_rect
            .apply_resize(edges, dx, dy, constraints, HARD_MIN_FLOATING_SIZE)
            .clamp_within_bounds(output_rect);
        let min_unit = scale.min_logical_unit();
        let snapped_rect = resized.snap_edges(scale, (min_unit, min_unit));

        slot.raw_local_rect = LogicalRect::new(
            resized.x - output_rect.x,
            resized.y - output_rect.y,
            resized.width,
            resized.height,
        );
        slot.snapped_rect = snapped_rect;
        true
    }

    /// Recomputes all snapped geometries from un-snapped `raw_local_rect` values when an output
    /// changes scale/resolution or when a workspace migrates between mixed-DPI monitors.
    pub fn recompute_geometries(
        &mut self,
        elements: &IndexMap<W, ElementInfo>,
        output_rect: LogicalRect,
        working_area: LogicalRect,
        scale: OutputScale,
    ) {
        let min_unit = scale.min_logical_unit();
        for entry in &mut self.entries {
            let constraints = elements
                .get(&entry.window)
                .map(|i| i.constraints)
                .unwrap_or_default();
            let (w, h) = constraints.clamp_size(
                entry.raw_local_rect.width,
                entry.raw_local_rect.height,
                HARD_MIN_FLOATING_SIZE,
            );
            let global = LogicalRect::new(
                output_rect.x + sanitize_coord(entry.raw_local_rect.x),
                output_rect.y + sanitize_coord(entry.raw_local_rect.y),
                w,
                h,
            )
            .clamp_within_bounds(working_area.width_or_fallback(output_rect));

            entry.raw_local_rect.width = w;
            entry.raw_local_rect.height = h;
            entry.snapped_rect = global.snap_edges(scale, (min_unit, min_unit));
        }
    }

    /// Directional neighbor lookup among floating windows using the 65-degree directional cone.
    #[must_use]
    pub fn find_directional_neighbor(&self, source: W, dir: Direction) -> Option<W> {
        let src_rect = self.rect_of(&source)?;
        let (src_cx, src_cy) = src_rect.center();

        let mut best: Option<(W, f64)> = None;
        for entry in &self.entries {
            if entry.window == source {
                continue;
            }
            let cand_rect = entry.snapped_rect;
            let (cand_cx, cand_cy) = cand_rect.center();
            let dx = cand_cx - src_cx;
            let dy = cand_cy - src_cy;

            let (primary, orthogonal) = match dir {
                Direction::Left => (-dx, dy.abs()),
                Direction::Right => (dx, dy.abs()),
                Direction::Up => (-dy, dx.abs()),
                Direction::Down => (dy, dx.abs()),
            };

            if primary <= 1e-6 || orthogonal > primary * CONE_TAN_65_DEG {
                continue;
            }

            let score = primary + 2.5 * orthogonal;
            if best.is_none_or(|(_, best_score)| score < best_score) {
                best = Some((entry.window, score));
            }
        }

        best.map(|(w, _)| w)
    }

    fn compute_initial_global_rect(
        &self,
        info: ElementInfo,
        explicit_rect: Option<LogicalRect>,
        center: bool,
        output_rect: LogicalRect,
        working_area: LogicalRect,
        cascade_idx: u32,
    ) -> LogicalRect {
        let area = if working_area.width >= HARD_MIN_FLOATING_SIZE.0
            && working_area.height >= HARD_MIN_FLOATING_SIZE.1
        {
            working_area
        } else {
            output_rect
        };

        let max_usable_w = (area.width * 0.92).max(HARD_MIN_FLOATING_SIZE.0);
        let max_usable_h = (area.height * 0.92).max(HARD_MIN_FLOATING_SIZE.1);

        let (base_w, base_h) = if let Some(rect) = explicit_rect {
            (rect.width, rect.height)
        } else if let Some((pref_w, pref_h)) = info.preferred_floating_size {
            (pref_w, pref_h)
        } else {
            (
                (area.width * 0.60).clamp(320.0, 960.0),
                (area.height * 0.65).clamp(240.0, 720.0),
            )
        };

        let (clamped_w, clamped_h) = info.constraints.clamp_size(
            base_w.min(max_usable_w),
            base_h.min(max_usable_h),
            HARD_MIN_FLOATING_SIZE,
        );

        if let Some(rect) = explicit_rect
            && !center
            && rect.x.is_finite()
            && rect.y.is_finite()
        {
            return LogicalRect::new(rect.x, rect.y, clamped_w, clamped_h)
                .clamp_within_bounds(area);
        }

        if center || self.entries.is_empty() {
            let cx = area.x + (area.width - clamped_w) * 0.5;
            let cy = area.y + (area.height - clamped_h) * 0.5;
            return LogicalRect::new(cx, cy, clamped_w, clamped_h).clamp_within_bounds(area);
        }

        let slack_x = (area.width - clamped_w).max(0.0);
        let slack_y = (area.height - clamped_h).max(0.0);
        let step_offset = f64::from((cascade_idx % 8).saturating_add(1)) * CASCADE_STEP;
        let x = area.x
            + if slack_x > 1.0 {
                step_offset % slack_x
            } else {
                0.0
            };
        let y = area.y
            + if slack_y > 1.0 {
                step_offset % slack_y
            } else {
                0.0
            };

        LogicalRect::new(x, y, clamped_w, clamped_h).clamp_within_bounds(area)
    }
}

trait AreaFallback {
    fn width_or_fallback(self, fallback: Self) -> Self;
}

impl AreaFallback for LogicalRect {
    fn width_or_fallback(self, fallback: Self) -> Self {
        if self.width > 1.0 && self.height > 1.0 {
            self
        } else {
            fallback
        }
    }
}

/// Applies `12 px` magnetic snapping against output edges, outer-gap working area edges, and
/// neighboring floating windows (`snap-to-edge` & `snap-to-gap`, `02_WM_SPEC.md` §1.4).
fn apply_magnetic_snap<W: LayoutElement>(
    rect: LogicalRect,
    moving_window: W,
    entries: &[FloatingEntry<W>],
    output_rect: LogicalRect,
    working_area: LogicalRect,
    gap_in_s: f64,
    border_s: f64,
) -> LogicalRect {
    let mut best_dx: Option<(f64, f64)> = None; // (abs_dist, snapped_x)
    let mut best_dy: Option<(f64, f64)> = None; // (abs_dist, snapped_y)

    let mut try_snap_x = |target_x: f64| {
        let dist = (rect.x - target_x).abs();
        if dist <= MAGNETIC_SNAP_DISTANCE && best_dx.is_none_or(|(best, _)| dist < best) {
            best_dx = Some((dist, target_x));
        }
    };
    let mut try_snap_y = |target_y: f64| {
        let dist = (rect.y - target_y).abs();
        if dist <= MAGNETIC_SNAP_DISTANCE && best_dy.is_none_or(|(best, _)| dist < best) {
            best_dy = Some((dist, target_y));
        }
    };

    // 1. Working area edges (already inset by `gaps_out + border_s`).
    try_snap_x(working_area.x);
    try_snap_x((working_area.x + working_area.width) - rect.width);
    try_snap_y(working_area.y);
    try_snap_y((working_area.y + working_area.height) - rect.height);

    // 2. Raw monitor edges (inset only by `border_s` so borders remain flush on screen).
    try_snap_x(output_rect.x + border_s);
    try_snap_x((output_rect.x + output_rect.width) - border_s - rect.width);
    try_snap_y(output_rect.y + border_s);
    try_snap_y((output_rect.y + output_rect.height) - border_s - rect.height);

    // 3. Snap-to-gap and edge alignment against sibling floating windows on the same workspace.
    let inter_window_gap = 2.0 * border_s + 2.0 * gap_in_s;
    for other in entries {
        if other.window == moving_window {
            continue;
        }
        let o = other.snapped_rect;
        let vert_overlap = interval_overlap(rect.y, rect.y + rect.height, o.y, o.y + o.height)
            > -MAGNETIC_SNAP_DISTANCE;
        let horiz_overlap = interval_overlap(rect.x, rect.x + rect.width, o.x, o.x + o.width)
            > -MAGNETIC_SNAP_DISTANCE;

        if vert_overlap {
            // Left of `other` with gap, or right of `other` with gap, or aligned edges.
            try_snap_x(o.x - inter_window_gap - rect.width);
            try_snap_x(o.x + o.width + inter_window_gap);
            try_snap_x(o.x);
            try_snap_x((o.x + o.width) - rect.width);
        }
        if horiz_overlap {
            // Above `other` with gap, or below `other` with gap, or aligned edges.
            try_snap_y(o.y - inter_window_gap - rect.height);
            try_snap_y(o.y + o.height + inter_window_gap);
            try_snap_y(o.y);
            try_snap_y((o.y + o.height) - rect.height);
        }
    }

    let final_x = best_dx.map_or(rect.x, |(_, sx)| sx);
    let final_y = best_dy.map_or(rect.y, |(_, sy)| sy);
    let _ = snap_to_physical_grid; // Keep module imports explicit.
    LogicalRect::new(final_x, final_y, rect.width, rect.height)
}

#[inline]
fn interval_overlap(a0: f64, a1: f64, b0: f64, b1: f64) -> f64 {
    a1.min(b1) - a0.max(b0)
}

#[inline]
fn sanitize_coord(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use crate::{
        geometry::{LogicalRect, OutputScale},
        layout::{ElementInfo, LayoutElement, floating::FloatingStack},
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct Win(u64);
    impl LayoutElement for Win {
        fn id_raw(&self) -> u64 {
            self.0
        }
    }

    #[test]
    fn magnetic_snap_attracts_within_12px_threshold() {
        let mut stack = FloatingStack::new();
        let out_rect = LogicalRect::new(0.0, 0.0, 1920.0, 1080.0);
        let work_area = LogicalRect::new(12.0, 12.0, 1896.0, 1056.0);
        let scale = OutputScale::new(1.0);

        assert!(stack.insert(
            Win(1),
            ElementInfo {
                preferred_floating_size: Some((400.0, 300.0)),
                ..ElementInfo::default()
            },
            None,
            true,
            out_rect,
            work_area,
            scale,
        ));

        // Drag within 9 px of `work_area.x = 12.0` and `work_area.y = 12.0` -> snaps cleanly to (12, 12).
        assert!(stack.move_window(
            Win(1),
            (21.0, 19.0),
            true,
            out_rect,
            work_area,
            scale,
            5.0,
            2.0,
        ));
        let r = stack.rect_of(&Win(1));
        assert_eq!(r, Some(LogicalRect::new(12.0, 12.0, 400.0, 300.0)));

        // Drag 30 px away -> free movement without snapping.
        assert!(stack.move_window(
            Win(1),
            (50.0, 60.0),
            true,
            out_rect,
            work_area,
            scale,
            5.0,
            2.0,
        ));
        assert_eq!(
            stack.rect_of(&Win(1)),
            Some(LogicalRect::new(50.0, 60.0, 400.0, 300.0))
        );
    }
}
