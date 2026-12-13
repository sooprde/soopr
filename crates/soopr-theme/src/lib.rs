#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

pub mod contrast;
pub mod extract;
pub mod palette;
pub mod sync;
pub mod template;

use std::{fmt, path::PathBuf};

use serde::{Deserialize, Serialize};
use soopr_ipc::ThemeGpuUniforms;

pub use contrast::{
    ContrastGate, PolarityPolicy, RgbColor, apca_contrast_lc, cie_relative_luminance,
    detect_polarity_from_rgb_bytes, gamut_map_oklch_to_rgb, shift_oklch_lightness,
    solve_dual_contrast, wcag_contrast_ratio,
};
pub use extract::{
    PALETTE_CACHE_SCHEMA_V1, THUMB_DIM, WeightedOklchCluster, compute_cache_key_streaming,
    downscale_to_128_lanczos3, extract_dominant_oklch, extract_palette_cached,
    extract_palette_from_rgb_image, extract_palette_uncached, extract_weighted_clusters,
};
pub use palette::{AnsiColors, GtkThemeSettings, SemanticColors, SemanticPalette};
pub use sync::{
    AWWW_MAX_ATTEMPTS, AWWW_RETRY_DELAY, SyncReport, WAYBAR_MIN_UPTIME_MS,
    broadcast_osc_to_user_ptys, build_dconf_interface_payload, build_osc_escape_payload,
    orchestrate_live_sync, push_theme_to_compositor, resolve_compositor_socket,
    retry_with_backoff, sync_gtk_dconf_atomic, sync_wallpaper_awww,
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
                write!(f, "invalid polarity policy `{raw}` (expected auto, dark, or light)")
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
    pub cache_hit: bool,
    pub elapsed_us: u64,
    pub rendered_files: usize,
    pub compositor_updated: bool,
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

/// Returns ordered preset theme search directories (`~/.config/soopr/themes`, `/usr/share/soopr/themes`).
#[must_use]
pub fn default_preset_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(2);
    if let Some(cfg) = default_user_config_root() {
        dirs.push(cfg.join("soopr").join("themes"));
    }
    dirs.push(PathBuf::from("/usr/share/soopr/themes"));
    dirs
}

/// Returns ordered template override directories (`/usr/share/soopr/templates`, then `~/.config/soopr/templates` highest precedence).
#[must_use]
pub fn default_template_search_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/usr/share/soopr/templates")];
    if let Some(cfg) = default_user_config_root() {
        dirs.push(cfg.join("soopr").join("templates"));
    }
    dirs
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
        AWWW_MAX_ATTEMPTS, ContrastGate, PolarityPolicy, RgbColor, SemanticPalette, ThemeError,
        ThemePolarity, apca_contrast_lc, build_dconf_interface_payload, build_osc_escape_payload,
        extract_palette_cached, extract_palette_from_rgb_image, push_theme_to_compositor,
        render_template_str, render_templates_to_cache, retry_with_backoff, wcag_contrast_ratio,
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

    fn make_duotone_image(w: u32, h: u32, left: [u8; 3], right: [u8; 3], checker: bool) -> RgbImage {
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

    fn assert_palette_passes_all_dual_gates(pal: &SemanticPalette, case_label: &str) {
        assert_eq!(
            pal.colors.named_tokens().len(),
            SemanticPalette::SEMANTIC_TOKEN_COUNT
        );
        assert_eq!(
            pal.ansi.as_array().len(),
            SemanticPalette::ANSI_COLOR_COUNT
        );

        let bg_base = pal.colors.bg_base;
        let bg_s0 = pal.colors.bg_surface0;

        // 1. Primary body & terminal text: WCAG >= 4.5 on bg_base & bg_surface0, APCA 75 <= |Lc| <= 92 on bg_base, |Lc| >= 60 on bg_surface0.
        let cr_fg_base = wcag_contrast_ratio(pal.colors.fg_primary, bg_base);
        let cr_fg_s0 = wcag_contrast_ratio(pal.colors.fg_primary, bg_s0);
        let lc_fg_base = apca_contrast_lc(pal.colors.fg_primary, bg_base).abs();
        let lc_fg_s0 = apca_contrast_lc(pal.colors.fg_primary, bg_s0).abs();

        assert!(
            cr_fg_base >= 4.5,
            "[{case_label}] fg_primary vs bg_base WCAG {cr_fg_base:.2} < 4.5"
        );
        assert!(
            cr_fg_s0 >= 4.5,
            "[{case_label}] fg_primary vs bg_surface0 WCAG {cr_fg_s0:.2} < 4.5"
        );
        assert!(
            (75.0..=92.0).contains(&lc_fg_base),
            "[{case_label}] fg_primary vs bg_base APCA |Lc| {lc_fg_base:.2} outside [75, 92]"
        );
        assert!(
            lc_fg_s0 >= 60.0,
            "[{case_label}] fg_primary vs bg_surface0 APCA |Lc| {lc_fg_s0:.2} < 60"
        );

        // 2. Secondary UI text & primary/secondary accents: WCAG >= 4.5 and |Lc| >= 60 across bg_base & bg_surface0.
        for (tok_name, fg_col) in [
            ("fg_secondary", pal.colors.fg_secondary),
            ("fg_muted", pal.colors.fg_muted),
            ("accent_primary", pal.colors.accent_primary),
            ("accent_secondary", pal.colors.accent_secondary),
            ("status_ok", pal.colors.status_ok),
            ("status_warn", pal.colors.status_warn),
            ("status_error", pal.colors.status_error),
            ("status_info", pal.colors.status_info),
        ] {
            assert!(
                ContrastGate::UI_AND_ANSI.is_satisfied(fg_col, bg_base, Some(bg_s0)),
                "[{case_label}] {tok_name} ({fg_col}) failed dual gate against bg_base ({bg_base}) / bg_surface0 ({bg_s0}): CR=({:.2}, {:.2}), |Lc|=({:.2}, {:.2})",
                wcag_contrast_ratio(fg_col, bg_base),
                wcag_contrast_ratio(fg_col, bg_s0),
                apca_contrast_lc(fg_col, bg_base).abs(),
                apca_contrast_lc(fg_col, bg_s0).abs(),
            );
        }

        // 3. Active & urgent borders: WCAG >= 3.0 on bg_base.
        assert!(
            wcag_contrast_ratio(pal.colors.border_active, bg_base) >= 3.0,
            "[{case_label}] border_active WCAG < 3.0"
        );
        assert!(
            wcag_contrast_ratio(pal.colors.border_urgent, bg_base) >= 3.0,
            "[{case_label}] border_urgent WCAG < 3.0"
        );

        // 4. All terminal colors `ansi1..14` (and `ansi15`) must satisfy WCAG >= 4.5 and |Lc| >= 60 against bg_base & bg_surface0!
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

    #[test]
    fn twenty_extreme_palettes_pass_wcag_aa_and_apca_gates_without_hang()
    -> Result<(), ThemeError> {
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
            assert_palette_passes_all_dual_gates(&palette, label);
        }

        Ok(())
    }

    #[test]
    fn all_builtin_curated_presets_parse_and_satisfy_dual_contrast() -> Result<(), ThemeError> {
        for &preset_name in SemanticPalette::builtin_preset_names() {
            let pal = SemanticPalette::load_preset(preset_name, &[], PolarityPolicy::Auto)?;
            assert_palette_passes_all_dual_gates(&pal, preset_name);
        }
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
    fn minijinja_autoescape_disabled_and_color_filters_render_atomically()
    -> Result<(), ThemeError> {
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
        assert_eq!(files.len(), 6);
        for expected in [
            "waybar.css",
            "fuzzel.ini",
            "rofi.rasi",
            "kitty.conf",
            "mako.conf",
            "gtk.css",
        ] {
            let p = out_dir.join(expected);
            assert!(p.is_file(), "missing rendered file `{}`", p.display());
            let body = fs::read_to_string(&p).map_err(|e| ThemeError::Io(e.to_string()))?;
            assert!(!body.is_empty());
            assert!(!body.contains("&gt;"));
        }

        let _ = fs::remove_dir_all(&out_dir);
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

        // 2. Verify dconf single-transaction INI format and OSC payload structure.
        let pal = SemanticPalette::load_preset("catppuccin-mocha", &[], PolarityPolicy::Auto)?;
        let dconf = build_dconf_interface_payload(&pal);
        assert!(dconf.starts_with("[/]\ncolor-scheme='prefer-dark'\n"));
        assert!(dconf.contains("gtk-theme='Adwaita-dark'\n"));
        assert!(dconf.contains("cursor-size=24\n"));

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
        let listener =
            UnixListener::bind(&sock_path).map_err(|e| ThemeError::Io(e.to_string()))?;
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
}
