use serde::{Deserialize, Serialize};

/// Validated physical-to-logical output scale factor (e.g., `1.0`, `1.25`, `1.5`, `2.0`).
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
}

impl Default for OutputScale {
    fn default() -> Self {
        Self(1.0)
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

    /// Snaps both leading and trailing edges to the output's physical pixel grid
    /// (`round(v * s) / s`) to prevent 1-pixel fractional seams between adjacent tiles.
    #[must_use]
    pub fn snap_edges(self, scale: OutputScale, min_size: (f64, f64)) -> Self {
        let x1 = snap_to_physical_grid(self.x, scale);
        let y1 = snap_to_physical_grid(self.y, scale);
        let x2 = snap_to_physical_grid(self.x + self.width, scale);
        let y2 = snap_to_physical_grid(self.y + self.height, scale);

        let min_w = snap_to_physical_grid(min_size.0.max(0.0), scale);
        let min_h = snap_to_physical_grid(min_size.1.max(0.0), scale);

        Self {
            x: x1,
            y: y1,
            width: (x2 - x1).max(min_w),
            height: (y2 - y1).max(min_h),
        }
    }
}

/// Optional logical minimum and maximum size constraints reported by a client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SizeConstraints {
    pub min_size: Option<(f64, f64)>,
    pub max_size: Option<(f64, f64)>,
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

#[cfg(test)]
mod tests {
    use super::{LogicalRect, OutputScale, snap_to_physical_grid};

    #[test]
    fn edge_pair_snapping_eliminates_fractional_seam() {
        let scale = OutputScale::new(1.5);
        let left = LogicalRect::new(0.0, 0.0, 640.3, 720.0).snap_edges(scale, (1.0, 1.0));
        let right = LogicalRect::new(640.3, 0.0, 639.7, 720.0).snap_edges(scale, (1.0, 1.0));

        let seam = ((left.x + left.width) - right.x).abs();
        assert!(seam < 1e-9);
        assert!((right.x + right.width - 1280.0).abs() < 1e-9);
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
