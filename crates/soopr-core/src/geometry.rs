use serde::{Deserialize, Serialize};

/// Validated physical-to-logical output scale factor (e.g., `1.0`, `1.25`, `1.5`, `1.75`, `2.0`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OutputScale(f64);

impl OutputScale {
    /// Minimum safe scale factor to prevent division-by-zero or pathological rounding.
    pub const MIN_SCALE: f64 = 0.25;

    #[must_use]
    pub fn new(raw: f64) -> Self {
        if raw.is_finite() && raw >= Self::MIN_SCALE {
            Self(raw)
        } else {
            Self(1.0)
        }
    }

    #[inline]
    #[must_use]
    pub const fn as_f64(self) -> f64 {
        self.0
    }

    /// Minimum positive logical pixel increment (`1.0 / scale`) representable on this output.
    #[inline]
    #[must_use]
    pub fn min_logical_unit(self) -> f64 {
        (1.0 / self.0).max(1e-3)
    }
}

impl Default for OutputScale {
    fn default() -> Self {
        Self(1.0)
    }
}

/// Interactive resize anchor edge or corner (`02_WM_SPEC.md` §1.4 & §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ResizeEdge {
    #[default]
    None,
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl ResizeEdge {
    #[inline]
    #[must_use]
    pub const fn has_left(self) -> bool {
        matches!(self, Self::Left | Self::TopLeft | Self::BottomLeft)
    }

    #[inline]
    #[must_use]
    pub const fn has_right(self) -> bool {
        matches!(self, Self::Right | Self::TopRight | Self::BottomRight)
    }

    #[inline]
    #[must_use]
    pub const fn has_top(self) -> bool {
        matches!(self, Self::Top | Self::TopLeft | Self::TopRight)
    }

    #[inline]
    #[must_use]
    pub const fn has_bottom(self) -> bool {
        matches!(self, Self::Bottom | Self::BottomLeft | Self::BottomRight)
    }

    /// Determines the natural resize edge/corner from a pointer click offset `(rel_x, rel_y)`
    /// inside a window of `(width, height)` by dividing the window into a 3x3 grid.
    #[must_use]
    pub fn from_relative_point(rel_x: f64, rel_y: f64, width: f64, height: f64) -> Self {
        let w = width.max(1.0);
        let h = height.max(1.0);
        let nx = (rel_x / w).clamp(0.0, 1.0);
        let ny = (rel_y / h).clamp(0.0, 1.0);

        let horiz = if nx < (1.0 / 3.0) {
            -1
        } else if nx > (2.0 / 3.0) {
            1
        } else {
            0
        };
        let vert = if ny < (1.0 / 3.0) {
            -1
        } else if ny > (2.0 / 3.0) {
            1
        } else {
            0
        };

        match (horiz, vert) {
            (-1, -1) => Self::TopLeft,
            (0, -1) => Self::Top,
            (1, -1) => Self::TopRight,
            (-1, 0) => Self::Left,
            (1, 0) => Self::Right,
            (-1, 1) => Self::BottomLeft,
            (0, 1) => Self::Bottom,
            (1, 1) | (0, 0) => Self::BottomRight,
            _ => Self::BottomRight,
        }
    }
}

/// Optional logical minimum and maximum size constraints reported by a client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SizeConstraints {
    pub min_size: Option<(f64, f64)>,
    pub max_size: Option<(f64, f64)>,
}

impl SizeConstraints {
    /// Clamps `(width, height)` against both client min/max hints and compositor `hard_min`.
    #[must_use]
    pub fn clamp_size(self, width: f64, height: f64, hard_min: (f64, f64)) -> (f64, f64) {
        let base_min_w = hard_min.0.max(1.0);
        let base_min_h = hard_min.1.max(1.0);

        let (min_w, min_h) = match self.min_size {
            Some((mw, mh)) => (
                if mw.is_finite() {
                    mw.max(base_min_w)
                } else {
                    base_min_w
                },
                if mh.is_finite() {
                    mh.max(base_min_h)
                } else {
                    base_min_h
                },
            ),
            None => (base_min_w, base_min_h),
        };

        let mut w = if width.is_finite() {
            width.max(min_w)
        } else {
            min_w
        };
        let mut h = if height.is_finite() {
            height.max(min_h)
        } else {
            min_h
        };

        if let Some((max_w, max_h)) = self.max_size {
            if max_w.is_finite() && max_w >= min_w {
                w = w.min(max_w);
            }
            if max_h.is_finite() && max_h >= min_h {
                h = h.min(max_h);
            }
        }

        (w, h)
    }
}

/// Logical coordinate rectangle before or after physical pixel-grid snapping.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl LogicalRect {
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[inline]
    #[must_use]
    pub fn center(self) -> (f64, f64) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    #[inline]
    #[must_use]
    pub fn contains_point(self, px: f64, py: f64) -> bool {
        px >= self.x && px <= self.x + self.width && py >= self.y && py <= self.y + self.height
    }

    /// Snaps both leading and trailing edges to the output's physical pixel grid
    /// (`round(v * s) / s`) to prevent 1-pixel fractional seams between adjacent tiles.
    #[must_use]
    pub fn snap_edges(self, scale: OutputScale, min_size: (f64, f64)) -> Self {
        let x1 = snap_to_physical_grid(self.x, scale);
        let y1 = snap_to_physical_grid(self.y, scale);
        let x2 = snap_to_physical_grid(self.x + self.width, scale);
        let y2 = snap_to_physical_grid(self.y + self.height, scale);

        let min_w = snap_to_physical_grid(min_size.0.max(0.0), scale).max(scale.min_logical_unit());
        let min_h = snap_to_physical_grid(min_size.1.max(0.0), scale).max(scale.min_logical_unit());

        Self {
            x: x1,
            y: y1,
            width: (x2 - x1).max(min_w),
            height: (y2 - y1).max(min_h),
        }
    }

    /// Computes a resized rectangle from an initial grab snapshot while keeping opposite edges
    /// anchored even when hitting minimum or maximum size constraints.
    #[must_use]
    pub fn apply_resize(
        self,
        edges: ResizeEdge,
        dx: f64,
        dy: f64,
        constraints: SizeConstraints,
        hard_min: (f64, f64),
    ) -> Self {
        let safe_dx = if dx.is_finite() { dx } else { 0.0 };
        let safe_dy = if dy.is_finite() { dy } else { 0.0 };

        let raw_w = if edges.has_left() {
            self.width - safe_dx
        } else if edges.has_right() {
            self.width + safe_dx
        } else {
            self.width
        };

        let raw_h = if edges.has_top() {
            self.height - safe_dy
        } else if edges.has_bottom() {
            self.height + safe_dy
        } else {
            self.height
        };

        let (clamped_w, clamped_h) = constraints.clamp_size(raw_w, raw_h, hard_min);

        let new_x = if edges.has_left() {
            (self.x + self.width) - clamped_w
        } else {
            self.x
        };

        let new_y = if edges.has_top() {
            (self.y + self.height) - clamped_h
        } else {
            self.y
        };

        Self::new(new_x, new_y, clamped_w, clamped_h)
    }

    /// Keeps at least a grabble portion of the rectangle inside `bounds`.
    #[must_use]
    pub fn clamp_within_bounds(self, bounds: Self) -> Self {
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return self;
        }
        let margin_x = self.width.min(64.0).min(bounds.width * 0.5);
        let margin_y = self.height.min(48.0).min(bounds.height * 0.5);

        let min_x = (bounds.x + margin_x) - self.width;
        let max_x = (bounds.x + bounds.width) - margin_x;
        let min_y = bounds.y;
        let max_y = (bounds.y + bounds.height) - margin_y;

        let x = if min_x <= max_x {
            self.x.clamp(min_x, max_x)
        } else {
            bounds.x
        };
        let y = if min_y <= max_y {
            self.y.clamp(min_y, max_y)
        } else {
            bounds.y
        };

        Self::new(x, y, self.width, self.height)
    }
}

/// Snaps a single logical scalar coordinate or dimension onto the physical pixel grid.
#[inline]
#[must_use]
pub fn snap_to_physical_grid(value: f64, scale: OutputScale) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let s = scale.as_f64();
    (value * s).round() / s
}

/// Snaps a non-negative gap dimension (`gaps_in` or `gaps_out`) onto the physical pixel grid.
#[inline]
#[must_use]
pub fn snap_gap(gap: f64, scale: OutputScale) -> f64 {
    if !gap.is_finite() || gap <= 0.0 {
        return 0.0;
    }
    snap_to_physical_grid(gap, scale)
}

/// Snaps a border thickness onto the physical pixel grid, guaranteeing at least 1 physical pixel
/// (`1.0 / scale`) whenever `border_width > 0.0` (`02_WM_SPEC.md` §1.3).
#[inline]
#[must_use]
pub fn snap_border_width(border_width: f64, scale: OutputScale) -> f64 {
    if !border_width.is_finite() || border_width <= 0.0 {
        return 0.0;
    }
    snap_to_physical_grid(border_width, scale).max(scale.min_logical_unit())
}

#[cfg(test)]
mod tests {
    use super::{
        LogicalRect, OutputScale, ResizeEdge, SizeConstraints, snap_border_width, snap_gap,
        snap_to_physical_grid,
    };

    #[test]
    fn edge_pair_snapping_eliminates_fractional_seam() {
        for raw_scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let scale = OutputScale::new(raw_scale);
            let left = LogicalRect::new(0.0, 0.0, 640.3, 720.0).snap_edges(scale, (1.0, 1.0));
            let right = LogicalRect::new(640.3, 0.0, 639.7, 720.0).snap_edges(scale, (1.0, 1.0));

            let seam = ((left.x + left.width) - right.x).abs();
            assert!(seam < 1e-9);
            assert!((right.x + right.width - 1280.0).abs() < 1e-9);
        }
    }

    #[test]
    fn border_and_gap_snapping_respect_fractional_dpi() {
        let scale_150 = OutputScale::new(1.5);
        assert!((snap_border_width(2.0, scale_150) - 2.0).abs() < 1e-9);
        // Very thin positive border still snaps to at least 1 physical pixel (1 / 1.5 = 0.6666...).
        assert!((snap_border_width(0.1, scale_150) - (1.0 / 1.5)).abs() < 1e-9);
        assert_eq!(snap_border_width(0.0, scale_150), 0.0);
        assert!((snap_gap(5.0, scale_150) - (8.0 / 1.5)).abs() < 1e-9);
    }

    #[test]
    fn resize_from_top_left_keeps_bottom_right_anchored_at_min_size() {
        let initial = LogicalRect::new(100.0, 100.0, 400.0, 300.0);
        let constraints = SizeConstraints {
            min_size: Some((200.0, 150.0)),
            max_size: None,
        };
        let resized =
            initial.apply_resize(ResizeEdge::TopLeft, 350.0, 250.0, constraints, (64.0, 48.0));
        assert!((resized.width - 200.0).abs() < 1e-9);
        assert!((resized.height - 150.0).abs() < 1e-9);
        assert!(((resized.x + resized.width) - 500.0).abs() < 1e-9);
        assert!(((resized.y + resized.height) - 400.0).abs() < 1e-9);
    }

    #[test]
    fn invalid_scale_falls_back_to_unit_scale() {
        assert_eq!(OutputScale::new(f64::NAN).as_f64(), 1.0);
        assert_eq!(OutputScale::new(-2.0).as_f64(), 1.0);
        assert_eq!(
            snap_to_physical_grid(f64::INFINITY, OutputScale::default()),
            0.0
        );
    }
}
