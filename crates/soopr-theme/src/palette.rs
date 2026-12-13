use std::{fs, path::PathBuf};

use palette::{OklabHue, Oklch};
use serde::{Deserialize, Serialize};
use soopr_ipc::ThemeGpuUniforms;

use crate::{
    ThemeError, ThemePolarity,
    contrast::{
        ContrastGate, PolarityPolicy, RgbColor, gamut_map_oklch_to_rgb, solve_dual_contrast,
    },
    extract::WeightedOklchCluster,
};

const BUILTIN_CATPPUCCIN_MOCHA: &str = include_str!("../../../assets/themes/catppuccin-mocha.toml");
const BUILTIN_TOKYO_NIGHT: &str = include_str!("../../../assets/themes/tokyo-night.toml");
const BUILTIN_ROSE_PINE: &str = include_str!("../../../assets/themes/rose-pine.toml");
const BUILTIN_GRUVBOX_MATERIAL: &str = include_str!("../../../assets/themes/gruvbox-material.toml");
const BUILTIN_CATPPUCCIN_LATTE: &str = include_str!("../../../assets/themes/catppuccin-latte.toml");

const BUILTIN_PRESETS: &[(&str, &str)] = &[
    ("catppuccin-mocha", BUILTIN_CATPPUCCIN_MOCHA),
    ("tokyo-night", BUILTIN_TOKYO_NIGHT),
    ("rose-pine", BUILTIN_ROSE_PINE),
    ("gruvbox-material", BUILTIN_GRUVBOX_MATERIAL),
    ("catppuccin-latte", BUILTIN_CATPPUCCIN_LATTE),
];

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
                cursor_theme: String::from("Bibata-Modern-Ice"),
                cursor_size: 24,
            },
            ThemePolarity::Light => Self {
                gtk_theme: String::from("Adwaita"),
                icon_theme: String::from("Papirus-Light"),
                cursor_theme: String::from("Bibata-Modern-Classic"),
                cursor_size: 24,
            },
        }
    }
}

impl Default for GtkThemeSettings {
    fn default() -> Self {
        Self::for_polarity(ThemePolarity::Dark)
    }
}

/// 24 validated perceptual semantic role tokens (`03_THEME_SPEC.md` §2.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticColors {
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
    pub accent_secondary: RgbColor,
    pub border_active: RgbColor,
    pub border_inactive: RgbColor,
    pub border_urgent: RgbColor,
    pub cursor: RgbColor,
    pub selection_bg: RgbColor,
    pub selection_fg: RgbColor,
    pub status_ok: RgbColor,
    pub status_warn: RgbColor,
    pub status_error: RgbColor,
    pub status_info: RgbColor,
}

impl SemanticColors {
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
}

/// 16 harmonized terminal ANSI colors (`ansi0..ansi15`).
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

/// Complete perceptual palette containing 24 semantic tokens, 16 harmonized ANSI terminal colors,
/// polarity metadata, and GTK sync settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticPalette {
    pub name: String,
    pub polarity: ThemePolarity,
    #[serde(default)]
    pub mean_luminance_y: f32,
    #[serde(default)]
    pub wallpapers: Vec<String>,
    #[serde(default)]
    pub gtk: GtkThemeSettings,
    pub colors: SemanticColors,
    pub ansi: AnsiColors,
}

#[derive(Debug, Deserialize)]
struct RawPresetToml {
    name: String,
    polarity: String,
    #[serde(default)]
    wallpapers: Vec<String>,
    #[serde(default)]
    gtk: Option<GtkThemeSettings>,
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

impl SemanticPalette {
    pub const SEMANTIC_TOKEN_COUNT: usize = 24;
    pub const ANSI_COLOR_COUNT: usize = 16;

    /// Returns the list of embedded curated preset names.
    #[must_use]
    pub const fn builtin_preset_names() -> &'static [&'static str] {
        &[
            "catppuccin-mocha",
            "tokyo-night",
            "rose-pine",
            "gruvbox-material",
            "catppuccin-latte",
        ]
    }

    /// Derives all 24 semantic tokens + 16 harmonized ANSI colors in `palette::Oklch` from
    /// frequency-sorted Oklab clusters, then enforces the dual WCAG 2.2 AA + APCA contrast gate.
    #[must_use]
    pub fn derive_from_clusters(
        name: &str,
        clusters: &[WeightedOklchCluster],
        polarity: ThemePolarity,
        mean_luminance_y: f32,
    ) -> Self {
        let is_monochrome = clusters.is_empty()
            || clusters.iter().all(|c| c.color.chroma < 0.015);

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
                    0.79_f32,
                    0.74_f32,
                    0.76_f32,
                    0.75_f32,
                    0.81_f32,
                )
            }
            ThemePolarity::Light => {
                let c_surf = c_base_raw.min(0.018);
                (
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
                    0.37_f32,
                    0.42_f32,
                    0.41_f32,
                    0.41_f32,
                    0.36_f32,
                )
            }
        };

        let c_fg = if is_monochrome {
            0.0
        } else {
            c_base_raw.min(0.018)
        };

        let fg_primary = solve_dual_contrast(
            Oklch::new(fg_seed_l, c_fg, hue_base),
            polarity,
            bg_base,
            Some(bg_surface0),
            ContrastGate::BODY_TEXT,
        );
        let fg_secondary = solve_dual_contrast(
            Oklch::new(fg_sec_l, c_fg, hue_base),
            polarity,
            bg_base,
            Some(bg_surface0),
            ContrastGate::UI_AND_ANSI,
        );
        let fg_muted = solve_dual_contrast(
            Oklch::new(fg_muted_l, c_fg, hue_base),
            polarity,
            bg_base,
            Some(bg_surface0),
            ContrastGate::UI_AND_ANSI,
        );

        let accent_primary = solve_dual_contrast(
            Oklch::new(acc_seed_l, c_acc1, hue_acc1),
            polarity,
            bg_base,
            Some(bg_surface0),
            ContrastGate::UI_AND_ANSI,
        );
        let accent_secondary = solve_dual_contrast(
            Oklch::new(acc_seed_l, c_acc2, hue_acc2),
            polarity,
            bg_base,
            Some(bg_surface0),
            ContrastGate::UI_AND_ANSI,
        );

        let border_active = solve_dual_contrast(
            accent_primary.to_oklch(),
            polarity,
            bg_base,
            None,
            ContrastGate::ACTIVE_BORDER,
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
            solve_dual_contrast(
                Oklch::new(l, c, h),
                polarity,
                bg_base,
                Some(bg_surface0),
                ContrastGate::UI_AND_ANSI,
            )
        };

        let ansi1 = solve_ansi(ansi_norm_l, c_ansi, h_red);
        let ansi2 = solve_ansi(ansi_norm_l, c_ansi, h_green);
        let ansi3 = solve_ansi(ansi_norm_l, c_ansi, h_yellow);
        let ansi4 = solve_ansi(ansi_norm_l, c_ansi, h_blue);
        let ansi5 = solve_ansi(ansi_norm_l, c_ansi, h_magenta);
        let ansi6 = solve_ansi(ansi_norm_l, c_ansi, h_cyan);
        let ansi7 = fg_secondary;
        let ansi8 = fg_muted;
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
        let cursor = accent_primary;
        let selection_bg = bg_surface2;
        let selection_fg = fg_primary;

        Self {
            name: name.to_owned(),
            polarity,
            mean_luminance_y,
            wallpapers: Vec::new(),
            gtk: GtkThemeSettings::for_polarity(polarity),
            colors: SemanticColors {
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
                accent_secondary,
                border_active,
                border_inactive,
                border_urgent,
                cursor,
                selection_bg,
                selection_fg,
                status_ok: ansi2,
                status_warn: ansi3,
                status_error: ansi1,
                status_info: ansi6,
            },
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

    /// Validates and repairs all foreground/accent/ANSI tokens against the Dual Contrast Gate.
    pub fn enforce_contrast_gates(&mut self) {
        let bg_base = self.colors.bg_base;
        let bg_s0 = Some(self.colors.bg_surface0);
        let pol = self.polarity;

        self.colors.fg_primary = solve_dual_contrast(
            self.colors.fg_primary.to_oklch(),
            pol,
            bg_base,
            bg_s0,
            ContrastGate::BODY_TEXT,
        );
        self.colors.fg_secondary = solve_dual_contrast(
            self.colors.fg_secondary.to_oklch(),
            pol,
            bg_base,
            bg_s0,
            ContrastGate::UI_AND_ANSI,
        );
        self.colors.fg_muted = solve_dual_contrast(
            self.colors.fg_muted.to_oklch(),
            pol,
            bg_base,
            bg_s0,
            ContrastGate::UI_AND_ANSI,
        );
        self.colors.accent_primary = solve_dual_contrast(
            self.colors.accent_primary.to_oklch(),
            pol,
            bg_base,
            bg_s0,
            ContrastGate::UI_AND_ANSI,
        );
        self.colors.accent_secondary = solve_dual_contrast(
            self.colors.accent_secondary.to_oklch(),
            pol,
            bg_base,
            bg_s0,
            ContrastGate::UI_AND_ANSI,
        );
        self.colors.border_active = solve_dual_contrast(
            self.colors.border_active.to_oklch(),
            pol,
            bg_base,
            None,
            ContrastGate::ACTIVE_BORDER,
        );
        self.colors.border_urgent = solve_dual_contrast(
            self.colors.border_urgent.to_oklch(),
            pol,
            bg_base,
            None,
            ContrastGate::ACTIVE_BORDER,
        );
        self.colors.status_ok = solve_dual_contrast(
            self.colors.status_ok.to_oklch(),
            pol,
            bg_base,
            bg_s0,
            ContrastGate::UI_AND_ANSI,
        );
        self.colors.status_warn = solve_dual_contrast(
            self.colors.status_warn.to_oklch(),
            pol,
            bg_base,
            bg_s0,
            ContrastGate::UI_AND_ANSI,
        );
        self.colors.status_error = solve_dual_contrast(
            self.colors.status_error.to_oklch(),
            pol,
            bg_base,
            bg_s0,
            ContrastGate::UI_AND_ANSI,
        );
        self.colors.status_info = solve_dual_contrast(
            self.colors.status_info.to_oklch(),
            pol,
            bg_base,
            bg_s0,
            ContrastGate::UI_AND_ANSI,
        );

        let fix_ansi = |c: RgbColor| {
            solve_dual_contrast(c.to_oklch(), pol, bg_base, bg_s0, ContrastGate::UI_AND_ANSI)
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

    /// Builds the 7 `[f32; 4]` GPU shader uniforms pushed to `sooprwm` over `$SOOPR_SOCKET`.
    #[must_use]
    pub fn to_gpu_uniforms(&self) -> ThemeGpuUniforms {
        let is_dark = self.polarity == ThemePolarity::Dark;
        let shadow_alpha = if is_dark { 0.45 } else { 0.28 };
        ThemeGpuUniforms {
            theme_name: self.name.clone(),
            is_dark,
            active_border_start_srgb: self.colors.border_active.to_srgb_f32_rgba(1.0),
            active_border_end_srgb: self.colors.accent_secondary.to_srgb_f32_rgba(1.0),
            inactive_border_srgb: self.colors.border_inactive.to_srgb_f32_rgba(1.0),
            urgent_border_srgb: self.colors.border_urgent.to_srgb_f32_rgba(1.0),
            shadow_color_srgb: self.colors.shadow.to_srgb_f32_rgba(shadow_alpha),
            backdrop_srgb: self.colors.backdrop.to_srgb_f32_rgba(1.0),
        }
    }

    /// Parses a curated preset TOML file (`~/.config/soopr/themes/*.toml` or embedded preset)
    /// and validates its contrast gates.
    pub fn from_toml_str(toml_text: &str) -> Result<Self, ThemeError> {
        let raw: RawPresetToml =
            toml::from_str(toml_text).map_err(|e| ThemeError::PresetParse(e.to_string()))?;
        let polarity = match raw.polarity.trim().to_ascii_lowercase().as_str() {
            "dark" => ThemePolarity::Dark,
            "light" => ThemePolarity::Light,
            other => return Err(ThemeError::InvalidPolarityPolicy(other.to_owned())),
        };
        let mut palette = Self {
            name: raw.name,
            polarity,
            mean_luminance_y: if polarity == ThemePolarity::Dark {
                0.02
            } else {
                0.88
            },
            wallpapers: raw.wallpapers,
            gtk: raw
                .gtk
                .unwrap_or_else(|| GtkThemeSettings::for_polarity(polarity)),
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

        let mapped_name = match normalized {
            "default" | "soopr-default-dark" => "tokyo-night",
            "light" | "soopr-light" => "catppuccin-latte",
            other => other,
        };

        for dir in search_dirs {
            let candidate = dir.join(format!("{mapped_name}.toml"));
            if candidate.is_file() {
                let text = fs::read_to_string(&candidate)
                    .map_err(|e| ThemeError::Io(format!("{}: {e}", candidate.display())))?;
                let mut pal = Self::from_toml_str(&text)?;
                if polarity_override == PolarityPolicy::Light
                    && pal.polarity == ThemePolarity::Dark
                {
                    // Re-derive in requested light polarity while preserving preset hues.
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
                    pal = Self::derive_from_clusters(
                        &format!("{}-light", pal.name),
                        &clusters,
                        ThemePolarity::Light,
                        0.85,
                    );
                } else if polarity_override == PolarityPolicy::Dark
                    && pal.polarity == ThemePolarity::Light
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
                    pal = Self::derive_from_clusters(
                        &format!("{}-dark", pal.name),
                        &clusters,
                        ThemePolarity::Dark,
                        0.05,
                    );
                }
                return Ok(pal);
            }
        }

        for &(name, toml_src) in BUILTIN_PRESETS {
            if name.eq_ignore_ascii_case(mapped_name) {
                let mut pal = Self::from_toml_str(toml_src)?;
                if polarity_override == PolarityPolicy::Light
                    && pal.polarity == ThemePolarity::Dark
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
                    pal = Self::derive_from_clusters(
                        &format!("{}-light", pal.name),
                        &clusters,
                        ThemePolarity::Light,
                        0.85,
                    );
                } else if polarity_override == PolarityPolicy::Dark
                    && pal.polarity == ThemePolarity::Light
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
                    pal = Self::derive_from_clusters(
                        &format!("{}-dark", pal.name),
                        &clusters,
                        ThemePolarity::Dark,
                        0.05,
                    );
                }
                return Ok(pal);
            }
        }

        Err(ThemeError::UnknownPreset(preset_name.to_owned()))
    }
}
