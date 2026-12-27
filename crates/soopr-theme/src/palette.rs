use std::{
    fs,
    path::{Path, PathBuf},
};

use image::{GenericImageView, Rgb, RgbImage};
use palette::{FromColor, Hsl, OklabHue, Oklch, Srgb};
use serde::{Deserialize, Serialize};
use soopr_ipc::ThemeGpuUniforms;

use crate::{
    ThemeError, ThemePolarity,
    contrast::{
        BarPolarity, ContrastGate, ContrastTier, PolarityPolicy, RgbColor, cie_relative_luminance,
        effective_polarity_for_bg, gamut_map_oklch_to_rgb, solve_contrast_tier,
        solve_contrast_tier_rgb, solve_dual_contrast,
    },
    extract::{
        BAR_BG_ALPHA_LIGHT_MAX, BAR_BG_ALPHA_LIGHT_MIN, BAR_BG_ALPHA_MAX, BAR_BG_ALPHA_MIN,
        WeightedOklchCluster, compute_bar_bg_alpha,
    },
};

const BUILTIN_CATPPUCCIN_MOCHA: &str = include_str!("../../../assets/themes/catppuccin-mocha.toml");
const BUILTIN_CATPPUCCIN_LATTE: &str = include_str!("../../../assets/themes/catppuccin-latte.toml");
const BUILTIN_TOKYO_NIGHT: &str = include_str!("../../../assets/themes/tokyo-night.toml");
const BUILTIN_GRUVBOX_MATERIAL: &str = include_str!("../../../assets/themes/gruvbox-material.toml");

const BUILTIN_PRESETS: &[(&str, &str)] = &[
    ("catppuccin-mocha", BUILTIN_CATPPUCCIN_MOCHA),
    ("catppuccin-latte", BUILTIN_CATPPUCCIN_LATTE),
    ("tokyo-night", BUILTIN_TOKYO_NIGHT),
    ("gruvbox-material", BUILTIN_GRUVBOX_MATERIAL),
];

const fn default_true() -> bool {
    true
}

const fn default_border_angle_deg() -> f32 {
    45.0
}

const fn default_inactive_border_alpha() -> f32 {
    0.70
}

/// Atomic `dconf` GTK / XDG Desktop Portal settings paired with a theme palette.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GtkThemeSettings {
    pub gtk_theme: String,
    pub icon_theme: String,
    pub cursor_theme: String,
    pub cursor_size: u32,
}

impl GtkThemeSettings {
    #[must_use]
    pub fn for_polarity(polarity: ThemePolarity) -> Self {
        match polarity {
            ThemePolarity::Dark => Self {
                gtk_theme: String::from("Adwaita-dark"),
                icon_theme: String::from("Papirus-Dark"),
                cursor_theme: String::from("catppuccin-mocha-light-cursors"),
                cursor_size: 34,
            },
            ThemePolarity::Light => Self {
                gtk_theme: String::from("Adwaita"),
                icon_theme: String::from("Papirus-Light"),
                cursor_theme: String::from("catppuccin-latte-dark-cursors"),
                cursor_size: 34,
            },
        }
    }
}

impl Default for GtkThemeSettings {
    fn default() -> Self {
        Self::for_polarity(ThemePolarity::Dark)
    }
}

/// GPU window border gradient specification (`45 deg` active & alpha-blended inactive borders).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GpuBorderTokens {
    pub active_start: RgbColor,
    pub active_end: RgbColor,
    pub inactive_start: RgbColor,
    pub inactive_end: RgbColor,
    #[serde(default = "default_inactive_border_alpha")]
    pub inactive_alpha: f32,
    #[serde(default = "default_border_angle_deg")]
    pub angle_deg: f32,
}

impl GpuBorderTokens {
    #[must_use]
    pub const fn from_semantic(colors: &SemanticColors, polarity: ThemePolarity) -> Self {
        let inactive_alpha = match polarity {
            ThemePolarity::Dark => 0.70,
            ThemePolarity::Light => 0.65,
        };
        Self {
            active_start: colors.border_active,
            active_end: colors.accent_secondary,
            inactive_start: colors.border_inactive,
            inactive_end: colors.border_inactive,
            inactive_alpha,
            angle_deg: 45.0,
        }
    }
}

impl Default for GpuBorderTokens {
    fn default() -> Self {
        Self {
            active_start: RgbColor::new(0xcb, 0xa6, 0xf7),
            active_end: RgbColor::new(0xf5, 0xe0, 0xdc),
            inactive_start: RgbColor::new(0xb4, 0xbe, 0xfe),
            inactive_end: RgbColor::new(0x6c, 0x70, 0x86),
            inactive_alpha: 0.70,
            angle_deg: 45.0,
        }
    }
}

/// Frosted glass tokens for the adaptive top bar (Waybar) and Control Center (SwayNC).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GlassTokens {
    pub bar_bg: RgbColor,
    pub bar_fg: RgbColor,
    pub bar_bg_alpha: f32,
    pub cc_bg: RgbColor,
    pub cc_bg_alpha: f32,
    pub cc_card_bg: RgbColor,
    pub cc_card_bg_alpha: f32,
}

impl GlassTokens {
    pub(crate) fn glass_alpha(polarity: ThemePolarity) -> f32 {
        soopr_ipc::surface_opacity("glass", polarity == ThemePolarity::Dark, None)
    }

    #[must_use]
    pub fn from_semantic(
        colors: &SemanticColors,
        polarity: ThemePolarity,
        bar_bg_alpha: f32,
    ) -> Self {
        match polarity {
            ThemePolarity::Dark => {
                let bar_bg = if cie_relative_luminance(colors.bg_crust) <= 0.03 {
                    colors.bg_crust
                } else if cie_relative_luminance(colors.bg_mantle) <= 0.03 {
                    colors.bg_mantle
                } else {
                    let base_lch = colors.bg_base.to_oklch();
                    gamut_map_oklch_to_rgb(Oklch::new(
                        0.16,
                        base_lch.chroma.min(0.022),
                        base_lch.hue,
                    ))
                };
                Self {
                    bar_bg,
                    bar_fg: SemanticPalette::CANONICAL_DARK_BAR_FG,
                    bar_bg_alpha,
                    cc_bg: colors.bg_mantle,
                    cc_bg_alpha: Self::glass_alpha(ThemePolarity::Dark),
                    cc_card_bg: RgbColor::new(255, 255, 255),
                    cc_card_bg_alpha: 0.08,
                }
            }
            ThemePolarity::Light => Self {
                bar_bg: SemanticPalette::CANONICAL_LIGHT_BAR_BG,
                bar_fg: SemanticPalette::CANONICAL_LIGHT_BAR_FG,
                bar_bg_alpha,
                cc_bg: colors.bg_mantle,
                cc_bg_alpha: Self::glass_alpha(ThemePolarity::Light),
                cc_card_bg: RgbColor::new(0xff, 0xff, 0xff),
                cc_card_bg_alpha: 0.45,
            },
        }
    }
}

impl Default for GlassTokens {
    fn default() -> Self {
        Self {
            bar_bg: SemanticPalette::CANONICAL_DARK_BAR_SCRIM,
            bar_fg: SemanticPalette::CANONICAL_DARK_BAR_FG,
            bar_bg_alpha: SemanticPalette::DEFAULT_DARK_BAR_BG_ALPHA,
            cc_bg: RgbColor::new(0x18, 0x18, 0x25),
            cc_bg_alpha: Self::glass_alpha(ThemePolarity::Dark),
            cc_card_bg: RgbColor::new(255, 255, 255),
            cc_card_bg_alpha: 0.08,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawSemanticColors {
    #[serde(default)]
    bg_crust: Option<RgbColor>,
    bg_mantle: RgbColor,
    bg_base: RgbColor,
    bg_surface0: RgbColor,
    bg_surface1: RgbColor,
    bg_surface2: RgbColor,
    overlay0: RgbColor,
    overlay1: RgbColor,
    backdrop: RgbColor,
    shadow: RgbColor,
    fg_primary: RgbColor,
    fg_secondary: RgbColor,
    fg_muted: RgbColor,
    accent_primary: RgbColor,
    #[serde(default)]
    on_accent: Option<RgbColor>,
    accent_secondary: RgbColor,
    #[serde(default)]
    on_accent_secondary: Option<RgbColor>,
    border_active: RgbColor,
    border_inactive: RgbColor,
    border_urgent: RgbColor,
    cursor: RgbColor,
    selection_bg: RgbColor,
    selection_fg: RgbColor,
    status_ok: RgbColor,
    status_warn: RgbColor,
    status_error: RgbColor,
    #[serde(default)]
    error_text: Option<RgbColor>,
    status_info: RgbColor,
}

impl From<RawSemanticColors> for SemanticColors {
    fn from(raw: RawSemanticColors) -> Self {
        let bg_crust = raw.bg_crust.unwrap_or(raw.backdrop);
        let on_accent = raw.on_accent.unwrap_or_else(|| {
            if effective_polarity_for_bg(raw.accent_primary) == ThemePolarity::Dark {
                RgbColor::new(0xff, 0xff, 0xff)
            } else {
                bg_crust
            }
        });
        let on_accent_secondary = raw.on_accent_secondary.unwrap_or_else(|| {
            if effective_polarity_for_bg(raw.accent_secondary) == ThemePolarity::Dark {
                RgbColor::new(0xff, 0xff, 0xff)
            } else {
                bg_crust
            }
        });
        let error_text = raw.error_text.unwrap_or(raw.status_error);
        Self {
            bg_crust,
            bg_mantle: raw.bg_mantle,
            bg_base: raw.bg_base,
            bg_surface0: raw.bg_surface0,
            bg_surface1: raw.bg_surface1,
            bg_surface2: raw.bg_surface2,
            overlay0: raw.overlay0,
            overlay1: raw.overlay1,
            backdrop: raw.backdrop,
            shadow: raw.shadow,
            fg_primary: raw.fg_primary,
            fg_secondary: raw.fg_secondary,
            fg_muted: raw.fg_muted,
            accent_primary: raw.accent_primary,
            on_accent,
            accent_secondary: raw.accent_secondary,
            on_accent_secondary,
            border_active: raw.border_active,
            border_inactive: raw.border_inactive,
            border_urgent: raw.border_urgent,
            cursor: raw.cursor,
            selection_bg: raw.selection_bg,
            selection_fg: raw.selection_fg,
            status_ok: raw.status_ok,
            status_warn: raw.status_warn,
            status_error: raw.status_error,
            error_text,
            status_info: raw.status_info,
        }
    }
}

/// Validated perceptual semantic role tokens (`03_THEME_SPEC.md` §2.2 + role-tiered OKLCH extensions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawSemanticColors")]
pub struct SemanticColors {
    pub bg_crust: RgbColor,
    pub bg_mantle: RgbColor,
    pub bg_base: RgbColor,
    pub bg_surface0: RgbColor,
    pub bg_surface1: RgbColor,
    pub bg_surface2: RgbColor,
    pub overlay0: RgbColor,
    pub overlay1: RgbColor,
    pub backdrop: RgbColor,
    pub shadow: RgbColor,
    pub fg_primary: RgbColor,
    pub fg_secondary: RgbColor,
    pub fg_muted: RgbColor,
    pub accent_primary: RgbColor,
    pub on_accent: RgbColor,
    pub accent_secondary: RgbColor,
    pub on_accent_secondary: RgbColor,
    pub border_active: RgbColor,
    pub border_inactive: RgbColor,
    pub border_urgent: RgbColor,
    pub cursor: RgbColor,
    pub selection_bg: RgbColor,
    pub selection_fg: RgbColor,
    pub status_ok: RgbColor,
    pub status_warn: RgbColor,
    pub status_error: RgbColor,
    pub error_text: RgbColor,
    pub status_info: RgbColor,
}

impl SemanticColors {
    /// Core 24 semantic tokens (`03_THEME_SPEC.md` §2.2).
    #[must_use]
    pub const fn named_tokens(&self) -> [(&'static str, RgbColor); 24] {
        [
            ("bg_mantle", self.bg_mantle),
            ("bg_base", self.bg_base),
            ("bg_surface0", self.bg_surface0),
            ("bg_surface1", self.bg_surface1),
            ("bg_surface2", self.bg_surface2),
            ("overlay0", self.overlay0),
            ("overlay1", self.overlay1),
            ("backdrop", self.backdrop),
            ("shadow", self.shadow),
            ("fg_primary", self.fg_primary),
            ("fg_secondary", self.fg_secondary),
            ("fg_muted", self.fg_muted),
            ("accent_primary", self.accent_primary),
            ("accent_secondary", self.accent_secondary),
            ("border_active", self.border_active),
            ("border_inactive", self.border_inactive),
            ("border_urgent", self.border_urgent),
            ("cursor", self.cursor),
            ("selection_bg", self.selection_bg),
            ("selection_fg", self.selection_fg),
            ("status_ok", self.status_ok),
            ("status_warn", self.status_warn),
            ("status_error", self.status_error),
            ("status_info", self.status_info),
        ]
    }

    /// Extended 28 role-tiered tokens including `bg_crust`, `on_accent`, `on_accent_secondary`, and `error_text`.
    #[must_use]
    pub const fn extended_named_tokens(&self) -> [(&'static str, RgbColor); 28] {
        [
            ("bg_crust", self.bg_crust),
            ("bg_mantle", self.bg_mantle),
            ("bg_base", self.bg_base),
            ("bg_surface0", self.bg_surface0),
            ("bg_surface1", self.bg_surface1),
            ("bg_surface2", self.bg_surface2),
            ("overlay0", self.overlay0),
            ("overlay1", self.overlay1),
            ("backdrop", self.backdrop),
            ("shadow", self.shadow),
            ("fg_primary", self.fg_primary),
            ("fg_secondary", self.fg_secondary),
            ("fg_muted", self.fg_muted),
            ("accent_primary", self.accent_primary),
            ("on_accent", self.on_accent),
            ("accent_secondary", self.accent_secondary),
            ("on_accent_secondary", self.on_accent_secondary),
            ("border_active", self.border_active),
            ("border_inactive", self.border_inactive),
            ("border_urgent", self.border_urgent),
            ("cursor", self.cursor),
            ("selection_bg", self.selection_bg),
            ("selection_fg", self.selection_fg),
            ("status_ok", self.status_ok),
            ("status_warn", self.status_warn),
            ("status_error", self.status_error),
            ("error_text", self.error_text),
            ("status_info", self.status_info),
        ]
    }
}

/// 16 terminal ANSI colors (`ansi0..ansi15`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnsiColors {
    pub ansi0: RgbColor,
    pub ansi1: RgbColor,
    pub ansi2: RgbColor,
    pub ansi3: RgbColor,
    pub ansi4: RgbColor,
    pub ansi5: RgbColor,
    pub ansi6: RgbColor,
    pub ansi7: RgbColor,
    pub ansi8: RgbColor,
    pub ansi9: RgbColor,
    pub ansi10: RgbColor,
    pub ansi11: RgbColor,
    pub ansi12: RgbColor,
    pub ansi13: RgbColor,
    pub ansi14: RgbColor,
    pub ansi15: RgbColor,
}

impl AnsiColors {
    #[must_use]
    pub const fn as_array(&self) -> [RgbColor; 16] {
        [
            self.ansi0,
            self.ansi1,
            self.ansi2,
            self.ansi3,
            self.ansi4,
            self.ansi5,
            self.ansi6,
            self.ansi7,
            self.ansi8,
            self.ansi9,
            self.ansi10,
            self.ansi11,
            self.ansi12,
            self.ansi13,
            self.ansi14,
            self.ansi15,
        ]
    }

    #[must_use]
    pub const fn named_tokens(&self) -> [(&'static str, RgbColor); 16] {
        [
            ("ansi0", self.ansi0),
            ("ansi1", self.ansi1),
            ("ansi2", self.ansi2),
            ("ansi3", self.ansi3),
            ("ansi4", self.ansi4),
            ("ansi5", self.ansi5),
            ("ansi6", self.ansi6),
            ("ansi7", self.ansi7),
            ("ansi8", self.ansi8),
            ("ansi9", self.ansi9),
            ("ansi10", self.ansi10),
            ("ansi11", self.ansi11),
            ("ansi12", self.ansi12),
            ("ansi13", self.ansi13),
            ("ansi14", self.ansi14),
            ("ansi15", self.ansi15),
        ]
    }
}

/// Complete perceptual palette containing role-tiered semantic tokens, 16 terminal ANSI colors,
/// GPU border gradients, glassmorphic scrim tokens, bidirectional `bar_bg_alpha`, and GTK sync settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticPalette {
    pub name: String,
    pub polarity: ThemePolarity,
    #[serde(default)]
    pub bar_polarity: BarPolarity,
    #[serde(default)]
    pub preserve_ansi: bool,
    #[serde(default)]
    pub mean_luminance_y: f32,
    #[serde(default)]
    pub top_luminance_y: f32,
    #[serde(default)]
    pub bar_bg_alpha: f32,
    #[serde(default)]
    pub wallpapers: Vec<String>,
    #[serde(default)]
    pub gtk: GtkThemeSettings,
    #[serde(default)]
    pub borders: GpuBorderTokens,
    #[serde(default)]
    pub glass: GlassTokens,
    pub colors: SemanticColors,
    pub ansi: AnsiColors,
}

#[derive(Debug, Deserialize)]
struct RawPresetToml {
    name: String,
    polarity: String,
    #[serde(default = "default_true")]
    preserve_ansi: bool,
    #[serde(default)]
    bar_polarity: BarPolarity,
    #[serde(default)]
    bar_bg_alpha: Option<f32>,
    #[serde(default)]
    wallpapers: Vec<String>,
    #[serde(default)]
    gtk: Option<GtkThemeSettings>,
    #[serde(default)]
    borders: Option<GpuBorderTokens>,
    #[serde(default)]
    glass: Option<GlassTokens>,
    colors: SemanticColors,
    ansi: AnsiColors,
}

#[must_use]
fn hue_distance_deg(a: f32, b: f32) -> f32 {
    let diff = (a - b).rem_euclid(360.0);
    diff.min(360.0 - diff)
}

#[must_use]
fn pull_hue_towards(base_deg: f32, target_deg: f32, factor: f32) -> f32 {
    let shortest = (target_deg - base_deg + 540.0).rem_euclid(360.0) - 180.0;
    (base_deg + shortest * factor).rem_euclid(360.0)
}

#[must_use]
fn clamp_bar_alpha_for_polarity(alpha: f32, bar_polarity: ThemePolarity) -> f32 {
    match bar_polarity {
        ThemePolarity::Dark => alpha.clamp(BAR_BG_ALPHA_MIN, BAR_BG_ALPHA_MAX),
        ThemePolarity::Light => alpha.clamp(BAR_BG_ALPHA_LIGHT_MIN, BAR_BG_ALPHA_LIGHT_MAX),
    }
}

// Bound the decoder before allocation. Sample directly from its native buffer
// so RGBA/16-bit inputs never require a second full-sized RGB conversion.
fn wallpaper_thumbnail(path: &Path) -> Option<RgbImage> {
    if !path.is_file() {
        return None;
    }
    let mut reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    sample_thumbnail(&reader.decode().ok()?)
}

/// Sample the original buffer without allocating another full-sized image.
pub fn sample_thumbnail(image: &image::DynamicImage) -> Option<RgbImage> {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let (sw, sh) = (w.min(64), h.min(64));
    Some(RgbImage::from_fn(sw, sh, |x, y| {
        let [r, g, b, _] = image
            .get_pixel((2 * x + 1) * w / (2 * sw), (2 * y + 1) * h / (2 * sh))
            .0;
        Rgb([r, g, b])
    }))
}

fn hsl_rgb(hue: f32, saturation: f32, lightness: f32) -> RgbColor {
    let rgb: Srgb<u8> = Srgb::from_color(Hsl::new(hue, saturation, lightness)).into_format();
    RgbColor::new(rgb.red, rgb.green, rgb.blue)
}

#[derive(Clone, Copy, Default)]
struct HueBin {
    count: u32,
    offset: f32,
    saturation: f32,
}

impl SemanticPalette {
    /// Reserved wallpaper preset names take precedence over custom TOML files.
    #[must_use]
    pub fn adaptive_policy(name: &str) -> Option<PolarityPolicy> {
        let name = name.trim();
        match name.strip_suffix(".toml").unwrap_or(name) {
            "dark" | "adaptive" | "rose-pine" | "default" | "soopr-default-dark" => {
                Some(PolarityPolicy::Dark)
            }
            "light" | "soopr-light" | "soopr-default-light" => Some(PolarityPolicy::Light),
            _ => None,
        }
    }

    /// Missing, corrupt and oversized files all use the same neutral slate.
    #[must_use]
    pub fn adaptive(wallpaper: Option<&Path>, mode: PolarityPolicy) -> Self {
        let sample = wallpaper.and_then(wallpaper_thumbnail);
        let source = wallpaper.filter(|_| sample.is_some());
        let thumb = sample.unwrap_or_else(|| RgbImage::from_pixel(1, 1, Rgb([42, 42, 42])));
        let mut pal = Self::adaptive_sample(&thumb, mode);
        if let Some(path) = source {
            pal.wallpapers.push(path.to_string_lossy().into_owned());
        }
        pal
    }

    /// Use the same hue bins and contrast gates for sampled presentation frames.
    #[must_use]
    pub fn adaptive_sample(thumb: &RgbImage, mode: PolarityPolicy) -> Self {
        let n = (thumb.width() * thumb.height()).max(1) as f32;
        let mut mean = 0.;
        let (mut red, mut green, mut blue) = (0., 0., 0.);
        // Group nearby hues around 15-degree centers, including both sides of red.
        let mut bins = [HueBin::default(); 24];
        for &Rgb([r, g, b]) in thumb.pixels() {
            mean += cie_relative_luminance(RgbColor::new(r, g, b));
            red += f32::from(r);
            green += f32::from(g);
            blue += f32::from(b);
            // HSL saturation alone overstates near-white and near-black colors.
            // Keep coherent pastel and shadow hues but attenuate their chroma.
            let spread = r.max(g).max(b) - r.min(g).min(b);
            if spread < 18 {
                continue;
            }
            let hsl = Hsl::from_color(Srgb::new(r, g, b).into_format::<f32>());
            if hsl.saturation < 0.16 {
                continue;
            }
            let hue = hsl.hue.into_positive_degrees();
            let center = (hue / 15.).round();
            if let Some(bin) = bins.get_mut(center as usize % 24) {
                bin.count += 1;
                bin.offset += hue - center * 15.;
                bin.saturation += hsl.saturation.min(f32::from(spread) / 100.);
            }
        }
        mean /= n;
        let polarity = match mode {
            PolarityPolicy::Dark => ThemePolarity::Dark,
            PolarityPolicy::Light => ThemePolarity::Light,
            PolarityPolicy::Auto if mean >= 0.28 => ThemePolarity::Light,
            PolarityPolicy::Auto => ThemePolarity::Dark,
        };
        let dominant = bins
            .iter()
            .enumerate()
            .max_by_key(|(_, bin)| bin.count)
            .filter(|(_, bin)| bin.count as f32 >= n * 0.025);
        let (hue, saturation) = if let Some((index, bin)) = dominant {
            let count = bin.count as f32;
            (
                index as f32 * 15. + bin.offset / count,
                (bin.saturation / count).clamp(0.23, 0.61),
            )
        } else {
            // Very small channel differences are often compression noise.
            let warmth = (red - blue) / n;
            if warmth > 3. {
                (34., 0.26)
            } else if warmth < -3. {
                (207., 0.22)
            } else if (green - red.max(blue)) / n > 3. {
                (150., 0.16)
            } else {
                (210., 0.13)
            }
        };
        let dark = polarity == ThemePolarity::Dark;
        let mut accent = hsl_rgb(hue, saturation, if dark { 0.70 } else { 0.35 });
        let seed = WeightedOklchCluster {
            color: accent.to_oklch(),
            frequency: 1.,
        };
        let mut pal = Self::derive_tinted(
            if dark { "dark" } else { "light" },
            &[seed],
            polarity,
            mean,
            Some(hue),
        );
        let c = &mut pal.colors;
        // Preserve hue and saturation while increasing contrast in either polarity.
        let ink = if dark {
            RgbColor::new(10, 12, 14)
        } else {
            RgbColor::new(255, 255, 255)
        };
        for step in 0..=24 {
            let l = if dark {
                0.70 + step as f32 * 0.01
            } else {
                0.35 - step as f32 * 0.01
            };
            accent = hsl_rgb(hue, saturation, l);
            if ContrastTier::UiText.is_satisfied(accent, c.bg_surface0, polarity)
                && ContrastTier::UiText.is_satisfied(ink, accent, effective_polarity_for_bg(accent))
            {
                break;
            }
        }
        if dominant.is_none() {
            c.accent_secondary = hsl_rgb(hue, saturation * 0.7, if dark { 0.79 } else { 0.27 });
            c.on_accent_secondary = ink;
        }
        c.accent_primary = accent;
        c.on_accent = ink;
        c.border_active = accent;
        c.cursor = accent;
        c.border_inactive = hsl_rgb(hue, 0.09, if dark { 0.34 } else { 0.70 });
        pal.borders = GpuBorderTokens::from_semantic(c, polarity);
        pal.glass.cc_bg = c.bg_mantle;
        pal.glass.bar_bg = c.bg_crust;
        pal.set_surface_style("glass", None);
        let top = crate::sample_top_strip_luminance(thumb);
        pal.set_bar_polarity(BarPolarity::Theme, Some(top));
        pal
    }

    pub const SEMANTIC_TOKEN_COUNT: usize = 24;
    pub const ANSI_COLOR_COUNT: usize = 16;
    pub const DEFAULT_DARK_BAR_BG_ALPHA: f32 = 0.24;
    pub const DEFAULT_LIGHT_BAR_BG_ALPHA: f32 = 0.82;

    pub const CANONICAL_DARK_BAR_SCRIM: RgbColor = RgbColor::new(0x11, 0x11, 0x1b);
    pub const CANONICAL_DARK_BAR_FG: RgbColor = RgbColor::new(0xf5, 0xf6, 0xfa);
    pub const CANONICAL_LIGHT_BAR_BG: RgbColor = RgbColor::new(0xf7, 0xf8, 0xfc);
    pub const CANONICAL_LIGHT_BAR_FG: RgbColor = RgbColor::new(0x4c, 0x4f, 0x69);

    /// Default top-bar alpha for static TOML presets without a sampled wallpaper image
    /// (`0.24` Dark, `0.82` Light on `#f7f8fc` guaranteeing `|Lc| >= 60` even over `Y = 0.02`).
    #[must_use]
    pub const fn default_bar_bg_alpha_for_polarity(polarity: ThemePolarity) -> f32 {
        match polarity {
            ThemePolarity::Dark => Self::DEFAULT_DARK_BAR_BG_ALPHA,
            ThemePolarity::Light => Self::DEFAULT_LIGHT_BAR_BG_ALPHA,
        }
    }

    /// Resolves the effective top-bar polarity under [`Self::bar_polarity`].
    #[must_use]
    pub const fn effective_bar_polarity(&self) -> ThemePolarity {
        self.bar_polarity.resolve(self.polarity)
    }

    /// Hue-harmonized dark scrim color (`Y <= 0.03`) used when top-bar polarity is Dark.
    #[must_use]
    pub fn dark_bar_scrim_rgb(&self) -> RgbColor {
        if self.polarity == ThemePolarity::Dark {
            if cie_relative_luminance(self.glass.bar_bg) <= 0.03 {
                return self.glass.bar_bg;
            }
            if cie_relative_luminance(self.colors.bg_crust) <= 0.03 {
                return self.colors.bg_crust;
            }
            if cie_relative_luminance(self.colors.bg_mantle) <= 0.03 {
                return self.colors.bg_mantle;
            }
        }
        Self::CANONICAL_DARK_BAR_SCRIM
    }

    /// Crisp high-contrast light foreground (`#f5f6fa`) paired with [`Self::dark_bar_scrim_rgb`].
    #[must_use]
    pub const fn crisp_bar_fg_rgb(&self) -> RgbColor {
        Self::CANONICAL_DARK_BAR_FG
    }

    /// Effective top-bar background color honoring `bar_polarity = "theme" | "dark"`.
    #[must_use]
    pub fn effective_bar_bg_rgb(&self) -> RgbColor {
        match self.effective_bar_polarity() {
            ThemePolarity::Dark if self.polarity == ThemePolarity::Light => {
                Self::CANONICAL_DARK_BAR_SCRIM
            }
            ThemePolarity::Dark => self.dark_bar_scrim_rgb(),
            ThemePolarity::Light => self.glass.bar_bg,
        }
    }

    /// Effective top-bar foreground color honoring `bar_polarity = "theme" | "dark"`.
    #[must_use]
    pub fn effective_bar_fg_rgb(&self) -> RgbColor {
        match self.effective_bar_polarity() {
            ThemePolarity::Dark if self.polarity == ThemePolarity::Light => {
                Self::CANONICAL_DARK_BAR_FG
            }
            ThemePolarity::Dark => self.glass.bar_fg,
            ThemePolarity::Light => self.glass.bar_fg,
        }
    }

    /// The attached shell uses one straight sRGB tint. Resolve CSS precision
    /// here so native surfaces receive exactly the same alpha over IPC.
    #[must_use]
    pub fn bar_surface(&self) -> (RgbColor, f64) {
        let alpha = self.glass.cc_bg_alpha;
        let alpha = if alpha.is_finite() && alpha > 0. {
            alpha.min(1.)
        } else {
            GlassTokens::glass_alpha(self.polarity)
        };
        (
            self.effective_bar_bg_rgb(),
            (f64::from(alpha) * 10_000.).round() / 10_000.,
        )
    }

    /// Resolve surface opacity by style and theme polarity after loading a palette.
    /// Wallpaper contrast estimates never override the user's surface choice.
    pub fn set_surface_style(&mut self, style: &str, opacity: Option<f32>) {
        let light = self.polarity == ThemePolarity::Light;
        self.glass.cc_bg_alpha = soopr_ipc::surface_opacity(style, !light, opacity);
        if self.effective_bar_polarity() == self.polarity {
            self.glass.cc_bg = self.effective_bar_bg_rgb();
        }
        self.glass.cc_card_bg = RgbColor::new(255, 255, 255);
        self.glass.cc_card_bg_alpha = if light { 0.45 } else { 0.08 };
    }

    /// Updates `bar_polarity` and recalculates `bar_bg_alpha` (either from `sampled_top_y` or static default).
    pub fn set_bar_polarity(&mut self, bar_polarity: BarPolarity, sampled_top_y: Option<f32>) {
        self.bar_polarity = bar_polarity;
        let eff_pol = self.effective_bar_polarity();
        let eff_bg = self.effective_bar_bg_rgb();
        if let Some(top_y) = sampled_top_y {
            self.top_luminance_y = top_y;
            self.bar_bg_alpha = compute_bar_bg_alpha(top_y, eff_pol, eff_bg);
        } else if bar_polarity == BarPolarity::Theme
            && self.glass.bar_bg_alpha.is_finite()
            && self.glass.bar_bg_alpha > 0.0
        {
            self.bar_bg_alpha = clamp_bar_alpha_for_polarity(self.glass.bar_bg_alpha, eff_pol);
        } else {
            self.bar_bg_alpha = Self::default_bar_bg_alpha_for_polarity(eff_pol);
        }
    }

    /// Official presets in cycle order.
    #[must_use]
    pub const fn curated_cycle_preset_names() -> &'static [&'static str] {
        &["dark", "light", "catppuccin-mocha", "catppuccin-latte"]
    }

    #[must_use]
    pub const fn builtin_preset_names() -> &'static [&'static str] {
        Self::curated_cycle_preset_names()
    }

    /// Derives all role-tiered semantic tokens + 16 harmonized ANSI colors in `palette::Oklch`
    /// from frequency-sorted Oklab clusters, then enforces the Role-Tiered Dual Contrast Gate.
    #[must_use]
    pub fn derive_from_clusters(
        name: &str,
        clusters: &[WeightedOklchCluster],
        polarity: ThemePolarity,
        mean_luminance_y: f32,
    ) -> Self {
        Self::derive_tinted(name, clusters, polarity, mean_luminance_y, None)
    }

    fn derive_tinted(
        name: &str,
        clusters: &[WeightedOklchCluster],
        polarity: ThemePolarity,
        mean_luminance_y: f32,
        tint_hue: Option<f32>,
    ) -> Self {
        let is_monochrome = clusters.is_empty() || clusters.iter().all(|c| c.color.chroma < 0.015);

        let base_cluster = clusters
            .iter()
            .find(|c| c.color.chroma >= 0.025)
            .or_else(|| clusters.first());

        let h_base = base_cluster.map_or(250.0, |c| c.color.hue.into_positive_degrees());
        let c_base_raw = if is_monochrome {
            0.0
        } else {
            base_cluster.map_or(0.0, |c| c.color.chroma)
        };

        let acc1_cluster = clusters.iter().max_by(|a, b| {
            let score_a = a.color.chroma * a.frequency.max(1e-4).powf(0.35);
            let score_b = b.color.chroma * b.frequency.max(1e-4).powf(0.35);
            score_a.total_cmp(&score_b)
        });

        let h_acc1 = acc1_cluster.map_or(h_base, |c| c.color.hue.into_positive_degrees());
        let c_acc1 = if is_monochrome {
            0.0
        } else {
            acc1_cluster
                .map_or(0.11, |c| c.color.chroma)
                .clamp(0.08, 0.18)
        };

        let acc2_cluster = if is_monochrome {
            None
        } else {
            clusters
                .iter()
                .filter(|c| {
                    c.color.chroma >= 0.015
                        && hue_distance_deg(c.color.hue.into_positive_degrees(), h_acc1) >= 25.0
                })
                .max_by(|a, b| {
                    let score_a = a.color.chroma * a.frequency.max(1e-4).powf(0.35);
                    let score_b = b.color.chroma * b.frequency.max(1e-4).powf(0.35);
                    score_a.total_cmp(&score_b)
                })
        };

        let h_acc2 = acc2_cluster.map_or_else(
            || (h_acc1 + 35.0).rem_euclid(360.0),
            |c| c.color.hue.into_positive_degrees(),
        );
        let c_acc2 = if is_monochrome {
            0.0
        } else {
            acc2_cluster
                .map_or(c_acc1 * 0.9, |c| c.color.chroma)
                .clamp(0.07, 0.17)
        };

        let hue_base = OklabHue::from_degrees(h_base);
        let hue_acc1 = OklabHue::from_degrees(h_acc1);
        let hue_acc2 = OklabHue::from_degrees(h_acc2);

        let (
            bg_crust,
            bg_mantle,
            bg_base,
            bg_surface0,
            bg_surface1,
            bg_surface2,
            overlay0,
            overlay1,
            backdrop,
            shadow,
            fg_seed_l,
            fg_sec_l,
            fg_muted_l,
            acc_seed_l,
            ansi_norm_l,
            ansi_bright_l,
        ) = match polarity {
            ThemePolarity::Dark => {
                let c_surf = c_base_raw.min(0.022);
                (
                    gamut_map_oklch_to_rgb(Oklch::new(0.11, c_surf * 0.8, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.14, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.17, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.22, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.27, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.33, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.42, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.51, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.12, c_surf * 0.8, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.08, c_surf * 0.5, hue_base)),
                    0.88_f32,
                    0.70_f32,
                    0.57_f32,
                    0.76_f32,
                    0.75_f32,
                    0.81_f32,
                )
            }
            ThemePolarity::Light => {
                let c_surf = c_base_raw.min(0.018);
                (
                    gamut_map_oklch_to_rgb(Oklch::new(0.91, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.93, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.96, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.90, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.85, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.79, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.68, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.58, c_surf, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.92, c_surf * 0.8, hue_base)),
                    gamut_map_oklch_to_rgb(Oklch::new(0.55, c_surf * 0.6, hue_base)),
                    0.28_f32,
                    0.44_f32,
                    0.56_f32,
                    0.41_f32,
                    0.41_f32,
                    0.36_f32,
                )
            }
        };

        // Keep the panel tint subtle even for a fully saturated source.
        let (bg_crust, bg_mantle, bg_base, bg_surface0, bg_surface1, bg_surface2) =
            if let Some(hue) = tint_hue {
                let tint = |lightness| hsl_rgb(hue, 0.08, lightness);
                if polarity == ThemePolarity::Dark {
                    (
                        tint(0.045),
                        tint(0.065),
                        tint(0.09),
                        tint(0.13),
                        tint(0.17),
                        tint(0.22),
                    )
                } else {
                    (
                        tint(0.97),
                        tint(0.94),
                        tint(0.96),
                        tint(0.90),
                        tint(0.86),
                        tint(0.80),
                    )
                }
            } else {
                (
                    bg_crust,
                    bg_mantle,
                    bg_base,
                    bg_surface0,
                    bg_surface1,
                    bg_surface2,
                )
            };

        let c_fg = if is_monochrome {
            0.0
        } else {
            c_base_raw.min(0.018)
        };

        // Role-tiered OKLCH token derivation:
        let fg_primary = solve_dual_contrast(
            Oklch::new(fg_seed_l, c_fg, hue_base),
            polarity,
            bg_base,
            Some(bg_surface0),
            ContrastGate::BODY_TEXT,
        );
        let fg_secondary = solve_contrast_tier(
            Oklch::new(fg_sec_l, c_fg, hue_base),
            polarity,
            bg_base,
            Some(bg_surface0),
            ContrastTier::SubFluent,
        );
        let fg_muted = solve_contrast_tier(
            Oklch::new(fg_muted_l, c_fg, hue_base),
            polarity,
            bg_base,
            None,
            ContrastTier::SpotMuted,
        );

        let accent_primary = solve_contrast_tier(
            Oklch::new(acc_seed_l, c_acc1, hue_acc1),
            polarity,
            bg_base,
            Some(bg_surface0),
            ContrastTier::UiText,
        );
        let accent_secondary = solve_contrast_tier(
            Oklch::new(acc_seed_l, c_acc2, hue_acc2),
            polarity,
            bg_base,
            Some(bg_surface0),
            ContrastTier::UiText,
        );

        let on_accent_seed = if effective_polarity_for_bg(accent_primary) == ThemePolarity::Dark {
            RgbColor::new(0xff, 0xff, 0xff)
        } else {
            bg_crust
        };
        let on_accent = solve_contrast_tier_rgb(
            on_accent_seed,
            effective_polarity_for_bg(accent_primary),
            accent_primary,
            ContrastTier::UiText,
        );

        let on_acc2_seed = if effective_polarity_for_bg(accent_secondary) == ThemePolarity::Dark {
            RgbColor::new(0xff, 0xff, 0xff)
        } else {
            bg_crust
        };
        let on_accent_secondary = solve_contrast_tier_rgb(
            on_acc2_seed,
            effective_polarity_for_bg(accent_secondary),
            accent_secondary,
            ContrastTier::UiText,
        );

        let border_active = solve_contrast_tier(
            accent_primary.to_oklch(),
            polarity,
            bg_base,
            None,
            ContrastTier::Graphical,
        );
        let border_inactive = bg_surface2;

        // Harmonize standard terminal hues 12% towards h_acc1 (`03_THEME_SPEC.md` §2.2 Stage 5).
        let pull = if is_monochrome { 0.0 } else { 0.12 };
        let h_red = OklabHue::from_degrees(pull_hue_towards(28.0, h_acc1, pull));
        let h_green = OklabHue::from_degrees(pull_hue_towards(145.0, h_acc1, pull));
        let h_yellow = OklabHue::from_degrees(pull_hue_towards(85.0, h_acc1, pull));
        let h_blue = OklabHue::from_degrees(pull_hue_towards(255.0, h_acc1, pull));
        let h_magenta = OklabHue::from_degrees(pull_hue_towards(320.0, h_acc1, pull));
        let h_cyan = OklabHue::from_degrees(pull_hue_towards(195.0, h_acc1, pull));

        let c_ansi = if is_monochrome { 0.09 } else { 0.13 };
        let c_ansi_bright = if is_monochrome { 0.11 } else { 0.15 };

        let solve_ansi = |l: f32, c: f32, h: OklabHue| {
            solve_contrast_tier(
                Oklch::new(l, c, h),
                polarity,
                bg_base,
                Some(bg_surface0),
                ContrastTier::UiText,
            )
        };

        let ansi1 = solve_ansi(ansi_norm_l, c_ansi, h_red);
        let ansi2 = solve_ansi(ansi_norm_l, c_ansi, h_green);
        let ansi3 = solve_ansi(ansi_norm_l, c_ansi, h_yellow);
        let ansi4 = solve_ansi(ansi_norm_l, c_ansi, h_blue);
        let ansi5 = solve_ansi(ansi_norm_l, c_ansi, h_magenta);
        let ansi6 = solve_ansi(ansi_norm_l, c_ansi, h_cyan);
        let ansi7 = solve_ansi(fg_sec_l, c_fg, hue_base);
        let ansi8 = solve_ansi(fg_muted_l, c_fg, hue_base);
        let ansi9 = solve_ansi(ansi_bright_l, c_ansi_bright, h_red);
        let ansi10 = solve_ansi(ansi_bright_l, c_ansi_bright, h_green);
        let ansi11 = solve_ansi(ansi_bright_l, c_ansi_bright, h_yellow);
        let ansi12 = solve_ansi(ansi_bright_l, c_ansi_bright, h_blue);
        let ansi13 = solve_ansi(ansi_bright_l, c_ansi_bright, h_magenta);
        let ansi14 = solve_ansi(ansi_bright_l, c_ansi_bright, h_cyan);
        let ansi15 = fg_primary;

        let ansi0 = match polarity {
            ThemePolarity::Dark => bg_surface0,
            ThemePolarity::Light => fg_primary,
        };

        let border_urgent = ansi1;
        let error_text = solve_contrast_tier_rgb(ansi1, polarity, bg_base, ContrastTier::UiText);
        let cursor = accent_primary;
        let selection_bg = match polarity {
            ThemePolarity::Dark => bg_surface2,
            ThemePolarity::Light => bg_surface0,
        };
        let selection_fg = solve_contrast_tier_rgb(
            fg_primary,
            effective_polarity_for_bg(selection_bg),
            selection_bg,
            ContrastTier::UiText,
        );

        let default_bar_alpha = Self::default_bar_bg_alpha_for_polarity(polarity);
        let colors = SemanticColors {
            bg_crust,
            bg_mantle,
            bg_base,
            bg_surface0,
            bg_surface1,
            bg_surface2,
            overlay0,
            overlay1,
            backdrop,
            shadow,
            fg_primary,
            fg_secondary,
            fg_muted,
            accent_primary,
            on_accent,
            accent_secondary,
            on_accent_secondary,
            border_active,
            border_inactive,
            border_urgent,
            cursor,
            selection_bg,
            selection_fg,
            status_ok: ansi2,
            status_warn: ansi3,
            status_error: ansi1,
            error_text,
            status_info: ansi6,
        };
        let borders = GpuBorderTokens::from_semantic(&colors, polarity);
        let glass = GlassTokens::from_semantic(&colors, polarity, default_bar_alpha);

        Self {
            name: name.to_owned(),
            polarity,
            bar_polarity: BarPolarity::Theme,
            preserve_ansi: false,
            mean_luminance_y,
            top_luminance_y: mean_luminance_y,
            bar_bg_alpha: default_bar_alpha,
            wallpapers: Vec::new(),
            gtk: GtkThemeSettings::for_polarity(polarity),
            borders,
            glass,
            colors,
            ansi: AnsiColors {
                ansi0,
                ansi1,
                ansi2,
                ansi3,
                ansi4,
                ansi5,
                ansi6,
                ansi7,
                ansi8,
                ansi9,
                ansi10,
                ansi11,
                ansi12,
                ansi13,
                ansi14,
                ansi15,
            },
        }
    }

    /// Validates and repairs all foreground/accent/role tokens against the Role-Tiered Dual Contrast Gate.
    ///
    /// When `self.preserve_ansi` is `true` (default for static curated TOML presets), the 16 canonical
    /// terminal ANSI colors remain untouched.
    pub fn enforce_contrast_gates(&mut self) {
        let bg_base = self.colors.bg_base;
        let pol = self.polarity;
        let eff_bar_pol = self.effective_bar_polarity();

        if !self.bar_bg_alpha.is_finite() || self.bar_bg_alpha <= 0.0 {
            self.bar_bg_alpha = Self::default_bar_bg_alpha_for_polarity(eff_bar_pol);
        } else {
            self.bar_bg_alpha = clamp_bar_alpha_for_polarity(self.bar_bg_alpha, eff_bar_pol);
        }

        if !self.borders.inactive_alpha.is_finite() {
            self.borders.inactive_alpha = match pol {
                ThemePolarity::Dark => 0.70,
                ThemePolarity::Light => 0.65,
            };
        } else {
            self.borders.inactive_alpha = self.borders.inactive_alpha.clamp(0.0, 1.0);
        }

        self.colors.fg_primary =
            solve_contrast_tier_rgb(self.colors.fg_primary, pol, bg_base, ContrastTier::BodyText);
        self.colors.fg_secondary = solve_contrast_tier_rgb(
            self.colors.fg_secondary,
            pol,
            bg_base,
            ContrastTier::SubFluent,
        );
        self.colors.fg_muted =
            solve_contrast_tier_rgb(self.colors.fg_muted, pol, bg_base, ContrastTier::SpotMuted);

        self.colors.accent_primary = solve_contrast_tier_rgb(
            self.colors.accent_primary,
            pol,
            bg_base,
            ContrastTier::Graphical,
        );
        self.colors.accent_secondary = solve_contrast_tier_rgb(
            self.colors.accent_secondary,
            pol,
            bg_base,
            ContrastTier::Graphical,
        );

        let acc1_pol = effective_polarity_for_bg(self.colors.accent_primary);
        self.colors.on_accent = solve_contrast_tier_rgb(
            self.colors.on_accent,
            acc1_pol,
            self.colors.accent_primary,
            ContrastTier::UiText,
        );

        let acc2_pol = effective_polarity_for_bg(self.colors.accent_secondary);
        self.colors.on_accent_secondary = solve_contrast_tier_rgb(
            self.colors.on_accent_secondary,
            acc2_pol,
            self.colors.accent_secondary,
            ContrastTier::UiText,
        );

        let sel_pol = effective_polarity_for_bg(self.colors.selection_bg);
        self.colors.selection_fg = solve_contrast_tier_rgb(
            self.colors.selection_fg,
            sel_pol,
            self.colors.selection_bg,
            ContrastTier::UiText,
        );

        self.colors.border_active = solve_contrast_tier_rgb(
            self.colors.border_active,
            pol,
            bg_base,
            ContrastTier::Graphical,
        );
        self.colors.border_urgent = solve_contrast_tier_rgb(
            self.colors.border_urgent,
            pol,
            bg_base,
            ContrastTier::Graphical,
        );

        self.colors.status_ok =
            solve_contrast_tier_rgb(self.colors.status_ok, pol, bg_base, ContrastTier::Graphical);
        self.colors.status_warn = solve_contrast_tier_rgb(
            self.colors.status_warn,
            pol,
            bg_base,
            ContrastTier::Graphical,
        );
        self.colors.status_error = solve_contrast_tier_rgb(
            self.colors.status_error,
            pol,
            bg_base,
            ContrastTier::Graphical,
        );
        self.colors.error_text =
            solve_contrast_tier_rgb(self.colors.error_text, pol, bg_base, ContrastTier::UiText);
        self.colors.status_info = solve_contrast_tier_rgb(
            self.colors.status_info,
            pol,
            bg_base,
            ContrastTier::Graphical,
        );

        if !self.preserve_ansi {
            let bg_s0 = Some(self.colors.bg_surface0);
            let fix_ansi = |c: RgbColor| {
                solve_contrast_tier(c.to_oklch(), pol, bg_base, bg_s0, ContrastTier::UiText)
            };
            self.ansi.ansi1 = fix_ansi(self.ansi.ansi1);
            self.ansi.ansi2 = fix_ansi(self.ansi.ansi2);
            self.ansi.ansi3 = fix_ansi(self.ansi.ansi3);
            self.ansi.ansi4 = fix_ansi(self.ansi.ansi4);
            self.ansi.ansi5 = fix_ansi(self.ansi.ansi5);
            self.ansi.ansi6 = fix_ansi(self.ansi.ansi6);
            self.ansi.ansi7 = fix_ansi(self.ansi.ansi7);
            self.ansi.ansi8 = fix_ansi(self.ansi.ansi8);
            self.ansi.ansi9 = fix_ansi(self.ansi.ansi9);
            self.ansi.ansi10 = fix_ansi(self.ansi.ansi10);
            self.ansi.ansi11 = fix_ansi(self.ansi.ansi11);
            self.ansi.ansi12 = fix_ansi(self.ansi.ansi12);
            self.ansi.ansi13 = fix_ansi(self.ansi.ansi13);
            self.ansi.ansi14 = fix_ansi(self.ansi.ansi14);
            self.ansi.ansi15 = fix_ansi(self.ansi.ansi15);
        }
    }

    /// Builds the `[f32; 4]` GPU shader uniforms pushed to `sooprwm` over `$SOOPR_SOCKET`.
    #[must_use]
    pub fn to_gpu_uniforms(&self) -> ThemeGpuUniforms {
        let is_dark = self.polarity == ThemePolarity::Dark;
        let shadow_alpha = if is_dark { 0.45 } else { 0.28 };
        let inactive_alpha = if self.borders.inactive_alpha.is_finite() {
            self.borders.inactive_alpha.clamp(0.0, 1.0)
        } else if is_dark {
            0.70
        } else {
            0.65
        };
        let (bar_bg, bar_alpha) = self.bar_surface();
        ThemeGpuUniforms {
            bar_alpha: Some(bar_alpha),
            theme_name: self.name.clone(),
            bar_colors: Some(
                [bar_bg, self.effective_bar_fg_rgb()].map(|rgb| [rgb.r, rgb.g, rgb.b]),
            ),
            is_dark,
            active_border_start_srgb: self.borders.active_start.to_srgb_f32_rgba(1.0),
            active_border_end_srgb: self.borders.active_end.to_srgb_f32_rgba(1.0),
            inactive_border_srgb: self.borders.inactive_start.to_srgb_f32_rgba(inactive_alpha),
            urgent_border_srgb: self.colors.border_urgent.to_srgb_f32_rgba(1.0),
            shadow_color_srgb: self.colors.shadow.to_srgb_f32_rgba(shadow_alpha),
            backdrop_srgb: self.colors.backdrop.to_srgb_f32_rgba(1.0),
        }
    }

    /// Parses a curated preset TOML file (`~/.config/soopr/themes/*.toml` or embedded preset)
    /// and validates its role-tiered contrast gates.
    pub fn from_toml_str(toml_text: &str) -> Result<Self, ThemeError> {
        let raw: RawPresetToml =
            toml::from_str(toml_text).map_err(|e| ThemeError::PresetParse(e.to_string()))?;
        let polarity = match raw.polarity.trim().to_ascii_lowercase().as_str() {
            "dark" => ThemePolarity::Dark,
            "light" => ThemePolarity::Light,
            other => return Err(ThemeError::InvalidPolarityPolicy(other.to_owned())),
        };
        let default_mean_y = if polarity == ThemePolarity::Dark {
            0.02
        } else {
            0.88
        };
        let eff_bar_pol = raw.bar_polarity.resolve(polarity);
        let raw_alpha = raw
            .bar_bg_alpha
            .or_else(|| raw.glass.map(|g| g.bar_bg_alpha))
            .filter(|v| v.is_finite() && *v > 0.0);
        let bar_bg_alpha = raw_alpha.map_or_else(
            || Self::default_bar_bg_alpha_for_polarity(eff_bar_pol),
            |v| clamp_bar_alpha_for_polarity(v, eff_bar_pol),
        );

        let borders = raw
            .borders
            .unwrap_or_else(|| GpuBorderTokens::from_semantic(&raw.colors, polarity));
        let glass = raw
            .glass
            .unwrap_or_else(|| GlassTokens::from_semantic(&raw.colors, polarity, bar_bg_alpha));

        let mut palette = Self {
            name: raw.name,
            polarity,
            bar_polarity: raw.bar_polarity,
            preserve_ansi: raw.preserve_ansi,
            mean_luminance_y: default_mean_y,
            top_luminance_y: default_mean_y,
            bar_bg_alpha,
            wallpapers: raw.wallpapers,
            gtk: raw
                .gtk
                .unwrap_or_else(|| GtkThemeSettings::for_polarity(polarity)),
            borders,
            glass,
            colors: raw.colors,
            ansi: raw.ansi,
        };
        palette.enforce_contrast_gates();
        Ok(palette)
    }

    /// Loads a preset by name from custom directories (`~/.config/soopr/themes`, `/usr/share/soopr/themes`)
    /// with fallback to embedded curated presets.
    pub fn load_preset(
        preset_name: &str,
        search_dirs: &[PathBuf],
        polarity_override: PolarityPolicy,
    ) -> Result<Self, ThemeError> {
        let normalized = preset_name
            .trim()
            .strip_suffix(".toml")
            .unwrap_or(preset_name.trim());

        if let Some(policy) = Self::adaptive_policy(normalized) {
            return Ok(Self::adaptive(None, policy));
        }
        let polarity_override = match normalized {
            "catppuccin-mocha" | "catppuccin-latte" => PolarityPolicy::Auto,
            _ => polarity_override,
        };

        for dir in search_dirs {
            let candidate = dir.join(format!("{normalized}.toml"));
            if candidate.is_file() {
                let text = fs::read_to_string(&candidate)
                    .map_err(|e| ThemeError::Io(format!("{}: {e}", candidate.display())))?;
                let pal = Self::from_toml_str(&text)?;
                return Ok(Self::apply_polarity_override(pal, polarity_override));
            }
        }

        for &(name, toml_src) in BUILTIN_PRESETS {
            if name.eq_ignore_ascii_case(normalized) {
                let pal = Self::from_toml_str(toml_src)?;
                return Ok(Self::apply_polarity_override(pal, polarity_override));
            }
        }

        Err(ThemeError::UnknownPreset(preset_name.to_owned()))
    }

    #[must_use]
    fn apply_polarity_override(mut pal: Self, polarity_override: PolarityPolicy) -> Self {
        if polarity_override == PolarityPolicy::Light && pal.polarity == ThemePolarity::Dark {
            let clusters = [
                WeightedOklchCluster {
                    color: pal.colors.accent_primary.to_oklch(),
                    frequency: 0.6,
                },
                WeightedOklchCluster {
                    color: pal.colors.accent_secondary.to_oklch(),
                    frequency: 0.4,
                },
            ];
            Self::derive_from_clusters(
                &format!("{}-light", pal.name),
                &clusters,
                ThemePolarity::Light,
                0.85,
            )
        } else if polarity_override == PolarityPolicy::Dark && pal.polarity == ThemePolarity::Light
        {
            let clusters = [
                WeightedOklchCluster {
                    color: pal.colors.accent_primary.to_oklch(),
                    frequency: 0.6,
                },
                WeightedOklchCluster {
                    color: pal.colors.accent_secondary.to_oklch(),
                    frequency: 0.4,
                },
            ];
            Self::derive_from_clusters(
                &format!("{}-dark", pal.name),
                &clusters,
                ThemePolarity::Dark,
                0.05,
            )
        } else {
            // Older presets carry their own panel alpha. Start with the same
            // style as extracted palettes until configuration is applied.
            pal.set_surface_style("glass", None);
            pal
        }
    }
}
