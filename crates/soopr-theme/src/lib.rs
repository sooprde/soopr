#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

pub mod contrast;
pub mod extract;
mod logo;
pub mod palette;
pub mod sync;
pub mod template;
pub mod waybar;

use std::{
    fmt, fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use soopr_ipc::ThemeGpuUniforms;

pub use contrast::{
    BarPolarity, ContrastGate, ContrastTier, PolarityPolicy, RgbColor, apca_contrast_lc,
    cie_relative_luminance, cie_relative_luminance_lin, detect_polarity_from_rgb_bytes,
    effective_polarity_for_bg, gamut_map_oklch_to_rgb, lin_to_srgb, shift_oklch_lightness,
    solve_contrast_tier, solve_contrast_tier_rgb, solve_dual_contrast, srgb_to_lin,
    wcag_contrast_ratio,
};
pub use extract::{
    BAR_BG_ALPHA_LIGHT_MAX, BAR_BG_ALPHA_LIGHT_MIN, BAR_BG_ALPHA_MAX, BAR_BG_ALPHA_MIN,
    PALETTE_CACHE_SCHEMA_V1, THUMB_DIM, TOP_STRIP_PERCENTILE, TOP_STRIP_RATIO,
    WeightedOklchCluster, compute_bar_bg_alpha, compute_cache_key_streaming,
    downscale_to_128_lanczos3, extract_dominant_oklch, extract_palette_cached,
    extract_palette_from_rgb_image, extract_palette_from_rgb_image_with_bar_polarity,
    extract_palette_uncached, extract_weighted_clusters, sample_top_strip_luminance,
    sample_wallpaper_bar_alpha, sample_wallpaper_bar_alpha_for,
};
pub use logo::soopr_logo_svg;
pub use palette::{
    AnsiColors, GlassTokens, GpuBorderTokens, GtkThemeSettings, SemanticColors, SemanticPalette,
};
pub use sync::{
    AWWW_MAX_ATTEMPTS, AWWW_RETRY_DELAY, SyncReport, WAYBAR_MIN_UPTIME_MS,
    broadcast_osc_to_user_ptys, build_dconf_interface_payload, build_osc_escape_payload,
    orchestrate_live_sync, push_theme_to_compositor, resolve_compositor_socket,
    resolve_gtk_theme_for_polarity, retry_with_backoff, sanitize_dconf_theme_name,
    sync_gtk_dconf_atomic, sync_wallpaper_awww,
};
pub use template::{
    TemplateColor, atomic_write_file, build_template_context, create_template_environment,
    render_template_str, render_templates_to_cache,
};

/// Environment variable overriding `sooprtheme` daemon's Unix domain control socket path.
pub const SOOPRTHEME_SOCKET_ENV: &str = "SOOPRTHEME_SOCKET";

/// Perceptual polarity derived from linear relative luminance `Y` (`Dark` when `Y < 0.28`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePolarity {
    Dark,
    Light,
}

/// Errors produced by `soopr-theme` extraction, contrast solving, templating, or IPC sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeError {
    Io(String),
    ImageDecode(String),
    Resize(String),
    Quantization(String),
    InvalidColorHex(String),
    InvalidPolarityPolicy(String),
    InvalidBarPolarity(String),
    PresetParse(String),
    UnknownPreset(String),
    TemplateRender(String),
    UnsafeOutputDirectory(String),
    Ipc(String),
}

impl fmt::Display for ThemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
            Self::ImageDecode(msg) => write!(f, "image decode error: {msg}"),
            Self::Resize(msg) => write!(f, "SIMD image downscale error: {msg}"),
            Self::Quantization(msg) => write!(f, "Oklab quantization error: {msg}"),
            Self::InvalidColorHex(raw) => write!(f, "invalid hex color literal `{raw}`"),
            Self::InvalidPolarityPolicy(raw) => {
                write!(
                    f,
                    "invalid polarity policy `{raw}` (expected auto, dark, or light)"
                )
            }
            Self::InvalidBarPolarity(raw) => {
                write!(f, "invalid bar polarity `{raw}` (expected theme or dark)")
            }
            Self::PresetParse(msg) => write!(f, "theme preset TOML parse error: {msg}"),
            Self::UnknownPreset(name) => write!(f, "unknown theme preset `{name}`"),
            Self::TemplateRender(msg) => write!(f, "minijinja template error: {msg}"),
            Self::UnsafeOutputDirectory(dir) => write!(
                f,
                "refusing to write rendered theme outputs inside user config directory `{dir}`"
            ),
            Self::Ipc(msg) => write!(f, "IPC error: {msg}"),
        }
    }
}

impl std::error::Error for ThemeError {}

/// Single-line NDJSON control request handled by `sooprtheme daemon`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", content = "args", rename_all = "snake_case")]
pub enum ThemeDaemonRequest {
    Set {
        preset: String,
        wallpaper: Option<PathBuf>,
        mode: PolarityPolicy,
        #[serde(default)]
        bar_polarity: Option<BarPolarity>,
        sync: bool,
    },
    Reload,
    Status,
    Shutdown,
}

/// Summary returned by `sooprtheme daemon` (and `sooprtheme set --json`) on completion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThemeApplySummary {
    pub theme_name: String,
    pub polarity: ThemePolarity,
    #[serde(default)]
    pub bar_polarity: BarPolarity,
    pub cache_hit: bool,
    pub elapsed_us: u64,
    pub rendered_files: usize,
    pub compositor_updated: bool,
    #[serde(default)]
    pub qt_updated: bool,
    #[serde(default)]
    pub wallpaper_applied: Option<bool>,
    pub uniforms: ThemeGpuUniforms,
}

/// NDJSON control reply returned by `sooprtheme daemon`.
pub type ThemeDaemonReply = Result<ThemeApplySummary, String>;

/// Resolves the user's `$XDG_CONFIG_HOME` (or `~/.config`).
#[must_use]
pub fn default_user_config_root() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg));
    }
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".config"))
}

/// Resolves the user's `$XDG_CACHE_HOME` (or `~/.cache`).
#[must_use]
pub fn default_user_cache_root() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg));
    }
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".cache"))
}

/// Returns `~/.cache/soopr/palettes` (`blake3` JSON palette cache directory).
#[must_use]
pub fn default_palette_cache_dir() -> PathBuf {
    default_user_cache_root()
        .unwrap_or_else(std::env::temp_dir)
        .join("soopr")
        .join("palettes")
}

/// Returns `~/.cache/soopr/theme` (the sole directory where rendered theme files are written).
#[must_use]
pub fn default_theme_output_dir() -> PathBuf {
    default_user_cache_root()
        .unwrap_or_else(std::env::temp_dir)
        .join("soopr")
        .join("theme")
}

fn exe_relative_asset_dirs(subdir: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(4);
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        // `<repo>/target/{release,debug}/<bin>` (or `.../deps/<test_bin>`) -> `<repo>/assets/<subdir>`
        let mut anc_opt = exe_dir.parent();
        for _ in 0..3 {
            if let Some(anc) = anc_opt {
                let repo_assets = anc.join("assets").join(subdir);
                if repo_assets.is_dir() && !dirs.contains(&repo_assets) {
                    dirs.push(repo_assets);
                }
                anc_opt = anc.parent();
            }
        }
        // `<prefix>/bin/<bin>` -> `<prefix>/share/soopr/<subdir>`
        if let Some(prefix_root) = exe_dir.parent() {
            let prefix_share = prefix_root.join("share").join("soopr").join(subdir);
            if prefix_share.is_dir() && !dirs.contains(&prefix_share) {
                dirs.push(prefix_share);
            }
        }
    }
    dirs
}

/// Returns ordered preset theme search directories (`~/.config/soopr/themes`, exe-relative `assets/themes`, `/usr/local/share/soopr/themes`, `/usr/share/soopr/themes`).
#[must_use]
pub fn default_preset_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(5);
    if let Some(cfg) = default_user_config_root() {
        dirs.push(cfg.join("soopr").join("themes"));
    }
    dirs.extend(exe_relative_asset_dirs("themes"));
    dirs.push(PathBuf::from("/usr/local/share/soopr/themes"));
    dirs.push(PathBuf::from("/usr/share/soopr/themes"));
    dirs
}

/// Returns ordered template override directories (`/usr/share/soopr/templates`, `/usr/local/share/...`, exe-relative `assets/templates`, then `~/.config/soopr/templates` highest precedence).
#[must_use]
pub fn default_template_search_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/soopr/templates"),
        PathBuf::from("/usr/local/share/soopr/templates"),
    ];
    dirs.extend(exe_relative_asset_dirs("templates"));
    if let Some(cfg) = default_user_config_root() {
        dirs.push(cfg.join("soopr").join("templates"));
    }
    dirs
}

/// Discovery filter only. Content validation is required before applying a candidate.
#[must_use]
pub fn is_supported_wallpaper_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png"
                        | "jpg"
                        | "jpeg"
                        | "webp"
                        | "gif"
                        | "apng"
                        | "bmp"
                        | "avif"
                        | "tif"
                        | "tiff"
                        | "mp4"
                        | "webm"
                        | "mkv"
                        | "mov"
                )
            })
}

/// Returns ordered wallpaper search directories supporting both uninstalled repository execution
/// (`/mnt/soopr/assets/wallpaper`) and installed prefix layouts (`/usr/local/share/soopr/wallpapers`,
/// `/usr/share/soopr/wallpapers`), plus optional user overrides in `~/.config/soopr/wallpapers`.
#[must_use]
pub fn default_wallpaper_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(10);
    if let Some(cfg) = default_user_config_root() {
        dirs.push(cfg.join("soopr").join("wallpapers"));
        dirs.push(cfg.join("soopr").join("wallpaper"));
    }
    dirs.extend(exe_relative_asset_dirs("wallpaper"));
    dirs.extend(exe_relative_asset_dirs("wallpapers"));
    for sys in [
        "/usr/local/share/soopr/wallpapers",
        "/usr/local/share/soopr/wallpaper",
        "/usr/share/soopr/wallpapers",
        "/usr/share/soopr/wallpaper",
    ] {
        let p = PathBuf::from(sys);
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

fn wallpaper_showcase_rank(lower_filename: &str) -> u8 {
    match lower_filename {
        // Dark night top strip (`bar_bg_alpha ≈ 0.070`), medium landscape (`≈ 0.307`), bright top strip (`≈ 0.780`)
        "samurai_strike.jpg" => 0,
        "shaded_landscape.jpg" => 1,
        "abstract_blured.jpg" => 2,
        _ => 3,
    }
}

/// Discovers supported wallpaper images across `dirs`, deduplicating by lowercase basename
/// (keeping the highest-precedence directory match) and ordering deterministically so the 3
/// adaptive-bar luminance regimes (dark, medium, bright) come first followed by alphabetical order.
#[must_use]
pub fn discover_wallpapers_in_dirs(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen_names: Vec<String> = Vec::new();
    let mut collected: Vec<(u8, String, PathBuf)> = Vec::new();

    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut dir_files: Vec<(String, PathBuf)> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| is_supported_wallpaper_file(p))
            .filter_map(|p| {
                let lower = p.file_name()?.to_str()?.to_ascii_lowercase();
                Some((lower, p))
            })
            .collect();
        dir_files.sort_by(|a, b| a.0.cmp(&b.0));

        for (lower_name, path) in dir_files {
            if !seen_names.iter().any(|existing| existing == &lower_name) {
                let rank = wallpaper_showcase_rank(&lower_name);
                seen_names.push(lower_name.clone());
                collected.push((rank, lower_name, path));
            }
        }
    }

    collected.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    collected.into_iter().map(|(_, _, path)| path).collect()
}

/// Discovers all bundled (and user-overridden) wallpapers across [`default_wallpaper_search_dirs`].
#[must_use]
pub fn discover_bundled_wallpapers() -> Vec<PathBuf> {
    discover_wallpapers_in_dirs(&default_wallpaper_search_dirs())
}

/// Resolves the primary default bundled wallpaper for first-boot theming and `swww` startup.
#[must_use]
pub fn resolve_default_bundled_wallpaper() -> Option<PathBuf> {
    discover_bundled_wallpapers().into_iter().next()
}

/// Resolves an explicit path, relative filename, or file stem against `dirs`.
#[must_use]
pub fn resolve_wallpaper_reference(candidate: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    if candidate.is_file() {
        return Some(candidate.to_path_buf());
    }
    for dir in dirs {
        let direct = dir.join(candidate);
        if is_supported_wallpaper_file(&direct) {
            return Some(direct);
        }
        if let Some(fname) = candidate.file_name() {
            let by_name = dir.join(fname);
            if is_supported_wallpaper_file(&by_name) {
                return Some(by_name);
            }
        }
    }

    let query = candidate
        .file_name()
        .and_then(|n| n.to_str())?
        .to_ascii_lowercase();
    discover_wallpapers_in_dirs(dirs).into_iter().find(|path| {
        let name_match = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(&query));
        let stem_match = path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case(&query));
        name_match || stem_match
    })
}

/// Resolves `$XDG_RUNTIME_DIR/sooprtheme.<WAYLAND_DISPLAY>.sock` (`03_THEME_SPEC.md` §1.1).
#[must_use]
pub fn default_daemon_socket_path() -> PathBuf {
    if let Some(explicit) = std::env::var_os(SOOPRTHEME_SOCKET_ENV)
        && !explicit.is_empty()
    {
        return PathBuf::from(explicit);
    }
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map_or_else(std::env::temp_dir, PathBuf::from);
    if let Some(wl) = std::env::var_os("WAYLAND_DISPLAY")
        && !wl.is_empty()
    {
        runtime_dir.join(format!("sooprtheme.{}.sock", wl.to_string_lossy()))
    } else {
        runtime_dir.join("sooprtheme.sock")
    }
}

#[cfg(test)]
mod tests {
    use super::sync::{awww_img_args, swww_img_args};
    use std::{
        fs,
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
        thread,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use image::{Rgb, RgbImage};
    use soopr_ipc::{Reply, Request, Response, encode_ndjson_line};

    use super::{
        AWWW_MAX_ATTEMPTS, BarPolarity, ContrastTier, PolarityPolicy, RgbColor, SemanticPalette,
        ThemeError, ThemePolarity, apca_contrast_lc, build_dconf_interface_payload,
        build_osc_escape_payload, compute_bar_bg_alpha, discover_wallpapers_in_dirs,
        effective_polarity_for_bg, extract_palette_cached, extract_palette_from_rgb_image,
        extract_palette_uncached, lin_to_srgb, push_theme_to_compositor, render_template_str,
        render_templates_to_cache, resolve_wallpaper_reference, retry_with_backoff,
        sample_wallpaper_bar_alpha, sanitize_dconf_theme_name, wcag_contrast_ratio,
    };

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "soopr-theme-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn make_solid_image(w: u32, h: u32, rgb: [u8; 3]) -> RgbImage {
        RgbImage::from_pixel(w, h, Rgb(rgb))
    }

    fn make_duotone_image(
        w: u32,
        h: u32,
        left: [u8; 3],
        right: [u8; 3],
        checker: bool,
    ) -> RgbImage {
        let mut img = RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let pick_first = if checker {
                    ((x / 8) + (y / 8)) % 2 == 0
                } else {
                    x < (w / 2)
                };
                img.put_pixel(x, y, Rgb(if pick_first { left } else { right }));
            }
        }
        img
    }

    fn assert_palette_passes_all_role_tiers(pal: &SemanticPalette, case_label: &str) {
        assert_eq!(
            pal.colors.named_tokens().len(),
            SemanticPalette::SEMANTIC_TOKEN_COUNT
        );
        assert_eq!(pal.colors.extended_named_tokens().len(), 28);
        assert_eq!(pal.ansi.as_array().len(), SemanticPalette::ANSI_COLOR_COUNT);

        let pol = pal.polarity;
        let bg_base = pal.colors.bg_base;
        let bg_s0 = pal.colors.bg_surface0;

        // 1. BodyText: fg_primary vs bg_base -> WCAG >= 4.5 & |APCA Lc| >= 75.
        assert!(
            ContrastTier::BodyText.is_satisfied(pal.colors.fg_primary, bg_base, pol),
            "[{case_label}] fg_primary ({}) failed BodyText on bg_base ({bg_base}): CR={:.2}, |Lc|={:.2}",
            pal.colors.fg_primary,
            wcag_contrast_ratio(pal.colors.fg_primary, bg_base),
            apca_contrast_lc(pal.colors.fg_primary, bg_base).abs(),
        );

        // 2. UiText: on_accent, on_accent_secondary, selection_fg, and error_text -> WCAG >= 4.5 & |Lc| >= 60.
        for (pair_label, fg_col, bg_col, local_pol) in [
            (
                "on_accent / accent_primary",
                pal.colors.on_accent,
                pal.colors.accent_primary,
                effective_polarity_for_bg(pal.colors.accent_primary),
            ),
            (
                "on_accent_secondary / accent_secondary",
                pal.colors.on_accent_secondary,
                pal.colors.accent_secondary,
                effective_polarity_for_bg(pal.colors.accent_secondary),
            ),
            (
                "selection_fg / selection_bg",
                pal.colors.selection_fg,
                pal.colors.selection_bg,
                effective_polarity_for_bg(pal.colors.selection_bg),
            ),
            ("error_text / bg_base", pal.colors.error_text, bg_base, pol),
        ] {
            assert!(
                ContrastTier::UiText.is_satisfied(fg_col, bg_col, local_pol),
                "[{case_label}] {pair_label} ({fg_col} on {bg_col}) failed UiText: CR={:.2}, |Lc|={:.2}",
                wcag_contrast_ratio(fg_col, bg_col),
                apca_contrast_lc(fg_col, bg_col).abs(),
            );
        }

        // 3. SubFluent: fg_secondary vs bg_base -> WCAG >= 4.5 & |Lc| >= 45.
        assert!(
            ContrastTier::SubFluent.is_satisfied(pal.colors.fg_secondary, bg_base, pol),
            "[{case_label}] fg_secondary ({}) failed SubFluent on bg_base ({bg_base}): CR={:.2}, |Lc|={:.2}",
            pal.colors.fg_secondary,
            wcag_contrast_ratio(pal.colors.fg_secondary, bg_base),
            apca_contrast_lc(pal.colors.fg_secondary, bg_base).abs(),
        );

        // 4. SpotMuted: fg_muted vs bg_base -> |Lc| >= 30 (& CR >= 3.0 Dark / >= 2.3 Light).
        assert!(
            ContrastTier::SpotMuted.is_satisfied(pal.colors.fg_muted, bg_base, pol),
            "[{case_label}] fg_muted ({}) failed SpotMuted on bg_base ({bg_base}): CR={:.2}, |Lc|={:.2}",
            pal.colors.fg_muted,
            wcag_contrast_ratio(pal.colors.fg_muted, bg_base),
            apca_contrast_lc(pal.colors.fg_muted, bg_base).abs(),
        );

        // 5. Graphical: accents, active/urgent borders, and semantic status indicators -> WCAG >= 3.0 (& |Lc| >= 45).
        for (tok_name, fg_col) in [
            ("accent_primary", pal.colors.accent_primary),
            ("accent_secondary", pal.colors.accent_secondary),
            ("border_active", pal.colors.border_active),
            ("border_urgent", pal.colors.border_urgent),
            ("status_ok", pal.colors.status_ok),
            ("status_warn", pal.colors.status_warn),
            ("status_error", pal.colors.status_error),
            ("status_info", pal.colors.status_info),
        ] {
            assert!(
                ContrastTier::Graphical.is_satisfied(fg_col, bg_base, pol),
                "[{case_label}] {tok_name} ({fg_col}) failed Graphical on bg_base ({bg_base}): CR={:.2}, |Lc|={:.2}",
                wcag_contrast_ratio(fg_col, bg_base),
                apca_contrast_lc(fg_col, bg_base).abs(),
            );
        }

        // 6. Dynamically extracted palettes (`preserve_ansi == false`) additionally guarantee UiText on ansi1..15 across bg_base & bg_surface0.
        if !pal.preserve_ansi {
            let cr_fg_s0 = wcag_contrast_ratio(pal.colors.fg_primary, bg_s0);
            let lc_fg_s0 = apca_contrast_lc(pal.colors.fg_primary, bg_s0).abs();
            assert!(
                cr_fg_s0 >= 4.5 && lc_fg_s0 >= 60.0,
                "[{case_label}] extracted fg_primary vs bg_surface0 failed: CR={cr_fg_s0:.2}, |Lc|={lc_fg_s0:.2}"
            );
            for (idx, ansi_col) in pal.ansi.as_array().into_iter().enumerate() {
                if (1..=15).contains(&idx) {
                    let cr_b = wcag_contrast_ratio(ansi_col, bg_base);
                    let cr_s = wcag_contrast_ratio(ansi_col, bg_s0);
                    let lc_b = apca_contrast_lc(ansi_col, bg_base).abs();
                    let lc_s = apca_contrast_lc(ansi_col, bg_s0).abs();
                    assert!(
                        cr_b >= 4.5 && cr_s >= 4.5 && lc_b >= 60.0 && lc_s >= 60.0,
                        "[{case_label}] ansi{idx} ({ansi_col}) failed contrast gate: CR=({cr_b:.2}, {cr_s:.2}), |Lc|=({lc_b:.2}, {lc_s:.2})"
                    );
                }
            }
        }
    }

    #[test]
    fn twenty_extreme_palettes_pass_wcag_aa_and_apca_gates_without_hang() -> Result<(), ThemeError>
    {
        let extreme_cases: [(&str, RgbImage, PolarityPolicy); 20] = [
            (
                "01_pitch_black_auto",
                make_solid_image(160, 160, [0, 0, 0]),
                PolarityPolicy::Auto,
            ),
            (
                "02_pitch_black_forced_light",
                make_solid_image(160, 160, [0, 0, 0]),
                PolarityPolicy::Light,
            ),
            (
                "03_snow_white_auto",
                make_solid_image(160, 160, [255, 255, 255]),
                PolarityPolicy::Auto,
            ),
            (
                "04_snow_white_forced_dark",
                make_solid_image(160, 160, [255, 255, 255]),
                PolarityPolicy::Dark,
            ),
            (
                "05_saturated_neon_red",
                make_solid_image(160, 160, [255, 0, 0]),
                PolarityPolicy::Auto,
            ),
            (
                "06_saturated_neon_green",
                make_solid_image(160, 160, [0, 255, 0]),
                PolarityPolicy::Auto,
            ),
            (
                "07_saturated_neon_blue",
                make_solid_image(160, 160, [0, 0, 255]),
                PolarityPolicy::Auto,
            ),
            (
                "08_saturated_neon_cyan",
                make_solid_image(160, 160, [0, 255, 255]),
                PolarityPolicy::Auto,
            ),
            (
                "09_saturated_neon_magenta",
                make_solid_image(160, 160, [255, 0, 255]),
                PolarityPolicy::Auto,
            ),
            (
                "10_saturated_neon_yellow",
                make_solid_image(160, 160, [255, 255, 0]),
                PolarityPolicy::Auto,
            ),
            (
                "11_monochrome_charcoal_gray",
                make_solid_image(160, 160, [30, 30, 30]),
                PolarityPolicy::Auto,
            ),
            (
                "12_monochrome_threshold_mid_gray",
                make_solid_image(160, 160, [142, 142, 142]),
                PolarityPolicy::Auto,
            ),
            (
                "13_monochrome_silver_gray",
                make_solid_image(160, 160, [224, 224, 224]),
                PolarityPolicy::Auto,
            ),
            (
                "14_checkerboard_black_white",
                make_duotone_image(160, 160, [0, 0, 0], [255, 255, 255], true),
                PolarityPolicy::Auto,
            ),
            (
                "15_duotone_neon_red_cyan_dark",
                make_duotone_image(160, 160, [255, 0, 51], [0, 255, 204], false),
                PolarityPolicy::Dark,
            ),
            (
                "16_duotone_neon_red_cyan_light",
                make_duotone_image(160, 160, [255, 0, 51], [0, 255, 204], false),
                PolarityPolicy::Light,
            ),
            (
                "17_abyssal_ultramarine",
                make_solid_image(160, 160, [5, 2, 43]),
                PolarityPolicy::Auto,
            ),
            (
                "18_near_white_ivory_pastel",
                make_solid_image(160, 160, [255, 253, 245]),
                PolarityPolicy::Auto,
            ),
            (
                "19_blazing_orange_light",
                make_solid_image(160, 160, [255, 85, 0]),
                PolarityPolicy::Light,
            ),
            (
                "20_electric_violet_lime_dark",
                make_duotone_image(160, 160, [123, 0, 255], [170, 255, 0], true),
                PolarityPolicy::Dark,
            ),
        ];

        assert_eq!(extreme_cases.len(), 20);

        for (label, img, policy) in extreme_cases {
            let palette = extract_palette_from_rgb_image(img, label, policy)?;
            if label == "01_pitch_black_auto" {
                assert_eq!(palette.polarity, ThemePolarity::Dark);
            }
            if label == "03_snow_white_auto" {
                assert_eq!(palette.polarity, ThemePolarity::Light);
            }
            assert_palette_passes_all_role_tiers(&palette, label);
        }

        Ok(())
    }

    #[test]
    fn forced_presets_keep_wallpaper_hue_and_frosted_contrast()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = unique_temp_dir("forced");
        let path = dir.join("sample.png");
        for (name, rgb, polarity) in [
            ("dark", [255, 224, 237], ThemePolarity::Dark),
            ("light", [5, 24, 38], ThemePolarity::Light),
        ] {
            make_solid_image(80, 80, rgb).save(&path)?;
            let policy = SemanticPalette::adaptive_policy(name).ok_or("missing policy")?;
            let mut pal = SemanticPalette::adaptive(Some(&path), policy);
            // Glass stays fixed even on an extreme backdrop. Frosted provides
            // the higher contrast option on these wallpapers.
            let glass = super::GlassTokens::glass_alpha(polarity);
            assert!((pal.glass.cc_bg_alpha - glass).abs() < f32::EPSILON);
            pal.set_surface_style("frosted", None);
            assert_eq!(pal.name, name);
            assert_eq!(pal.polarity, polarity);
            assert_palette_passes_all_role_tiers(&pal, name);
            let c = &pal.colors;
            let accent = c.accent_primary;
            let backdrop = if polarity == ThemePolarity::Dark {
                assert!(c.bg_base.r < 64 && c.fg_primary.r > 192);
                assert!(accent.r > accent.b && accent.b > accent.g);
                assert!(pal.glass.cc_bg.r > pal.glass.cc_bg.g);
                RgbColor::new(255, 255, 255)
            } else {
                assert!(c.bg_base.r > 192 && c.fg_primary.r < 64);
                assert!(accent.b > accent.g && accent.g > accent.r);
                assert!(pal.glass.cc_bg.b > pal.glass.cc_bg.r);
                RgbColor::new(0, 0, 0)
            };
            let g = pal.glass;
            let panel = g.cc_bg.composite_over_srgb(g.cc_bg_alpha, backdrop);
            let card = g.cc_card_bg.composite_over_srgb(g.cc_card_bg_alpha, panel);
            for bg in [c.bg_base, panel, card] {
                assert!(wcag_contrast_ratio(c.fg_primary, bg) >= 4.5);
            }
            let neutral = SemanticPalette::adaptive(None, policy)
                .colors
                .accent_primary;
            assert!(neutral.r <= neutral.g && neutral.g <= neutral.b);
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn adaptive_comfort_contrast_and_neutral_fallback() -> Result<(), Box<dyn std::error::Error>> {
        use ::palette::{FromColor, Hsl, Srgb};
        let dir = unique_temp_dir("adaptive");
        let path = dir.join("test.png");
        let fallback = SemanticPalette::adaptive(Some(&path), PolarityPolicy::Auto);
        fs::write(&path, b"invalid image")?;
        assert_eq!(
            SemanticPalette::adaptive(Some(&path), PolarityPolicy::Auto),
            fallback
        );
        for (rgb, polarity, chromatic) in [
            ([47, 134, 53], ThemePolarity::Dark, true),
            ([255, 250, 0], ThemePolarity::Light, true),
            ([248, 242, 223], ThemePolarity::Light, false),
            ([255, 255, 255], ThemePolarity::Light, false),
            ([8, 12, 25], ThemePolarity::Dark, false),
        ] {
            make_solid_image(192, 108, rgb).save(&path)?;
            let pal = SemanticPalette::adaptive(Some(&path), PolarityPolicy::Auto);
            assert_eq!(pal.polarity, polarity);
            assert_palette_passes_all_role_tiers(&pal, "adaptive");
            let c = pal.colors.accent_primary;
            let hsl = Hsl::from_color(Srgb::new(c.r, c.g, c.b).into_format::<f32>());
            if chromatic {
                assert!((0.35..=0.65).contains(&hsl.saturation));
            } else {
                assert!(hsl.saturation < 0.30);
                assert!(!(245.0..=320.0).contains(&hsl.hue.into_positive_degrees()));
            }
            if rgb == [248, 242, 223] {
                assert!(c.r > c.b);
            }
            assert!(wcag_contrast_ratio(c, pal.colors.on_accent) >= 4.5);
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn default_cycle_and_legacy_presets_pass_all_contrast_tiers() -> Result<(), ThemeError> {
        assert_eq!(
            SemanticPalette::builtin_preset_names(),
            &["dark", "light", "catppuccin-mocha", "catppuccin-latte"]
        );
        for &preset_name in SemanticPalette::curated_cycle_preset_names() {
            let pal = SemanticPalette::load_preset(preset_name, &[], PolarityPolicy::Auto)?;
            assert_palette_passes_all_role_tiers(&pal, preset_name);
        }

        // Additional shipped TOML presets (`tokyo-night`, `gruvbox-material`) remain valid to parse,
        // satisfy BodyText/SubFluent/SpotMuted/Graphical tiers, and render cleanly.
        for &legacy_name in &["tokyo-night", "gruvbox-material"] {
            let pal = SemanticPalette::load_preset(legacy_name, &[], PolarityPolicy::Auto)?;
            assert_eq!(pal.name, legacy_name);
            assert_eq!(pal.polarity, ThemePolarity::Dark);
            assert_eq!(
                pal.colors.named_tokens().len(),
                SemanticPalette::SEMANTIC_TOKEN_COUNT
            );
            assert_eq!(pal.ansi.as_array().len(), SemanticPalette::ANSI_COLOR_COUNT);
            assert!(ContrastTier::BodyText.is_satisfied(
                pal.colors.fg_primary,
                pal.colors.bg_base,
                pal.polarity
            ));
            assert!(ContrastTier::SubFluent.is_satisfied(
                pal.colors.fg_secondary,
                pal.colors.bg_base,
                pal.polarity
            ));
            assert!(ContrastTier::SpotMuted.is_satisfied(
                pal.colors.fg_muted,
                pal.colors.bg_base,
                pal.polarity
            ));
            assert!(ContrastTier::Graphical.is_satisfied(
                pal.colors.border_active,
                pal.colors.bg_base,
                pal.polarity
            ));
        }

        Ok(())
    }

    #[test]
    fn bidirectional_bar_bg_alpha_guarantees_srgb_composite_contrast_across_all_y_top_points()
    -> Result<(), ThemeError> {
        let y_top_points: [f32; 6] = [0.00, 0.02, 0.16, 0.35, 0.65, 1.00];

        for &(preset_name, bar_pol_policy) in &[
            ("dark", BarPolarity::Theme),
            ("light", BarPolarity::Theme),
            ("catppuccin-mocha", BarPolarity::Theme),
            ("catppuccin-latte", BarPolarity::Theme),
            ("catppuccin-latte", BarPolarity::Dark),
        ] {
            let mut pal = SemanticPalette::load_preset(preset_name, &[], PolarityPolicy::Auto)?;
            for y_top in y_top_points {
                pal.set_bar_polarity(bar_pol_policy, Some(y_top));
                let eff_pol = pal.effective_bar_polarity();
                let bar_bg = pal.effective_bar_bg_rgb();
                let bar_fg = pal.effective_bar_fg_rgb();
                let alpha = compute_bar_bg_alpha(y_top, eff_pol, bar_bg);
                assert!(
                    (pal.bar_bg_alpha - alpha).abs() < 1e-6,
                    "[{preset_name} / {bar_pol_policy:?}] palette bar_bg_alpha {} != {alpha}",
                    pal.bar_bg_alpha
                );

                let wp_u8 = (lin_to_srgb(y_top) * 255.0).round().clamp(0.0, 255.0) as u8;
                let backdrop = RgbColor::new(wp_u8, wp_u8, wp_u8);
                let composited = bar_bg.composite_over_srgb(alpha, backdrop);

                let cr = wcag_contrast_ratio(bar_fg, composited);
                let lc_abs = apca_contrast_lc(bar_fg, composited).abs();
                let min_lc = match eff_pol {
                    ThemePolarity::Dark => 75.0_f32,
                    ThemePolarity::Light => 60.0_f32,
                };

                assert!(
                    cr >= 4.5,
                    "[{preset_name} / {eff_pol:?} @ Y_top={y_top:.2}] alpha={alpha:.3} composited={composited} WCAG CR {cr:.2} < 4.5"
                );
                assert!(
                    lc_abs >= min_lc,
                    "[{preset_name} / {eff_pol:?} @ Y_top={y_top:.2}] alpha={alpha:.3} composited={composited} |APCA Lc| {lc_abs:.2} < {min_lc:.1}"
                );
            }
        }

        Ok(())
    }

    const THEME_OUTPUTS: [&str; 7] = [
        "waybar.css",
        "swaync.css",
        "fuzzel.ini",
        "kitty.conf",
        "mako.conf",
        "gtk3.css",
        "gtk4.css",
    ];

    #[test]
    fn gtk3_and_gtk4_css_split_and_fuzzel_rrggbbaa_hex_contracts() -> Result<(), ThemeError> {
        let out_dir = unique_temp_dir("gtk34-fuzzel-contract");

        for &preset_name in SemanticPalette::curated_cycle_preset_names() {
            let pal = SemanticPalette::load_preset(preset_name, &[], PolarityPolicy::Auto)?;
            let files = render_templates_to_cache(&pal, None, &[], &out_dir)?;
            assert_eq!(files.len(), THEME_OUTPUTS.len());

            let logo = fs::read_to_string(out_dir.join("icons/soopr.svg"))
                .map_err(|e| ThemeError::Io(e.to_string()))?;
            assert!(logo.contains(&format!("stroke=\"{}\"", pal.colors.fg_primary.hex())));
            assert_eq!(logo, crate::soopr_logo_svg(pal.colors.fg_primary));

            let gtk3 = fs::read_to_string(out_dir.join("gtk3.css"))
                .map_err(|e| ThemeError::Io(e.to_string()))?;
            assert!(
                !gtk3.contains(":root"),
                "[{preset_name}] gtk3.css must not contain `:root`"
            );
            assert!(
                !gtk3.contains("--"),
                "[{preset_name}] gtk3.css must not contain `--` custom property syntax"
            );
            assert!(gtk3.contains("@define-color accent_bg_color #"));
            assert!(gtk3.contains("@define-color window_bg_color #"));

            let gtk4 = fs::read_to_string(out_dir.join("gtk4.css"))
                .map_err(|e| ThemeError::Io(e.to_string()))?;
            assert!(gtk4.contains(":root"));
            assert!(
                gtk4.contains("--accent-bg-color"),
                "[{preset_name}] gtk4.css missing `--accent-bg-color`"
            );
            assert!(
                gtk4.contains("--window-bg-color"),
                "[{preset_name}] gtk4.css missing `--window-bg-color`"
            );

            let fuzzel = fs::read_to_string(out_dir.join("fuzzel.ini"))
                .map_err(|e| ThemeError::Io(e.to_string()))?;
            let mut in_colors_section = false;
            let mut color_entries = 0_usize;
            for raw_line in fuzzel.lines() {
                let line = raw_line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                    continue;
                }
                if line.starts_with('[') && line.ends_with(']') {
                    in_colors_section = line.eq_ignore_ascii_case("[colors]");
                    continue;
                }
                if in_colors_section {
                    let Some((key, val)) = line.split_once('=') else {
                        panic!("[{preset_name}] malformed line in fuzzel.ini [colors]: `{line}`");
                    };
                    let hex_val = val.trim();
                    assert!(
                        hex_val.len() == 8 && hex_val.bytes().all(|b| b.is_ascii_hexdigit()),
                        "[{preset_name}] fuzzel.ini `{}` has non-8-digit-RRGGBBAA value `{hex_val}`",
                        key.trim()
                    );
                    color_entries += 1;
                }
            }
            assert!(
                color_entries >= 10,
                "[{preset_name}] expected >= 10 [colors] entries in fuzzel.ini, found {color_entries}"
            );
        }

        let _ = fs::remove_dir_all(&out_dir);
        Ok(())
    }

    #[test]
    fn theme_transition_mocha_to_latte_to_dark_leaves_zero_residual_tokens_or_polarity_drift()
    -> Result<(), ThemeError> {
        let out_dir = unique_temp_dir("transition-mocha-latte-dark");
        // Seed a legacy monolithic `gtk.css` to ensure the transition purges it cleanly.
        fs::write(out_dir.join("gtk.css"), "/* stale legacy gtk.css */\n")
            .map_err(|e| ThemeError::Io(e.to_string()))?;

        let check_icons = |palette: &SemanticPalette| -> Result<(), ThemeError> {
            let fg = palette.effective_bar_fg_rgb().hex();
            for name in ["minimized", "ws-tiling", "ws-floating"] {
                let svg = fs::read_to_string(out_dir.join(format!("icons/{name}.svg")))
                    .map_err(|e| ThemeError::Io(e.to_string()))?;
                assert!(svg.starts_with("<svg ") && svg.trim_end().ends_with("</svg>"));
                assert!(svg.contains(&format!(r#"viewBox="0 0 24 24" fill="none" stroke="{fg}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round""#)));
                assert!(svg.contains("<path ") || svg.contains("<rect "));
            }
            Ok(())
        };
        // Stage 1: `catppuccin-mocha` (Dark)
        let mocha = SemanticPalette::load_preset("catppuccin-mocha", &[], PolarityPolicy::Auto)?;
        assert_eq!(mocha.polarity, ThemePolarity::Dark);
        assert!(mocha.to_gpu_uniforms().is_dark);
        let dconf_mocha = build_dconf_interface_payload(&mocha);
        assert!(dconf_mocha.contains("color-scheme='prefer-dark'\n"));
        assert!(dconf_mocha.contains("gtk-theme='adw-gtk3-dark'\n"));
        assert!(dconf_mocha.contains("icon-theme='Papirus-Dark'\n"));
        let files_mocha = render_templates_to_cache(&mocha, None, &[], &out_dir)?;
        assert_eq!(files_mocha.len(), THEME_OUTPUTS.len());
        check_icons(&mocha)?;
        assert!(!out_dir.join("gtk.css").exists());

        // Stage 2: Transition `catppuccin-mocha` -> `catppuccin-latte` (Light)
        let latte = SemanticPalette::load_preset("catppuccin-latte", &[], PolarityPolicy::Auto)?;
        assert_eq!(latte.polarity, ThemePolarity::Light);
        assert!(!latte.to_gpu_uniforms().is_dark);
        let dconf_latte = build_dconf_interface_payload(&latte);
        assert!(dconf_latte.contains("color-scheme='prefer-light'\n"));
        assert!(dconf_latte.contains("gtk-theme='adw-gtk3'\n"));
        assert!(dconf_latte.contains("icon-theme='Papirus-Light'\n"));
        assert!(!dconf_latte.contains("prefer-dark"));
        assert!(!dconf_latte.contains("adw-gtk3-dark"));

        let files_latte = render_templates_to_cache(&latte, None, &[], &out_dir)?;
        assert_eq!(files_latte.len(), THEME_OUTPUTS.len());
        check_icons(&latte)?;
        for fname in THEME_OUTPUTS {
            let content = fs::read_to_string(out_dir.join(fname))
                .map_err(|e| ThemeError::Io(e.to_string()))?;
            for mocha_token in ["1e1e2e", "cba6f7", "181825", "cdd6f4"] {
                assert!(
                    !content.to_ascii_lowercase().contains(mocha_token),
                    "residual mocha token `{mocha_token}` leaked into `{fname}` after switching to catppuccin-latte"
                );
            }
        }
        let latte_waybar = fs::read_to_string(out_dir.join("waybar.css"))
            .map_err(|e| ThemeError::Io(e.to_string()))?;
        assert!(latte_waybar.contains("@define-color bar_bg_base #f7f8fc;"));
        assert!(latte_waybar.contains("@define-color bar_fg #4c4f69;"));

        // Verify `bar_polarity = "dark"` override on Latte keeps theme Light while switching bar scrim to Dark.
        let mut latte_dark_bar = latte.clone();
        latte_dark_bar.set_bar_polarity(BarPolarity::Dark, None);
        assert_eq!(latte_dark_bar.polarity, ThemePolarity::Light);
        assert_eq!(latte_dark_bar.effective_bar_polarity(), ThemePolarity::Dark);
        let dark_bar_waybar = render_template_str(
            include_str!("../../../assets/templates/waybar.css.j2"),
            &latte_dark_bar,
            None,
        )?;
        assert!(dark_bar_waybar.contains("@define-color bar_bg_base #11111b;"));
        assert!(dark_bar_waybar.contains("@define-color bar_fg #f5f6fa;"));

        // Stage 3: Transition `catppuccin-latte` -> `dark` (Dark)
        let dark = SemanticPalette::load_preset("dark", &[], PolarityPolicy::Auto)?;
        assert_eq!(dark.polarity, ThemePolarity::Dark);
        assert!(dark.to_gpu_uniforms().is_dark);
        let dconf_dark = build_dconf_interface_payload(&dark);
        assert!(dconf_dark.contains("color-scheme='prefer-dark'\n"));
        assert!(dconf_dark.contains("gtk-theme='adw-gtk3-dark'\n"));
        assert!(dconf_dark.contains("icon-theme='Papirus-Dark'\n"));
        assert!(!dconf_dark.contains("prefer-light"));

        let files_dark = render_templates_to_cache(&dark, None, &[], &out_dir)?;
        assert_eq!(files_dark.len(), THEME_OUTPUTS.len());
        for fname in THEME_OUTPUTS {
            let content = fs::read_to_string(out_dir.join(fname))
                .map_err(|e| ThemeError::Io(e.to_string()))?;
            for stale_token in ["eff1f5", "8839ef", "dce0e8", "4c4f69", "1e1e2e", "cba6f7"] {
                assert!(
                    !content.to_ascii_lowercase().contains(stale_token),
                    "residual token `{stale_token}` leaked into `{fname}` after switching to dark"
                );
            }
        }
        let dark_gtk3 = fs::read_to_string(out_dir.join("gtk3.css"))
            .map_err(|e| ThemeError::Io(e.to_string()))?;
        assert!(dark_gtk3.contains(&format!(
            "@define-color window_bg_color {};",
            dark.colors.bg_base.hex()
        )));
        assert!(dark_gtk3.contains(&format!(
            "@define-color accent_bg_color {};",
            dark.colors.accent_primary.hex()
        )));

        // Ensure zero `.tmp.` staging files remain in the cache output directory.
        for entry in fs::read_dir(&out_dir)
            .map_err(|e| ThemeError::Io(e.to_string()))?
            .flatten()
        {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            assert!(!s.contains(".tmp."), "leaked staging file `{s}`");
        }

        let _ = fs::remove_dir_all(&out_dir);
        Ok(())
    }

    #[test]
    fn blake3_palette_cache_persists_atomically_and_hits_on_second_call() -> Result<(), ThemeError>
    {
        let tmp = unique_temp_dir("blake3-cache");
        let wall_path = tmp.join("wall.png");
        let cache_dir = tmp.join("palettes");

        let img = make_duotone_image(320, 200, [24, 32, 64], [122, 162, 247], false);
        img.save(&wall_path)
            .map_err(|e| ThemeError::Io(e.to_string()))?;

        let (first_pal, first_hit) =
            extract_palette_cached(&wall_path, PolarityPolicy::Auto, &cache_dir)?;
        assert!(!first_hit);

        let (second_pal, second_hit) =
            extract_palette_cached(&wall_path, PolarityPolicy::Auto, &cache_dir)?;
        assert!(second_hit);
        assert_eq!(first_pal.colors, second_pal.colors);
        assert_eq!(first_pal.ansi, second_pal.ansi);

        let _ = fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[test]
    fn minijinja_autoescape_disabled_and_color_filters_render_atomically() -> Result<(), ThemeError>
    {
        let mut pal = SemanticPalette::load_preset("tokyo-night", &[], PolarityPolicy::Auto)?;
        pal.colors.bg_base = RgbColor::new(26, 27, 38);
        pal.colors.accent_primary = RgbColor::new(122, 162, 247);

        let snippet = r#"window#waybar > box[data-theme="{{ theme_name }}"] {
  hex: {{ colors.accent_primary.hex }};
  strip: {{ colors.accent_primary.hex_strip }};
  rgb: {{ colors.accent_primary.rgb }};
  csv: {{ colors.accent_primary.rgb_csv }};
  alpha: {{ colors.bg_base | alpha(0.85) }};
  lighter: {{ colors.accent_primary | lighten(0.08) }};
  darker: {{ (colors.accent_primary | darken(0.08)).hex }};
}"#;

        let rendered = render_template_str(snippet, &pal, None)?;
        // `>` and `"` MUST NOT be mangled into `&gt;` or `&quot;`!
        assert!(rendered.contains(r#"window#waybar > box[data-theme="tokyo-night"]"#));
        assert!(!rendered.contains("&gt;"));
        assert!(!rendered.contains("&quot;"));
        assert!(rendered.contains("hex: #7aa2f7;"));
        assert!(rendered.contains("strip: 7aa2f7;"));
        assert!(rendered.contains("rgb: rgb(122, 162, 247);"));
        assert!(rendered.contains("csv: 122, 162, 247;"));
        assert!(rendered.contains("alpha: rgba(26, 27, 38, 0.85);"));

        let out_dir = unique_temp_dir("rendered-theme");
        let files = render_templates_to_cache(&pal, None, &[], &out_dir)?;
        assert_eq!(files.len(), THEME_OUTPUTS.len());
        assert!(!out_dir.join("rofi.rasi").exists());
        assert!(!out_dir.join("foot.ini").exists());
        for expected in THEME_OUTPUTS {
            let p = out_dir.join(expected);
            assert!(p.is_file(), "missing rendered file `{}`", p.display());
            let body = fs::read_to_string(&p).map_err(|e| ThemeError::Io(e.to_string()))?;
            assert!(!body.is_empty());
            assert!(!body.contains("&gt;"));
        }

        let waybar_body = fs::read_to_string(out_dir.join("waybar.css"))
            .map_err(|e| ThemeError::Io(e.to_string()))?;
        assert!(waybar_body.contains("@define-color bar_bg rgba("));
        assert!(waybar_body.contains("@define-color bar_fg #"));
        assert!(waybar_body.contains("window#waybar.soopr-left #workspaces button"));
        assert!(waybar_body.contains("window#waybar.soopr-left #custom-clipboard"));

        let swaync_body = fs::read_to_string(out_dir.join("swaync.css"))
            .map_err(|e| ThemeError::Io(e.to_string()))?;
        assert!(swaync_body.contains("@define-color cc_panel_bg rgba("));
        assert!(swaync_body.contains(".control-center"));

        let _ = fs::remove_dir_all(&out_dir);
        Ok(())
    }

    #[test]
    fn adaptive_bar_bg_alpha_matches_three_luminance_regimes_and_top_strip_sampling()
    -> Result<(), ThemeError> {
        let dark_scrim = SemanticPalette::CANONICAL_DARK_BAR_SCRIM;
        let light_scrim = SemanticPalette::CANONICAL_LIGHT_BAR_BG;

        // 1. Direct nonlinear sRGB formula verification across Dark & Light top-strip regimes:
        let alpha_pitch_black = compute_bar_bg_alpha(0.0, ThemePolarity::Dark, dark_scrim);
        assert!(
            (alpha_pitch_black - 0.07).abs() < 1e-5,
            "Y_top = 0.00 must clamp to 0.07 without pole inversion, got {alpha_pitch_black}"
        );

        let alpha_night = compute_bar_bg_alpha(0.02, ThemePolarity::Dark, dark_scrim);
        assert!(
            (alpha_night - 0.07).abs() < 1e-5,
            "expected 0.07 for Y_top = 0.02, got {alpha_night}"
        );

        let alpha_dusk = compute_bar_bg_alpha(0.19, ThemePolarity::Dark, dark_scrim);
        assert!(
            (0.11..=0.18).contains(&alpha_dusk),
            "expected ~0.13 for dusk Y_top = 0.19, got {alpha_dusk}"
        );

        let alpha_clouds = compute_bar_bg_alpha(0.65, ThemePolarity::Dark, dark_scrim);
        assert!(
            (0.50..=0.58).contains(&alpha_clouds),
            "expected ~0.54 for bright clouds Y_top = 0.65, got {alpha_clouds}"
        );

        // Light bar polarity works inversely (low alpha on bright wallpaper, high alpha on dark wallpaper):
        let light_on_snow = compute_bar_bg_alpha(1.0, ThemePolarity::Light, light_scrim);
        let light_on_night = compute_bar_bg_alpha(0.02, ThemePolarity::Light, light_scrim);
        assert!((light_on_snow - 0.10).abs() < 1e-5);
        assert!((0.76..=0.90).contains(&light_on_night));

        // 2. End-to-end top-strip image sampling verification:
        // Build an image with a bright sky top strip (`sRGB(212, 212, 212)` -> linear Y ≈ 0.651)
        // over a dark mountain/sea body (`sRGB(20, 24, 34)`), verifying only the top ~5.5% strip
        // drives `bar_bg_alpha` even when the overall wallpaper polarity is Dark!
        let mut sky_over_dark = RgbImage::new(256, 256);
        for y in 0..256 {
            let px = if y < 20 {
                Rgb([212, 212, 212])
            } else {
                Rgb([20, 24, 34])
            };
            for x in 0..256 {
                sky_over_dark.put_pixel(x, y, px);
            }
        }
        let pal_bright_top = extract_palette_from_rgb_image(
            sky_over_dark,
            "bright-top-dark-body",
            PolarityPolicy::Auto,
        )?;
        assert_eq!(pal_bright_top.polarity, ThemePolarity::Dark);
        assert!(
            (0.62..=0.68).contains(&pal_bright_top.top_luminance_y),
            "expected top_luminance_y ~ 0.65, got {}",
            pal_bright_top.top_luminance_y
        );
        assert!(
            (0.50..=0.60).contains(&pal_bright_top.bar_bg_alpha),
            "expected bright top strip to yield bar_bg_alpha ~ 0.54, got {}",
            pal_bright_top.bar_bg_alpha
        );

        // Conversely, a twilight sky (`sRGB(120, 120, 120)` -> linear Y ≈ 0.188) yields `~0.13`:
        let dusk_img = make_solid_image(256, 256, [120, 120, 120]);
        let pal_dusk = extract_palette_from_rgb_image(dusk_img, "dusk-sky", PolarityPolicy::Auto)?;
        assert!(
            (0.11..=0.18).contains(&pal_dusk.bar_bg_alpha),
            "expected twilight sky bar_bg_alpha ~ 0.13, got {}",
            pal_dusk.bar_bg_alpha
        );

        // And a dark night sky (`sRGB(38, 38, 38)` -> linear Y ≈ 0.0196) yields `0.07`:
        let night_img = make_solid_image(256, 256, [38, 38, 38]);
        let pal_night =
            extract_palette_from_rgb_image(night_img, "night-sky", PolarityPolicy::Auto)?;
        assert!(
            (pal_night.bar_bg_alpha - 0.07).abs() < 1e-4,
            "expected dark night sky bar_bg_alpha = 0.07, got {}",
            pal_night.bar_bg_alpha
        );

        // 3. Static TOML presets get polarity-aware defaults (`0.24` Dark, `0.82` Light):
        let dark_preset =
            SemanticPalette::load_preset("catppuccin-mocha", &[], PolarityPolicy::Auto)?;
        let light_preset =
            SemanticPalette::load_preset("catppuccin-latte", &[], PolarityPolicy::Auto)?;
        assert!((dark_preset.bar_bg_alpha - 0.24).abs() < 1e-5);
        assert!((light_preset.bar_bg_alpha - 0.82).abs() < 1e-5);

        Ok(())
    }

    #[test]
    fn sync_retry_backoff_osc_dconf_and_compositor_ipc_contract() -> Result<(), ThemeError> {
        // 1. Verify 5x retry/backoff recovers when daemon comes online on attempt 4.
        let counter = AtomicUsize::new(0);
        let retry_res = retry_with_backoff(AWWW_MAX_ATTEMPTS, Duration::from_millis(1), |n| {
            counter.store(n, Ordering::SeqCst);
            if n < 4 {
                Err("awww socket not ready")
            } else {
                Ok("applied")
            }
        });
        assert_eq!(retry_res, Ok("applied"));
        assert_eq!(counter.load(Ordering::SeqCst), 4);

        // 2. Verify dconf single-transaction INI format (`prefer-dark`/`adw-gtk3-dark` & `prefer-light`/`adw-gtk3`) and OSC payload structure.
        let pal = SemanticPalette::load_preset("catppuccin-mocha", &[], PolarityPolicy::Auto)?;
        let dconf = build_dconf_interface_payload(&pal);
        assert!(dconf.starts_with("[/]\ncolor-scheme='prefer-dark'\n"));
        assert!(dconf.contains("gtk-theme='adw-gtk3-dark'\n"));
        assert!(dconf.contains("cursor-theme='catppuccin-mocha-light-cursors'"));
        assert!(dconf.contains("cursor-size=34\n"));

        let pal_light =
            SemanticPalette::load_preset("catppuccin-latte", &[], PolarityPolicy::Auto)?;
        let dconf_light = build_dconf_interface_payload(&pal_light);
        assert!(dconf_light.contains("cursor-theme='catppuccin-latte-dark-cursors'"));
        assert!(dconf_light.starts_with("[/]\ncolor-scheme='prefer-light'\n"));
        assert!(dconf_light.contains("gtk-theme='adw-gtk3'\n"));

        let osc = String::from_utf8(build_osc_escape_payload(&pal))
            .map_err(|e| ThemeError::Io(e.to_string()))?;
        assert!(osc.contains("\x1b]10;#"));
        assert!(osc.contains("\x1b]11;#"));
        assert!(osc.contains("\x1b]12;#"));
        assert!(osc.contains("\x1b]4;0;#"));
        assert!(osc.contains("\x1b]4;15;#"));

        // 3. Verify `Request::ApplyTheme` NDJSON push over a mock `$SOOPR_SOCKET`.
        let dir = unique_temp_dir("mock-ipc");
        let sock_path = dir.join("soopr.wayland-test.sock");
        let listener = UnixListener::bind(&sock_path).map_err(|e| ThemeError::Io(e.to_string()))?;
        let expected_uniforms = pal.to_gpu_uniforms();

        let server_thread = thread::spawn(move || -> Result<Request, String> {
            let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
            let mut line = String::new();
            {
                let mut reader = BufReader::new(&mut stream);
                reader.read_line(&mut line).map_err(|e| e.to_string())?;
            }
            let req: Request = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            let reply: Reply = Ok(Response::Handled);
            let encoded = encode_ndjson_line(&reply).map_err(|e| e.to_string())?;
            stream.write_all(&encoded).map_err(|e| e.to_string())?;
            Ok(req)
        });

        push_theme_to_compositor(&expected_uniforms, Some(&sock_path))?;
        let received = server_thread
            .join()
            .map_err(|_| ThemeError::Ipc(String::from("mock server panicked")))?
            .map_err(ThemeError::Ipc)?;
        assert_eq!(received, Request::ApplyTheme(expected_uniforms));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn bundled_wallpapers_discover_deduplicate_and_span_three_bar_alpha_regimes()
    -> Result<(), ThemeError> {
        let repo_wall_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("wallpaper");
        assert!(
            repo_wall_dir.is_dir(),
            "expected bundled wallpaper dir `{}`",
            repo_wall_dir.display()
        );

        // Passing duplicate directories must deduplicate cleanly by filename.
        let dirs = vec![repo_wall_dir.clone(), repo_wall_dir.clone()];
        let discovered = discover_wallpapers_in_dirs(&dirs);
        assert!(
            discovered.len() >= 3,
            "expected at least 3 bundled wallpapers, found {}",
            discovered.len()
        );

        // First 3 showcase wallpapers cover dark (~0.07), medium (~0.24), and bright (~0.57) sRGB top-bar regimes.
        if let (Some(w_dark), Some(w_mid), Some(w_bright)) =
            (discovered.first(), discovered.get(1), discovered.get(2))
        {
            let (_, alpha_dark) = sample_wallpaper_bar_alpha(w_dark)?;
            let (_, alpha_mid) = sample_wallpaper_bar_alpha(w_mid)?;
            let (_, alpha_bright) = sample_wallpaper_bar_alpha(w_bright)?;
            assert!(
                alpha_dark <= 0.15,
                "expected dark showcase bar_bg_alpha <= 0.15, got {alpha_dark} ({})",
                w_dark.display()
            );
            assert!(
                (0.12..=0.50).contains(&alpha_mid),
                "expected medium showcase bar_bg_alpha in [0.12, 0.50], got {alpha_mid} ({})",
                w_mid.display()
            );
            assert!(
                alpha_bright >= 0.48 && alpha_dark < alpha_mid && alpha_mid < alpha_bright,
                "expected bright showcase bar_bg_alpha >= 0.48 with monotonic dark < mid < bright, got ({alpha_dark}, {alpha_mid}, {alpha_bright})"
            );

            if let Some(stem) = w_dark.file_stem() {
                let resolved = resolve_wallpaper_reference(std::path::Path::new(stem), &dirs);
                assert_eq!(resolved.as_ref(), Some(w_dark));
            }
        }

        Ok(())
    }

    #[test]
    fn rt03_dconf_theme_names_are_sanitized_and_cursor_size_clamped() {
        let hostile = String::from(
            "A';\n[/org/gnome/desktop/interface/]\\n[org/gnome/desktop/peripherals/mouse\ncursor-size=4294967295",
        );
        let sanitized = sanitize_dconf_theme_name(&hostile);
        assert!(sanitized.len() <= 64);
        assert!(!sanitized.contains('\n'));
        assert!(!sanitized.contains('\''));
        assert!(!sanitized.contains('['));
        assert!(!sanitized.contains('\\'));

        let mut palette = match extract_palette_from_rgb_image(
            make_solid_image(64, 64, [16, 18, 24]),
            "rt03",
            PolarityPolicy::Auto,
        ) {
            Ok(p) => p,
            Err(err) => panic!("solid palette extraction failed: {err}"),
        };
        palette.gtk.cursor_size = 4294967295;
        let payload = build_dconf_interface_payload(&palette);
        assert!(payload.contains("cursor-size=256"));
        assert!(!payload.contains("4294967295"));

        palette.gtk.cursor_size = 1;
        assert!(build_dconf_interface_payload(&palette).contains("cursor-size=8"));

        palette.gtk.gtk_theme = hostile.clone();
        palette.gtk.icon_theme = hostile.clone();
        palette.gtk.cursor_theme = hostile.clone();
        let payload = build_dconf_interface_payload(&palette);
        assert_eq!(payload.matches('\n').count(), 6);
        let cursor_line = payload
            .lines()
            .find(|line| line.starts_with("cursor-theme="))
            .unwrap_or_default();
        let cursor_value = cursor_line
            .trim_start_matches("cursor-theme='")
            .trim_end_matches("'");
        assert!(!cursor_value.contains('\''));
        assert!(!cursor_value.contains('\n'));
        assert!(!cursor_value.contains('['));
        assert!(!cursor_value.contains(';'));
    }

    #[test]
    fn rt04_oversized_wallpaper_is_rejected_instead_of_exhausting_memory() -> Result<(), ThemeError>
    {
        let dir = unique_temp_dir("rt04");
        let wide = dir.join("wide.png");
        let tall = dir.join("tall.png");
        make_solid_image(9000, 64, [30, 60, 90])
            .save(&wide)
            .map_err(|e| ThemeError::Io(format!("save wide: {e}")))?;
        make_solid_image(64, 9000, [30, 60, 90])
            .save(&tall)
            .map_err(|e| ThemeError::Io(format!("save tall: {e}")))?;

        let err = extract_palette_uncached(&wide, PolarityPolicy::Auto)
            .err()
            .ok_or(ThemeError::ImageDecode(String::from("wide accepted")))?;
        assert!(matches!(err, ThemeError::ImageDecode(_)));

        let err = extract_palette_uncached(&tall, PolarityPolicy::Auto)
            .err()
            .ok_or(ThemeError::ImageDecode(String::from("tall accepted")))?;
        assert!(matches!(err, ThemeError::ImageDecode(_)));

        let ok = extract_palette_uncached(&dir.join("wide.png"), PolarityPolicy::Auto);
        assert!(ok.is_err());
        let within = extract_palette_uncached(
            &{
                let p = dir.join("ok.png");
                make_solid_image(2048, 2048, [120, 30, 30])
                    .save(&p)
                    .map_err(|e| ThemeError::Io(format!("save ok: {e}")))?;
                p
            },
            PolarityPolicy::Auto,
        );
        assert!(within.is_ok());
        Ok(())
    }

    #[test]
    fn rt07_awww_argv_keeps_hostile_path_after_double_dash() {
        let hostile = std::path::Path::new("-e--namespace=wallpaper--transition-type=outside");
        let argv = awww_img_args(hostile);
        let sep = argv.iter().position(|a| a == "--").unwrap_or_default();
        assert!(sep >= 1);
        assert_eq!(argv.last(), Some(&hostile.as_os_str().to_os_string()));
        assert_eq!(argv.len(), sep + 2);
        assert_eq!(
            argv.first(),
            Some(&std::ffi::OsStr::new("img").to_os_string())
        );
        assert_eq!(sep, 5);
        assert!(
            argv.get(1..sep)
                .unwrap_or_default()
                .iter()
                .any(|a| a == "--namespace")
        );
        assert!(
            argv.get(sep + 1..)
                .unwrap_or_default()
                .iter()
                .all(|a| a.as_os_str() == hostile.as_os_str())
        );

        let dash = std::path::Path::new("-");
        let dash_argv = awww_img_args(dash);
        let dash_sep = dash_argv.iter().position(|a| a == "--").unwrap_or_default();
        assert_eq!(
            dash_argv.get(dash_sep + 1),
            Some(&std::ffi::OsStr::new("-").to_os_string())
        );

        let swww = swww_img_args(hostile);
        let swww_sep = swww.iter().position(|a| a == "--").unwrap_or_default();
        assert_eq!(swww.last(), Some(&hostile.as_os_str().to_os_string()));
        assert_eq!(swww.len(), swww_sep + 2);
        assert_eq!(swww_sep, 3);
        for args in [&argv, &swww] {
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["--transition-type", "none"])
            );
        }
        assert_eq!(argv.get(2).and_then(|s| s.to_str()), Some("wallpaper"));
        assert!(!swww.iter().any(|a| a == "--namespace"));
    }
}
