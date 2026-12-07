use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Parametric 2D Cubic Bezier timing curve `(x1, y1, x2, y2)` with fast 4-iteration Newton-Raphson
/// solver and 20-step binary subdivision fallback (`02_WM_SPEC.md` §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CubicBezier {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
}

impl CubicBezier {
    pub const SNAPPY: Self = Self {
        x1: 0.05,
        y1: 0.90,
        x2: 0.10,
        y2: 1.00,
    };
    pub const SMOOTH: Self = Self {
        x1: 0.25,
        y1: 1.00,
        x2: 0.50,
        y2: 1.00,
    };
    pub const OVERSHOOT: Self = Self {
        x1: 0.05,
        y1: 0.90,
        x2: 0.10,
        y2: 1.08,
    };
    pub const LINEAR: Self = Self {
        x1: 0.00,
        y1: 0.00,
        x2: 1.00,
        y2: 1.00,
    };
    pub const EASE_OUT: Self = Self {
        x1: 0.00,
        y1: 0.00,
        x2: 0.58,
        y2: 1.00,
    };

    /// Constructs a validated Cubic Bezier curve. `x1`/`x2` are clamped to `[0.0, 1.0]` to guarantee
    /// monotonicity in time, while `y1`/`y2` allow controlled overshoot in `[-4.0, 4.0]`.
    #[must_use]
    pub fn new(x1: f64, y1: f64, x2: f64, y2: f64) -> Self {
        if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite() {
            return Self::LINEAR;
        }
        Self {
            x1: x1.clamp(0.0, 1.0),
            y1: y1.clamp(-4.0, 4.0),
            x2: x2.clamp(0.0, 1.0),
            y2: y2.clamp(-4.0, 4.0),
        }
    }

    /// Resolves a named curve from custom user definitions first, then built-in presets.
    #[must_use]
    pub fn from_name_or_map(name: &str, custom: &BTreeMap<String, [f64; 4]>) -> Self {
        let trimmed = name.trim();
        if let Some(&[x1, y1, x2, y2]) = custom.get(trimmed) {
            return Self::new(x1, y1, x2, y2);
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "snappy" => Self::SNAPPY,
            "smooth" => Self::SMOOTH,
            "overshoot" => Self::OVERSHOOT,
            "linear" => Self::LINEAR,
            "ease_out" | "ease-out" => Self::EASE_OUT,
            _ => Self::SNAPPY,
        }
    }

    #[inline]
    fn sample_x(self, u: f64) -> f64 {
        let cx = 3.0 * self.x1;
        let bx = 3.0 * (self.x2 - self.x1) - cx;
        let ax = 1.0 - cx - bx;
        ((ax * u + bx) * u + cx) * u
    }

    #[inline]
    fn sample_dx(self, u: f64) -> f64 {
        let cx = 3.0 * self.x1;
        let bx = 3.0 * (self.x2 - self.x1) - cx;
        let ax = 1.0 - cx - bx;
        (3.0 * ax * u + 2.0 * bx) * u + cx
    }

    #[inline]
    fn sample_y(self, u: f64) -> f64 {
        let cy = 3.0 * self.y1;
        let by = 3.0 * (self.y2 - self.y1) - cy;
        let ay = 1.0 - cy - by;
        ((ay * u + by) * u + cy) * u
    }

    /// Evaluates eased progress `y(u(t))` for normalized elapsed time `t` (`<= 0 -> 0.0`, `>= 1 -> 1.0`).
    #[must_use]
    pub fn sample(self, t: f64) -> f64 {
        if !t.is_finite() || t <= 0.0 {
            return 0.0;
        }
        if t >= 1.0 {
            return 1.0;
        }
        if (self.x1 - self.y1).abs() < 1e-9 && (self.x2 - self.y2).abs() < 1e-9 {
            return t;
        }

        // Fast 4-iteration Newton-Raphson path.
        let mut u = t;
        for _ in 0..4 {
            let err = self.sample_x(u) - t;
            if err.abs() < 1e-6 {
                return self.sample_y(u);
            }
            let dx = self.sample_dx(u);
            if dx.abs() < 1e-6 {
                break;
            }
            u = (u - err / dx).clamp(0.0, 1.0);
        }
        if (self.sample_x(u) - t).abs() < 1e-5 {
            return self.sample_y(u);
        }

        // Deterministic 20-iteration binary subdivision fallback (< 1e-6 error guaranteed).
        let mut lo = 0.0_f64;
        let mut hi = 1.0_f64;
        let mut mid = t;
        for _ in 0..20 {
            let x = self.sample_x(mid);
            if (x - t).abs() < 1e-6 {
                return self.sample_y(mid);
            }
            if t > x {
                lo = mid;
            } else {
                hi = mid;
            }
            mid = 0.5 * (lo + hi);
        }
        self.sample_y(mid)
    }
}

impl Default for CubicBezier {
    fn default() -> Self {
        Self::SNAPPY
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::CubicBezier;

    #[test]
    fn bezier_endpoints_and_linear_identity() {
        for curve in [
            CubicBezier::SNAPPY,
            CubicBezier::SMOOTH,
            CubicBezier::OVERSHOOT,
            CubicBezier::LINEAR,
            CubicBezier::EASE_OUT,
        ] {
            assert_eq!(curve.sample(-0.5), 0.0);
            assert_eq!(curve.sample(0.0), 0.0);
            assert_eq!(curve.sample(1.0), 1.0);
            assert_eq!(curve.sample(1.5), 1.0);
            assert_eq!(curve.sample(f64::NAN), 0.0);
        }

        for i in 0..=20 {
            let t = f64::from(i) / 20.0;
            assert!((CubicBezier::LINEAR.sample(t) - t).abs() < 1e-12);
        }
    }

    #[test]
    fn bezier_overshoot_exceeds_one_midflight_and_settles_at_one() {
        let mut saw_overshoot = false;
        for i in 1..100 {
            let t = f64::from(i) / 100.0;
            let y = CubicBezier::OVERSHOOT.sample(t);
            if y > 1.0 {
                saw_overshoot = true;
            }
        }
        assert!(saw_overshoot);
        assert_eq!(CubicBezier::OVERSHOOT.sample(1.0), 1.0);
    }

    #[test]
    fn binary_subdivision_fallback_converges_near_zero_slope() {
        // Steep inflection near endpoints (`x1 = 0, x2 = 1` or `x1 = 1, x2 = 0` -> zero slope at u=0.5).
        let flat_mid = CubicBezier::new(1.0, 0.0, 0.0, 1.0);
        for i in 1..100 {
            let t = f64::from(i) / 100.0;
            let y = flat_mid.sample(t);
            assert!(y.is_finite() && (0.0..=1.0).contains(&y));
        }
        // Lookup precedence: custom map overrides built-in names.
        let mut custom = BTreeMap::new();
        custom.insert(String::from("snappy"), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(
            CubicBezier::from_name_or_map("snappy", &custom),
            CubicBezier::LINEAR
        );
        assert_eq!(
            CubicBezier::from_name_or_map("ease_out", &custom),
            CubicBezier::EASE_OUT
        );
    }
}
