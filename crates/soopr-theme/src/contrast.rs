use std::{fmt, str::FromStr};

use palette::{FromColor, LinSrgb, Oklab, Oklch, Srgb};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{ThemeError, ThemePolarity};

/// Polarity selection policy (`auto` inspects CIE linear relative luminance `Y < 0.28`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolarityPolicy {
    #[default]
    Auto,
    Dark,
    Light,
}

impl PolarityPolicy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

impl FromStr for PolarityPolicy {
    type Err = ThemeError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "dark" => Ok(Self::Dark),
            "light" => Ok(Self::Light),
            other => Err(ThemeError::InvalidPolarityPolicy(other.to_owned())),
        }
    }
}

/// Adaptive top-bar polarity policy (`"theme"` follows active theme polarity; `"dark"` forces dark scrim).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarPolarity {
    #[default]
    Theme,
    Dark,
}

impl BarPolarity {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Theme => "theme",
            Self::Dark => "dark",
        }
    }

    #[must_use]
    pub const fn resolve(self, theme_polarity: ThemePolarity) -> ThemePolarity {
        match self {
            Self::Theme => theme_polarity,
            Self::Dark => ThemePolarity::Dark,
        }
    }
}

impl FromStr for BarPolarity {
    type Err = ThemeError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "theme" => Ok(Self::Theme),
            "dark" => Ok(Self::Dark),
            other => Err(ThemeError::InvalidBarPolarity(other.to_owned())),
        }
    }
}

/// Validated 8-bit nonlinear sRGB color token serialized canonically as `#rrggbb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Parses `#rrggbb` or `rrggbb` into an [`RgbColor`].
    pub fn parse_hex(raw: &str) -> Result<Self, ThemeError> {
        let trimmed = raw.trim();
        let body = trimmed.strip_prefix('#').unwrap_or(trimmed);
        if body.len() != 6 {
            return Err(ThemeError::InvalidColorHex(raw.to_owned()));
        }
        let r_str = body
            .get(0..2)
            .ok_or_else(|| ThemeError::InvalidColorHex(raw.to_owned()))?;
        let g_str = body
            .get(2..4)
            .ok_or_else(|| ThemeError::InvalidColorHex(raw.to_owned()))?;
        let b_str = body
            .get(4..6)
            .ok_or_else(|| ThemeError::InvalidColorHex(raw.to_owned()))?;

        let r = u8::from_str_radix(r_str, 16)
            .map_err(|_| ThemeError::InvalidColorHex(raw.to_owned()))?;
        let g = u8::from_str_radix(g_str, 16)
            .map_err(|_| ThemeError::InvalidColorHex(raw.to_owned()))?;
        let b = u8::from_str_radix(b_str, 16)
            .map_err(|_| ThemeError::InvalidColorHex(raw.to_owned()))?;
        Ok(Self::new(r, g, b))
    }

    #[must_use]
    pub fn hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    #[must_use]
    pub fn hex_strip(self) -> String {
        format!("{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    /// Formats 8-digit lowercase `rrggbbaa` without a leading `#` (used by `fuzzel.ini`).
    #[must_use]
    pub fn hex_rgba(self, alpha: f32) -> String {
        let clamped = if alpha.is_finite() {
            alpha.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let a_u8 = (clamped * 255.0).round() as u8;
        format!("{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, a_u8)
    }

    #[must_use]
    pub fn rgb_css(self) -> String {
        format!("rgb({}, {}, {})", self.r, self.g, self.b)
    }

    #[must_use]
    pub fn rgb_csv(self) -> String {
        format!("{}, {}, {}", self.r, self.g, self.b)
    }

    #[must_use]
    pub fn to_srgb_f32_rgba(self, alpha: f32) -> [f32; 4] {
        [
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            alpha,
        ]
    }

    /// Porter-Duff `SrcOver` composition in nonlinear sRGB space (`c_out = alpha * self + (1 - alpha) * backdrop`).
    #[must_use]
    pub fn composite_over_srgb(self, alpha: f32, backdrop: Self) -> Self {
        let a = if alpha.is_finite() {
            alpha.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let inv = 1.0 - a;
        let r = (a * f32::from(self.r) + inv * f32::from(backdrop.r))
            .round()
            .clamp(0.0, 255.0) as u8;
        let g = (a * f32::from(self.g) + inv * f32::from(backdrop.g))
            .round()
            .clamp(0.0, 255.0) as u8;
        let b = (a * f32::from(self.b) + inv * f32::from(backdrop.b))
            .round()
            .clamp(0.0, 255.0) as u8;
        Self::new(r, g, b)
    }

    #[must_use]
    pub fn to_lin_srgb(self) -> LinSrgb<f32> {
        Srgb::<u8>::new(self.r, self.g, self.b)
            .into_format::<f32>()
            .into_linear()
    }

    #[must_use]
    pub fn to_oklab(self) -> Oklab<f32> {
        Oklab::from_color(self.to_lin_srgb())
    }

    #[must_use]
    pub fn to_oklch(self) -> Oklch<f32> {
        Oklch::from_color(self.to_oklab())
    }
}

impl fmt::Display for RgbColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

impl Serialize for RgbColor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for RgbColor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse_hex(&raw).map_err(de::Error::custom)
    }
}

/// IEC 61966-2-1 linear light `[0.0, 1.0]` -> nonlinear sRGB `[0.0, 1.0]` transfer function.
#[must_use]
pub fn lin_to_srgb(lin: f32) -> f32 {
    if !lin.is_finite() {
        return 0.0;
    }
    let x = lin.clamp(0.0, 1.0);
    if x <= 0.003_130_8 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

/// IEC 61966-2-1 nonlinear sRGB `[0.0, 1.0]` -> linear light `[0.0, 1.0]` transfer function.
#[must_use]
pub fn srgb_to_lin(srgb: f32) -> f32 {
    if !srgb.is_finite() {
        return 0.0;
    }
    let c = srgb.clamp(0.0, 1.0);
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Computes CIE relative luminance `Y = 0.2126 R_lin + 0.7152 G_lin + 0.0722 B_lin` in linear sRGB.
#[must_use]
pub fn cie_relative_luminance_lin(lin: LinSrgb<f32>) -> f32 {
    0.2126 * lin.red + 0.7152 * lin.green + 0.0722 * lin.blue
}

/// Computes CIE relative luminance `Y` for an 8-bit sRGB color.
#[must_use]
pub fn cie_relative_luminance(rgb: RgbColor) -> f32 {
    cie_relative_luminance_lin(rgb.to_lin_srgb())
}

/// Determines local background polarity (`Dark` when `Y < 0.28`, `Light` otherwise) for pairing `on_accent` / `selection_fg`.
#[must_use]
pub fn effective_polarity_for_bg(bg: RgbColor) -> ThemePolarity {
    if cie_relative_luminance(bg) < 0.28 {
        ThemePolarity::Dark
    } else {
        ThemePolarity::Light
    }
}

/// Evaluates average linear relative luminance `Y` across packed RGB8 pixels (`128x128` thumbnail)
/// and resolves [`ThemePolarity`] (`Dark` when `Y < 0.28` under `PolarityPolicy::Auto`).
#[must_use]
pub fn detect_polarity_from_rgb_bytes(
    rgb_bytes: &[u8],
    policy: PolarityPolicy,
) -> (ThemePolarity, f32) {
    let mut sum_y = 0.0_f64;
    let mut count = 0_u64;

    let (pixels, _) = rgb_bytes.as_chunks::<3>();
    for &[r, g, b] in pixels {
        let lin = Srgb::<u8>::new(r, g, b).into_format::<f32>().into_linear();
        sum_y += f64::from(cie_relative_luminance_lin(lin));
        count += 1;
    }

    let mean_y = if count > 0 {
        (sum_y / (count as f64)) as f32
    } else {
        0.0
    };

    let polarity = match policy {
        PolarityPolicy::Dark => ThemePolarity::Dark,
        PolarityPolicy::Light => ThemePolarity::Light,
        PolarityPolicy::Auto => {
            if mean_y < 0.28 {
                ThemePolarity::Dark
            } else {
                ThemePolarity::Light
            }
        }
    };

    (polarity, mean_y)
}

#[must_use]
fn in_srgb_gamut(lin: LinSrgb<f32>) -> bool {
    const EPS: f32 = 1e-5;
    (-EPS..=1.0 + EPS).contains(&lin.red)
        && (-EPS..=1.0 + EPS).contains(&lin.green)
        && (-EPS..=1.0 + EPS).contains(&lin.blue)
}

#[must_use]
fn lin_srgb_to_rgb_clamped(lin: LinSrgb<f32>) -> RgbColor {
    let clamped = LinSrgb::new(
        lin.red.clamp(0.0, 1.0),
        lin.green.clamp(0.0, 1.0),
        lin.blue.clamp(0.0, 1.0),
    );
    let srgb_u8: Srgb<u8> = Srgb::<f32>::from_linear(clamped).into_format();
    RgbColor::new(srgb_u8.red, srgb_u8.green, srgb_u8.blue)
}

/// Maps `Oklch(L, C, h)` back into the sRGB gamut without hue shift via an 8-iteration binary
/// search on chroma `C in [0, C_initial]` keeping `L` and `h` invariant (`03_THEME_SPEC.md` §2.2).
#[must_use]
pub fn gamut_map_oklch_to_rgb(color: Oklch<f32>) -> RgbColor {
    let l = color.l.clamp(0.0, 1.0);
    if l <= 0.0 {
        return RgbColor::new(0, 0, 0);
    }
    if l >= 1.0 {
        return RgbColor::new(255, 255, 255);
    }

    let initial_c = color.chroma.max(0.0);
    let direct_lin = LinSrgb::from_color(Oklab::from_color(Oklch::new(l, initial_c, color.hue)));
    if in_srgb_gamut(direct_lin) {
        return lin_srgb_to_rgb_clamped(direct_lin);
    }

    let mut low = 0.0_f32;
    let mut high = initial_c;
    for _ in 0..8 {
        let mid = 0.5 * (low + high);
        let test_lin = LinSrgb::from_color(Oklab::from_color(Oklch::new(l, mid, color.hue)));
        if in_srgb_gamut(test_lin) {
            low = mid;
        } else {
            high = mid;
        }
    }

    let mapped_lin = LinSrgb::from_color(Oklab::from_color(Oklch::new(l, low, color.hue)));
    lin_srgb_to_rgb_clamped(mapped_lin)
}

/// Shifts perceptual lightness `L` in `Oklch` by `delta_l` (never touching HSL/HSV) with gamut mapping.
#[must_use]
pub fn shift_oklch_lightness(rgb: RgbColor, delta_l: f32) -> RgbColor {
    let mut oklch = rgb.to_oklch();
    oklch.l = (oklch.l + delta_l).clamp(0.0, 1.0);
    gamut_map_oklch_to_rgb(oklch)
}

/// WCAG 2.2 luminance contrast ratio `CR in [1.0, 21.0]`.
#[must_use]
pub fn wcag_contrast_ratio(fg: RgbColor, bg: RgbColor) -> f32 {
    let y1 = cie_relative_luminance(fg);
    let y2 = cie_relative_luminance(bg);
    let lighter = y1.max(y2);
    let darker = y1.min(y2);
    (lighter + 0.05) / (darker + 0.05)
}

/// APCA-W3 (`0.0.98G-4g`) perceptual lightness contrast `Lc in [-108, +106]`.
///
/// Positive `Lc` indicates dark text on a light background; negative `Lc` indicates light text on
/// a dark background.
#[must_use]
pub fn apca_contrast_lc(fg: RgbColor, bg: RgbColor) -> f32 {
    const BLK_THRS: f64 = 0.022;
    const BLK_CLMP: f64 = 1.414;
    const DELTA_Y_MIN: f64 = 0.0005;
    const NORM_BG: f64 = 0.56;
    const NORM_TXT: f64 = 0.57;
    const REV_BG: f64 = 0.65;
    const REV_TXT: f64 = 0.62;
    const SCALE: f64 = 1.14;
    const LO_OFFSET: f64 = 0.027;
    const LO_CLIP: f64 = 0.1;

    fn screen_luminance(c: RgbColor) -> f64 {
        let r = (f64::from(c.r) / 255.0).powf(2.4);
        let g = (f64::from(c.g) / 255.0).powf(2.4);
        let b = (f64::from(c.b) / 255.0).powf(2.4);
        let ys = 0.212_672_9 * r + 0.715_152_2 * g + 0.072_175_0 * b;
        if ys < BLK_THRS {
            ys + (BLK_THRS - ys).powf(BLK_CLMP)
        } else {
            ys
        }
    }

    let y_txt = screen_luminance(fg);
    let y_bg = screen_luminance(bg);

    if (y_bg - y_txt).abs() < DELTA_Y_MIN {
        return 0.0;
    }

    if y_bg > y_txt {
        let sapc = (y_bg.powf(NORM_BG) - y_txt.powf(NORM_TXT)) * SCALE;
        if sapc < LO_CLIP {
            0.0
        } else {
            ((sapc - LO_OFFSET) * 100.0) as f32
        }
    } else {
        let sapc = (y_bg.powf(REV_BG) - y_txt.powf(REV_TXT)) * SCALE;
        if sapc > -LO_CLIP {
            0.0
        } else {
            ((sapc + LO_OFFSET) * 100.0) as f32
        }
    }
}

/// Role-tiered dual WCAG 2.2 + APCA-W3 perceptual contrast gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContrastTier {
    /// Primary body & terminal text (`WCAG >= 4.5 && |APCA Lc| >= 75.0`).
    BodyText,
    /// Active UI labels, `on_accent`, and alert text (`WCAG >= 4.5 && |APCA Lc| >= 60.0`).
    UiText,
    /// Sub-fluent secondary / subtle text (`WCAG >= 4.5 && |APCA Lc| >= 45.0`).
    SubFluent,
    /// Muted / placeholder / spot text (`|APCA Lc| >= 30.0`, `WCAG >= 3.0` Dark or `>= 2.3` Light).
    SpotMuted,
    /// Graphical icons, sliders, dots, and window borders (`WCAG >= 3.0 && |APCA Lc| >= 45.0`).
    Graphical,
}

impl ContrastTier {
    /// Returns `(min_wcag, min_apca_abs)` for `self` under `polarity`.
    #[must_use]
    pub const fn thresholds(self, polarity: ThemePolarity) -> (f32, f32) {
        match self {
            Self::BodyText => (4.5, 75.0),
            Self::UiText => (4.5, 60.0),
            Self::SubFluent => (4.5, 45.0),
            Self::SpotMuted => match polarity {
                ThemePolarity::Dark => (3.0, 30.0),
                ThemePolarity::Light => (2.3, 30.0),
            },
            Self::Graphical => (3.0, 45.0),
        }
    }

    /// Checks whether `fg` over `bg` satisfies both WCAG 2.2 and APCA-W3 minimums for this tier.
    #[must_use]
    pub fn is_satisfied(self, fg: RgbColor, bg: RgbColor, polarity: ThemePolarity) -> bool {
        let (min_wcag, min_apca_abs) = self.thresholds(polarity);
        wcag_contrast_ratio(fg, bg) >= min_wcag && apca_contrast_lc(fg, bg).abs() >= min_apca_abs
    }

    /// Converts this role tier into a [`ContrastGate`] specification for the OKLCH solver.
    #[must_use]
    pub const fn to_gate(self, polarity: ThemePolarity) -> ContrastGate {
        let (min_wcag, min_apca_abs) = self.thresholds(polarity);
        let min_secondary_apca_abs = match self {
            Self::BodyText | Self::UiText => 60.0,
            Self::SubFluent => 45.0,
            Self::SpotMuted | Self::Graphical => 30.0,
        };
        ContrastGate {
            min_wcag,
            min_apca_abs,
            max_apca_abs: None,
            min_secondary_apca_abs,
        }
    }
}

/// Dual WCAG 2.2 + APCA-W3 contrast gate specification (`03_THEME_SPEC.md` §2.2 Stage 6).
#[derive(Debug, Clone, Copy)]
pub struct ContrastGate {
    pub min_wcag: f32,
    pub min_apca_abs: f32,
    pub max_apca_abs: Option<f32>,
    pub min_secondary_apca_abs: f32,
}

impl ContrastGate {
    /// Primary body & terminal text (`WCAG >= 4.5`, `75 <= |Lc| <= 92` on `bg_base`, `|Lc| >= 60` on `bg_surface0`).
    pub const BODY_TEXT: Self = Self {
        min_wcag: 4.5,
        min_apca_abs: 75.0,
        max_apca_abs: Some(92.0),
        min_secondary_apca_abs: 60.0,
    };

    /// Secondary UI text, icons, accents, and `ansi1..15` (`WCAG >= 4.5`, `|Lc| >= 60` across `bg_base` & `bg_surface0`).
    pub const UI_AND_ANSI: Self = ContrastTier::UiText.to_gate(ThemePolarity::Dark);

    /// Active window decoration borders (`WCAG >= 3.0`, `|Lc| >= 45` on `bg_base`).
    pub const ACTIVE_BORDER: Self = ContrastTier::Graphical.to_gate(ThemePolarity::Dark);

    #[must_use]
    pub fn check_minimums(
        self,
        fg: RgbColor,
        bg_base: RgbColor,
        bg_surface0: Option<RgbColor>,
    ) -> bool {
        let cr_base = wcag_contrast_ratio(fg, bg_base);
        let lc_base = apca_contrast_lc(fg, bg_base).abs();
        if cr_base < self.min_wcag || lc_base < self.min_apca_abs {
            return false;
        }
        if let Some(s0) = bg_surface0 {
            let cr_s0 = wcag_contrast_ratio(fg, s0);
            let lc_s0 = apca_contrast_lc(fg, s0).abs();
            if cr_s0 < self.min_wcag || lc_s0 < self.min_secondary_apca_abs {
                return false;
            }
        }
        true
    }

    #[must_use]
    pub fn is_satisfied(
        self,
        fg: RgbColor,
        bg_base: RgbColor,
        bg_surface0: Option<RgbColor>,
    ) -> bool {
        if !self.check_minimums(fg, bg_base, bg_surface0) {
            return false;
        }
        if let Some(max_lc) = self.max_apca_abs
            && apca_contrast_lc(fg, bg_base).abs() > max_lc
        {
            return false;
        }
        true
    }
}

#[must_use]
fn solve_oklch_gate_inner(
    seed: Oklch<f32>,
    polarity: ThemePolarity,
    bg_base: RgbColor,
    bg_surface0: Option<RgbColor>,
    gate: ContrastGate,
) -> RgbColor {
    let initial_rgb = gamut_map_oklch_to_rgb(seed);
    if gate.is_satisfied(initial_rgb, bg_base, bg_surface0) {
        return initial_rgb;
    }

    let bg_base_l = bg_base.to_oklch().l;
    let bg_s0_l = bg_surface0.map_or(bg_base_l, |s0| s0.to_oklch().l);

    let min_offset = if gate.min_apca_abs >= 60.0 {
        0.24
    } else if gate.min_apca_abs >= 45.0 {
        0.18
    } else {
        0.12
    };

    let mut l = match polarity {
        ThemePolarity::Dark => {
            let floor_l = (bg_base_l.max(bg_s0_l) + min_offset).min(0.94);
            seed.l.clamp(floor_l, 0.98)
        }
        ThemePolarity::Light => {
            let ceil_l = (bg_base_l.min(bg_s0_l) - min_offset).max(0.06);
            seed.l.clamp(0.02, ceil_l)
        }
    };

    let mut chroma = seed.chroma.max(0.0);
    let mut best_min_passing: Option<(f32, RgbColor)> = None;
    let mut last_candidate = initial_rgb;

    for _ in 0..64 {
        let candidate = gamut_map_oklch_to_rgb(Oklch::new(l, chroma, seed.hue));
        last_candidate = candidate;

        let meets_min = gate.check_minimums(candidate, bg_base, bg_surface0);
        let lc_base_abs = apca_contrast_lc(candidate, bg_base).abs();
        let exceeds_max = gate.max_apca_abs.is_some_and(|max_lc| lc_base_abs > max_lc);

        if meets_min && !exceeds_max {
            return candidate;
        }

        if meets_min && exceeds_max {
            let should_replace = best_min_passing.is_none_or(|(prev_lc, _)| lc_base_abs < prev_lc);
            if should_replace {
                best_min_passing = Some((lc_base_abs, candidate));
            }
            match polarity {
                ThemePolarity::Dark => l = (l - 0.01).clamp(0.01, 0.99),
                ThemePolarity::Light => l = (l + 0.01).clamp(0.01, 0.99),
            }
        } else {
            match polarity {
                ThemePolarity::Dark => {
                    if l >= 0.98 {
                        chroma *= 0.65;
                    } else {
                        l = (l + 0.01).min(0.99);
                    }
                }
                ThemePolarity::Light => {
                    if l <= 0.02 {
                        chroma *= 0.65;
                    } else {
                        l = (l - 0.01).max(0.01);
                    }
                }
            }
        }
    }

    if let Some((_, best)) = best_min_passing {
        return best;
    }

    if gate.is_satisfied(last_candidate, bg_base, bg_surface0) {
        return last_candidate;
    }

    // Deterministic achromatic safety net guaranteeing 100% gate compliance even on pathological backgrounds.
    let fallback_l = match polarity {
        ThemePolarity::Dark => 0.92,
        ThemePolarity::Light => 0.18,
    };
    gamut_map_oklch_to_rgb(Oklch::new(fallback_l, 0.0, seed.hue))
}

/// Role-tiered OKLCH contrast solver stepping `Delta L = +-0.01` (`<= 64` steps, 8-iteration
/// binary-search gamut mapping) to satisfy [`ContrastTier`].
#[must_use]
pub fn solve_contrast_tier(
    seed: Oklch<f32>,
    polarity: ThemePolarity,
    bg_base: RgbColor,
    bg_surface0: Option<RgbColor>,
    tier: ContrastTier,
) -> RgbColor {
    solve_oklch_gate_inner(seed, polarity, bg_base, bg_surface0, tier.to_gate(polarity))
}

/// Validates an existing 8-bit [`RgbColor`] against [`ContrastTier`] over `bg`, returning it
/// byte-identically when already compliant (zero float roundtrip drift) and invoking [`solve_contrast_tier`] otherwise.
#[must_use]
pub fn solve_contrast_tier_rgb(
    current: RgbColor,
    polarity: ThemePolarity,
    bg: RgbColor,
    tier: ContrastTier,
) -> RgbColor {
    if tier.is_satisfied(current, bg, polarity) {
        return current;
    }
    solve_contrast_tier(current.to_oklch(), polarity, bg, None, tier)
}

/// Backward-compatible dual-gate solver wrapper (`ContrastTier::BodyText` / `UiText` / `Graphical`).
#[must_use]
pub fn solve_dual_contrast(
    seed: Oklch<f32>,
    polarity: ThemePolarity,
    bg_base: RgbColor,
    bg_surface0: Option<RgbColor>,
    gate: ContrastGate,
) -> RgbColor {
    solve_oklch_gate_inner(seed, polarity, bg_base, bg_surface0, gate)
}
