use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use minijinja::{
    AutoEscape, Environment, Error as JinjaError, ErrorKind as JinjaErrorKind, Value, context,
    value::{Enumerator, Object},
};

use crate::{
    ThemeError, ThemePolarity,
    contrast::{RgbColor, shift_oklch_lightness},
    default_user_config_root,
    palette::SemanticPalette,
};

const WAYBAR_ICONS: [(&str, &str); 4] = [
    ("power", r#"<path d="M12 2V11 M6.5 5.5a9 9 0 1 0 11 0"/>"#),
    (
        "minimized",
        r#"<path d="M3 9V3H9 M15 3H21V9 M21 3L14 10 M21 15V21H15 M9 21H3V15 M3 21L10 14"/>"#,
    ),
    (
        "ws-tiling",
        r#"<rect x="3" y="3" width="7.5" height="18" rx="2.2"/>
<rect x="13.5" y="3" width="7.5" height="7.5" rx="2.2"/>
<rect x="13.5" y="13.5" width="7.5" height="7.5" rx="2.2"/>"#,
    ),
    (
        "ws-floating",
        r#"<path d="M9.5 19.5H5.5A2.5 2.5 0 0 1 3 17V6.5A2.5 2.5 0 0 1 5.5 4H18.5A2.5 2.5 0 0 1 21 6.5V9.5"/>
<rect x="12" y="12.5" width="9" height="7" rx="2"/>"#,
    ),
];

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const BUILTIN_WAYBAR_J2: &str = include_str!("../../../assets/templates/waybar.css.j2");
const BUILTIN_SWAYNC_J2: &str = include_str!("../../../assets/templates/swaync.css.j2");
const BUILTIN_FUZZEL_J2: &str = include_str!("../../../assets/templates/fuzzel.ini.j2");
const BUILTIN_KITTY_J2: &str = include_str!("../../../assets/templates/kitty.conf.j2");
const BUILTIN_MAKO_J2: &str = include_str!("../../../assets/templates/mako.conf.j2");
const BUILTIN_GTK3_J2: &str = include_str!("../../../assets/templates/gtk3.css.j2");
const BUILTIN_HYPRLOCK_J2: &str = include_str!("../../../assets/templates/hyprlock.conf.j2");
const BUILTIN_GTK4_J2: &str = include_str!("../../../assets/templates/gtk4.css.j2");

const BUILTIN_TEMPLATES: &[(&str, &str)] = &[
    ("waybar.css.j2", BUILTIN_WAYBAR_J2),
    ("swaync.css.j2", BUILTIN_SWAYNC_J2),
    ("fuzzel.ini.j2", BUILTIN_FUZZEL_J2),
    ("kitty.conf.j2", BUILTIN_KITTY_J2),
    ("mako.conf.j2", BUILTIN_MAKO_J2),
    ("gtk3.css.j2", BUILTIN_GTK3_J2),
    ("gtk4.css.j2", BUILTIN_GTK4_J2),
];

/// Rich `minijinja` color object exposing `.hex`, `.hex_strip`, `.rgb`, and `.rgb_csv` while also
/// rendering directly as `#rrggbb` when piped through `alpha(...)`, `hex_rgba(...)`, `lighten(...)`, or `darken(...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemplateColor(pub RgbColor);

impl Object for TemplateColor {
    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        match key.as_str()? {
            "hex" => Some(Value::from(self.0.hex())),
            "hex_strip" => Some(Value::from(self.0.hex_strip())),
            "rgb" => Some(Value::from(self.0.rgb_css())),
            "rgb_csv" => Some(Value::from(self.0.rgb_csv())),
            "r" => Some(Value::from(self.0.r)),
            "g" => Some(Value::from(self.0.g)),
            "b" => Some(Value::from(self.0.b)),
            _ => None,
        }
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Str(&["hex", "hex_strip", "rgb", "rgb_csv", "r", "g", "b"])
    }

    fn render(self: &Arc<Self>, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.hex())
    }
}

fn extract_rgb_from_value(val: &Value) -> Result<RgbColor, JinjaError> {
    if let Some(obj) = val.downcast_object_ref::<TemplateColor>() {
        return Ok(obj.0);
    }
    if let Some(raw_str) = val.as_str() {
        return RgbColor::parse_hex(raw_str).map_err(|e| {
            JinjaError::new(
                JinjaErrorKind::InvalidOperation,
                format!("invalid color string `{raw_str}`: {e}"),
            )
        });
    }
    if let Ok(hex_attr) = val.get_attr("hex")
        && let Some(hex_str) = hex_attr.as_str()
    {
        return RgbColor::parse_hex(hex_str).map_err(|e| {
            JinjaError::new(
                JinjaErrorKind::InvalidOperation,
                format!("invalid color object hex `{hex_str}`: {e}"),
            )
        });
    }
    Err(JinjaError::new(
        JinjaErrorKind::InvalidOperation,
        "expected a theme color object or `#rrggbb` string",
    ))
}

fn format_alpha_clean(alpha: f64) -> String {
    let clamped = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let fixed = format!("{clamped:.4}");
    let trimmed = fixed.trim_end_matches('0');
    if trimmed.ends_with('.') {
        format!("{trimmed}0")
    } else {
        trimmed.to_owned()
    }
}

fn filter_alpha(val: Value, alpha: f64) -> Result<String, JinjaError> {
    let rgb = extract_rgb_from_value(&val)?;
    let a_str = format_alpha_clean(alpha);
    Ok(format!("rgba({}, {}, {}, {})", rgb.r, rgb.g, rgb.b, a_str))
}

fn filter_hex_rgba(val: Value, alpha: f64) -> Result<String, JinjaError> {
    let rgb = extract_rgb_from_value(&val)?;
    let clamped = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    Ok(rgb.hex_rgba(clamped as f32))
}

fn filter_lighten(val: Value, delta: f64) -> Result<Value, JinjaError> {
    let rgb = extract_rgb_from_value(&val)?;
    let shifted = shift_oklch_lightness(rgb, (delta as f32).abs());
    Ok(Value::from_object(TemplateColor(shifted)))
}

fn filter_darken(val: Value, delta: f64) -> Result<Value, JinjaError> {
    let rgb = extract_rgb_from_value(&val)?;
    let shifted = shift_oklch_lightness(rgb, -(delta as f32).abs());
    Ok(Value::from_object(TemplateColor(shifted)))
}

/// Builds a `minijinja` `3.1.0` environment with `AutoEscape::None` explicitly enforced and
/// `alpha`, `hex_rgba`, `lighten`, and `darken` perceptual color filters registered (`03_THEME_SPEC.md` §3.1).
#[must_use]
pub fn create_template_environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_auto_escape_callback(|_| AutoEscape::None);
    env.add_filter("alpha", filter_alpha);
    env.add_filter("hex_rgba", filter_hex_rgba);
    env.add_filter("lighten", filter_lighten);
    env.add_filter("darken", filter_darken);
    env
}

/// Builds the full template context (`colors` role-tiered tokens + `ansi0..15`, `is_dark` / `is_light`,
/// bidirectional `bar_bg` / `bar_fg`, Control Center glass tokens, and GPU border endpoints).
#[must_use]
pub fn build_template_context(palette: &SemanticPalette, wallpaper: Option<&Path>) -> Value {
    let mut colors_map = BTreeMap::<String, Value>::new();
    for (name, rgb) in palette.colors.extended_named_tokens() {
        colors_map.insert(name.to_owned(), Value::from_object(TemplateColor(rgb)));
    }
    for (alias, rgb) in [
        ("crust", palette.colors.bg_crust),
        ("mantle", palette.colors.bg_mantle),
        ("base", palette.colors.bg_base),
        ("surface0", palette.colors.bg_surface0),
        ("surface1", palette.colors.bg_surface1),
        ("surface2", palette.colors.bg_surface2),
        ("text", palette.colors.fg_primary),
        ("subtext", palette.colors.fg_secondary),
        ("muted", palette.colors.fg_muted),
        ("accent", palette.colors.accent_primary),
        ("accent_fg", palette.colors.on_accent),
        ("danger", palette.colors.status_error),
        ("error", palette.colors.status_error),
        ("warning", palette.colors.status_warn),
        ("success", palette.colors.status_ok),
        ("info", palette.colors.status_info),
    ] {
        colors_map.insert(alias.to_owned(), Value::from_object(TemplateColor(rgb)));
    }
    for (name, rgb) in palette.ansi.named_tokens() {
        colors_map.insert(name.to_owned(), Value::from_object(TemplateColor(rgb)));
    }

    let is_dark = palette.polarity == ThemePolarity::Dark;
    let is_light = !is_dark;
    let polarity_str = if is_dark { "dark" } else { "light" };
    let eff_bar_pol = palette.effective_bar_polarity();
    let bar_is_dark = eff_bar_pol == ThemePolarity::Dark;

    let wallpaper_str = wallpaper
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| palette.wallpapers.first().cloned())
        .unwrap_or_default();

    let gtk_ctx = context! {
        gtk_theme => &palette.gtk.gtk_theme,
        icon_theme => &palette.gtk.icon_theme,
        cursor_theme => &palette.gtk.cursor_theme,
        cursor_size => palette.gtk.cursor_size,
    };

    let (bar_bg_rgb, cc_alpha_rounded) = palette.bar_surface();
    let bar_fg_rgb = palette.effective_bar_fg_rgb();
    let cc_alpha_str = format_alpha_clean(cc_alpha_rounded);
    let bar_bg_rgba = format!(
        "rgba({}, {}, {}, {})",
        bar_bg_rgb.r, bar_bg_rgb.g, bar_bg_rgb.b, cc_alpha_str
    );

    let cc_bg_rgb = palette.glass.cc_bg;
    let cc_bg_rgba = format!(
        "rgba({}, {}, {}, {})",
        cc_bg_rgb.r, cc_bg_rgb.g, cc_bg_rgb.b, cc_alpha_str
    );

    let cc_card_alpha_raw =
        if palette.glass.cc_card_bg_alpha.is_finite() && palette.glass.cc_card_bg_alpha > 0.0 {
            palette.glass.cc_card_bg_alpha.clamp(0.0, 1.0)
        } else if is_light {
            0.45
        } else {
            0.08
        };
    let cc_card_alpha_rounded = (f64::from(cc_card_alpha_raw) * 10_000.0).round() / 10_000.0;
    let cc_card_alpha_str = format_alpha_clean(cc_card_alpha_rounded);
    let cc_card_rgb = palette.glass.cc_card_bg;
    let cc_card_rgba = format!(
        "rgba({}, {}, {}, {})",
        cc_card_rgb.r, cc_card_rgb.g, cc_card_rgb.b, cc_card_alpha_str
    );

    // Wallpaper-derived ANSI red can be green or neutral. Keep failures unambiguous.
    let error = palette.colors.status_error;
    let lock_error = if error.r.saturating_sub(error.g.max(error.b)) >= 40 {
        error
    } else if is_dark {
        RgbColor::new(243, 139, 168)
    } else {
        RgbColor::new(210, 15, 57)
    };

    let adaptive = SemanticPalette::adaptive_policy(&palette.name).is_some();
    let cc_border = if adaptive {
        palette.colors.border_inactive
    } else {
        RgbColor::new(255, 255, 255)
    };
    let borders_ctx = context! {
        active_start => Value::from_object(TemplateColor(palette.borders.active_start)),
        active_end => Value::from_object(TemplateColor(palette.borders.active_end)),
        inactive_start => Value::from_object(TemplateColor(palette.borders.inactive_start)),
        inactive_end => Value::from_object(TemplateColor(palette.borders.inactive_end)),
        inactive_alpha => palette.borders.inactive_alpha,
        angle_deg => palette.borders.angle_deg,
    };

    context! {
        theme_name => &palette.name,
        polarity => polarity_str,
        is_dark => is_dark,
        is_light => is_light,
        bar_polarity => palette.bar_polarity.as_str(),
        bar_is_dark => bar_is_dark,
        wallpaper => wallpaper_str,
        top_luminance_y => palette.top_luminance_y,
        bar_bg_alpha => cc_alpha_rounded,
        bar_bg_base => Value::from_object(TemplateColor(bar_bg_rgb)),
        bar_bg => bar_bg_rgba,
        bar_fg => Value::from_object(TemplateColor(bar_fg_rgb)),
        cc_border => Value::from_object(TemplateColor(cc_border)),
        waybar_opacity => cc_alpha_rounded,
        cc_border_alpha => if is_light { 0.72 } else { 0.16 },
        lock_error => Value::from_object(TemplateColor(lock_error)),
        lock_alpha => cc_alpha_rounded,
        surface_opacity => cc_alpha_rounded,
        cc_bg_alpha => cc_alpha_rounded,
        cc_bg_base => Value::from_object(TemplateColor(cc_bg_rgb)),
        cc_bg => cc_bg_rgba,
        cc_card_bg_alpha => cc_card_alpha_rounded,
        cc_card_bg_base => Value::from_object(TemplateColor(cc_card_rgb)),
        cc_card_bg => cc_card_rgba,
        borders => borders_ctx,
        gtk => gtk_ctx,
        colors => colors_map,
    }
}

/// Renders an in-memory template string against `palette` with HTML autoescape disabled.
pub fn render_template_str(
    template_source: &str,
    palette: &SemanticPalette,
    wallpaper: Option<&Path>,
) -> Result<String, ThemeError> {
    let env = create_template_environment();
    let ctx = build_template_context(palette, wallpaper);
    env.render_str(template_source, ctx)
        .map_err(|e| ThemeError::TemplateRender(e.to_string()))
}

/// Atomically writes `contents` to `final_path` via `.<name>.tmp.<pid>.<seq>` -> `sync_data()` -> `rename()`.
///
/// Prevents Waybar, Kitty, or Fuzzel inotify watchers from ever observing a truncated 0-byte file.
pub fn atomic_write_file(final_path: &Path, contents: &[u8]) -> Result<(), ThemeError> {
    let parent = final_path.parent().ok_or_else(|| {
        ThemeError::Io(format!(
            "target path `{}` has no parent directory",
            final_path.display()
        ))
    })?;
    fs::create_dir_all(parent)
        .map_err(|e| ThemeError::Io(format!("create_dir_all `{}`: {e}", parent.display())))?;

    let file_name = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let pid = std::process::id();
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_data()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(ThemeError::Io(format!(
            "atomic staging `{}` failed: {err}",
            tmp_path.display()
        )));
    }

    if let Err(err) = fs::rename(&tmp_path, final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ThemeError::Io(format!(
            "atomic rename `{}` -> `{}` failed: {err}",
            tmp_path.display(),
            final_path.display()
        )));
    }

    Ok(())
}

/// Renders all `.j2` templates (merging built-in defaults, `/usr/share/soopr/templates/*.j2`, and
/// `~/.config/soopr/templates/*.j2`) atomically into `output_dir` (`~/.cache/soopr/theme/`).
///
/// Returns the standalone theme files. Hyprlock reads a separate variables
/// include from its bootstrap configuration when the next session locks.
///
/// Enforces the non-destructive rule (`03_THEME_SPEC.md` §3.1.3): refuses to write into `~/.config/`.
pub fn render_templates_to_cache(
    palette: &SemanticPalette,
    wallpaper: Option<&Path>,
    template_dirs: &[PathBuf],
    output_dir: &Path,
) -> Result<Vec<PathBuf>, ThemeError> {
    render_panel_templates(palette, wallpaper, template_dirs, output_dir, false, 1.0)
}

/// Generate orientation-specific CSS in the same atomic write as its colors.
/// GTK tooltip windows are separate toplevels and cannot inherit the bar class.
pub fn render_panel_templates(
    palette: &SemanticPalette,
    wallpaper: Option<&Path>,
    template_dirs: &[PathBuf],
    output_dir: &Path,
    left: bool,
    motion_scale: f64,
) -> Result<Vec<PathBuf>, ThemeError> {
    if let Some(cfg_root) = default_user_config_root()
        && output_dir.starts_with(&cfg_root)
    {
        return Err(ThemeError::UnsafeOutputDirectory(
            output_dir.display().to_string(),
        ));
    }

    let mut templates = BTreeMap::<String, String>::new();
    for &(file_name, src) in BUILTIN_TEMPLATES {
        templates.insert(file_name.to_owned(), src.to_owned());
    }

    // Later directories in `template_dirs` override earlier ones (e.g. `/usr/share/...` then `~/.config/...`).
    for dir in template_dirs {
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(dir)
            .map_err(|e| ThemeError::Io(format!("read_dir `{}`: {e}", dir.display())))?;
        for entry_res in entries {
            let entry = entry_res
                .map_err(|e| ThemeError::Io(format!("dir entry `{}`: {e}", dir.display())))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !fname.ends_with(".j2") {
                continue;
            }
            let content = fs::read_to_string(&path)
                .map_err(|e| ThemeError::Io(format!("read `{}`: {e}", path.display())))?;
            templates.insert(fname.to_owned(), content);
        }
    }

    // Clean up legacy monolithic `gtk.css` in cache if superseded by `gtk3.css` + `gtk4.css`.
    if !templates.contains_key("gtk.css.j2") {
        let legacy_gtk = output_dir.join("gtk.css");
        if legacy_gtk.is_file() {
            let _ = fs::remove_file(legacy_gtk);
        }
    }

    let env = create_template_environment();
    let ctx = build_template_context(palette, wallpaper);
    // This is an include for the managed lock layout, not a standalone
    // application theme. Respect the same system/user override precedence.
    let lock_override = templates.remove("hyprlock.conf.j2");
    let lock = env
        .render_str(
            lock_override.as_deref().unwrap_or(BUILTIN_HYPRLOCK_J2),
            &ctx,
        )
        .map_err(|e| ThemeError::TemplateRender(format!("hyprlock variables: {e}")))?;
    atomic_write_file(&output_dir.join("hyprlock.conf"), lock.as_bytes())?;

    // Publish dependencies before Waybar observes the stylesheet rename.
    atomic_write_file(
        &output_dir.join("icons/soopr.svg"),
        crate::soopr_logo_svg(palette.colors.fg_primary).as_bytes(),
    )?;
    // Older GTK 3 agents request this stock name, absent from modern Adwaita.
    // Supply a last-resort hicolor icon only to the soopr session.
    let accent = palette.colors.accent_primary.hex();
    let auth = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48" viewBox="0 0 48 48">
<g fill="none" stroke="{accent}" stroke-width="3.5" stroke-linecap="round">
<rect x="8" y="20" width="32" height="24" rx="6"/>
<path d="M14 20v-6a10 10 0 0 1 20 0v6M24 30v5"/>
</g></svg>"#
    );
    atomic_write_file(
        &output_dir.join("icons/hicolor/scalable/status/gtk-dialog-authentication.svg"),
        auth.as_bytes(),
    )?;
    let fg = palette.effective_bar_fg_rgb().hex();
    for (name, shapes) in WAYBAR_ICONS {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{fg}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
{shapes}
</svg>
"#
        );
        atomic_write_file(
            &output_dir.join(format!("icons/{name}.svg")),
            svg.as_bytes(),
        )?;
    }

    let mut written_paths = Vec::with_capacity(templates.len());

    for (j2_name, source) in &templates {
        let out_name = j2_name.strip_suffix(".j2").unwrap_or(j2_name);
        if out_name.is_empty() || out_name.contains('/') || out_name.contains("..") {
            continue;
        }
        let mut rendered = env.render_str(source, &ctx).map_err(|e| {
            ThemeError::TemplateRender(format!("template `{j2_name}` render failed: {e}"))
        })?;
        if out_name == "waybar.css" {
            rendered.push_str(crate::waybar::LEFT_CSS);
            if left {
                rendered.push_str("\ntooltip.background:dir(ltr), tooltip.background:dir(rtl) { border-radius: 0 12px 12px 0; }\n");
            }
        } else if out_name == "swaync.css" {
            rendered.push_str(&format!(
                "\n.widget-buttons-grid, .control-center, .floating-notifications {{ --control-fade: {}ms; --control-press: {}ms; }}\n",
                160. * motion_scale,
                100. * motion_scale
            ));
            if left {
                rendered.push_str(include_str!("../../../defaults/swaync/left.css"));
            }
        }
        let target_path = output_dir.join(out_name);
        atomic_write_file(&target_path, rendered.as_bytes())?;
        written_paths.push(target_path);
    }

    // Bootstrap the native tint even before the daemon sends ApplyTheme.
    let uniforms = serde_json::to_vec(&palette.to_gpu_uniforms())
        .map_err(|err| ThemeError::Io(err.to_string()))?;
    atomic_write_file(&output_dir.join("uniforms.json"), &uniforms)?;
    Ok(written_paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PolarityPolicy;

    #[test]
    fn center_and_popup_follow_bar_polarity_without_stock_group_paint() -> Result<(), ThemeError> {
        for &preset in SemanticPalette::curated_cycle_preset_names() {
            let mut palette = SemanticPalette::load_preset(preset, &[], PolarityPolicy::Auto)?;
            palette.set_surface_style("glass", Some(0.63));
            let css = render_template_str(BUILTIN_SWAYNC_J2, &palette, None)?;
            assert!(css.contains(&format!(
                "@define-color cc_fg {};",
                palette.effective_bar_fg_rgb().hex()
            )));
            assert!(css.contains(&format!(
                "@define-color cc_bar_bg rgba({}, 0.63);",
                palette.effective_bar_bg_rgb().rgb_csv()
            )));
            assert!(css.contains(".control-center .notification-group:focus,"));
            assert!(css.contains("background: alpha(@cc_bar_bg, 0.44);"));
            assert!(css.contains(".notification-action > button:active"));
            assert!(css.contains(".notification-row:focus-visible"));
        }
        Ok(())
    }

    #[test]
    fn lock_fields_follow_theme_and_keep_failures_red() -> Result<(), ThemeError> {
        let layout = include_str!("../../../defaults/hypr/hyprlock.conf");
        assert_eq!(layout.matches("shadow_color = $lock_shadow").count(), 2);
        assert!(layout.contains("inner_color = $lock_surface"));
        assert!(layout.contains("fail_color = $lock_fail"));
        assert!(layout.contains("Incorrect password"));
        for (preset, alpha, red) in [
            ("catppuccin-mocha", "0.55", "f38ba8"),
            ("catppuccin-latte", "0.55", "d20f39"),
        ] {
            let mut palette = SemanticPalette::load_preset(preset, &[], PolarityPolicy::Auto)?;
            palette.colors.status_error = RgbColor::new(12, 225, 120);
            let lock = render_template_str(BUILTIN_HYPRLOCK_J2, &palette, None)?;
            assert!(lock.contains(&format!("$lock_fail = rgb({red})")));
            assert!(lock.contains(&format!(
                "$lock_surface = rgba({}, {alpha})",
                palette.glass.cc_bg.rgb_csv()
            )));
            assert!(lock.contains("$lock_shadow = rgba(000000cc)"));
            palette.set_surface_style("frosted", None);
            let lock = render_template_str(BUILTIN_HYPRLOCK_J2, &palette, None)?;
            assert!(lock.contains(&format!(", {})", palette.glass.cc_bg_alpha)));
        }
        Ok(())
    }

    #[test]
    fn surface_token_overrides_wallpaper_alpha_in_every_template() -> Result<(), ThemeError> {
        for &preset in SemanticPalette::curated_cycle_preset_names() {
            let mut pal = SemanticPalette::load_preset(preset, &[], PolarityPolicy::Auto)?;
            pal.bar_bg_alpha = 0.89;
            pal.set_surface_style("frosted", Some(0.48));
            let values = render_template_str(
                "{{ surface_opacity }} {{ bar_bg_alpha }} {{ waybar_opacity }} {{ cc_bg_alpha }}",
                &pal,
                None,
            )?;
            assert_eq!(values, "0.48 0.48 0.48 0.48");
            let rgba = format!("rgba({}, 0.48)", pal.effective_bar_bg_rgb().rgb_csv());
            for source in [BUILTIN_WAYBAR_J2, BUILTIN_GTK4_J2, BUILTIN_SWAYNC_J2] {
                let css = render_template_str(source, &pal, None)?;
                assert!(css.contains(&rgba));
            }
        }
        Ok(())
    }

    #[test]
    fn surfaces_follow_style_polarity_and_override() -> Result<(), ThemeError> {
        for (preset, glass, frost, card, border) in [
            ("dark", "0.55", "0.74", "0.08", "0.16"),
            ("light", "0.55", "0.8", "0.45", "0.72"),
            ("catppuccin-mocha", "0.55", "0.74", "0.08", "0.16"),
            ("catppuccin-latte", "0.55", "0.8", "0.45", "0.72"),
        ] {
            let mut palette = SemanticPalette::load_preset(preset, &[], PolarityPolicy::Auto)?;
            assert_eq!(palette.glass.cc_bg_alpha.to_string(), glass);
            let [bg, fg] = palette
                .to_gpu_uniforms()
                .bar_colors
                .ok_or_else(|| ThemeError::PresetParse("missing bar colors".into()))?;
            assert_eq!(
                bg,
                [
                    palette.effective_bar_bg_rgb().r,
                    palette.effective_bar_bg_rgb().g,
                    palette.effective_bar_bg_rgb().b
                ]
            );
            assert_eq!(
                fg,
                [
                    palette.effective_bar_fg_rgb().r,
                    palette.effective_bar_fg_rgb().g,
                    palette.effective_bar_fg_rgb().b
                ]
            );
            let border_rgb = if SemanticPalette::adaptive_policy(preset).is_some() {
                palette.colors.border_inactive
            } else {
                RgbColor::new(255, 255, 255)
            };
            let dialogs = render_template_str(BUILTIN_GTK3_J2, &palette, None)?;
            assert!(dialogs.contains(&format!(
                "@define-color soopr_dialog_bg rgba({}, {glass});",
                palette.glass.cc_bg.rgb_csv()
            )));
            assert!(dialogs.contains(&format!(
                "@define-color accent_bg_color {};",
                palette.colors.accent_primary.hex()
            )));
            for selector in [
                "window.background",
                "dialog",
                "messagedialog",
                "box.dialog-vbox",
                "dialog entry",
                "dialog button.suggested-action",
                "dialog expander",
                "dialog label",
                "dialog image",
                "filechooser",
                "filechooserwidget",
                "filechooser box.view",
                "filechooser stack.view",
                "placessidebar",
                "treeview",
                "treeview.view",
                "scrolledwindow",
                "paned",
                "actionbar",
                "headerbar",
                "pathbar",
                "entry",
                "button",
            ] {
                assert!(dialogs.contains(selector), "GTK3 missing `{selector}`");
            }
            assert!(dialogs.contains(
                "box.dialog-vbox image {
    color: @window_fg_color;
    background: transparent;"
            ));
            let gtk = render_template_str(BUILTIN_GTK4_J2, &palette, None)?;
            for (css, tint) in [(&dialogs, "@soopr_dialog_bg"), (&gtk, "@soopr_panel_bg")] {
                let header = css
                    .split_once("headerbar, window.csd > headerbar, dialog > headerbar, .titlebar,")
                    .and_then(|(_, tail)| tail.split_once('}'))
                    .map(|(rule, _)| rule)
                    .unwrap_or_default();
                assert!(header.contains("filechooser headerbar"));
                assert!(
                    header.contains(&format!("background: {tint};"))
                        && !header.contains("transparent")
                );
                for selector in [
                    "headerbar entry",
                    "headerbar label",
                    "headerbar button.suggested-action",
                ] {
                    assert!(css.contains(selector));
                }
            }
            assert!(gtk.contains("popover > contents, popover arrow"));
            assert!(gtk.contains("popover button:hover"));
            assert!(gtk.contains("tooltip.background"));
            assert!(gtk.contains("tooltip label"));
            assert!(gtk.contains("background: @soopr_panel_bg;"));
            for selector in [
                "filechooser",
                "filechooserwidget",
                "filechooser box.view",
                "filechooser stack.view",
                "placessidebar",
                "treeview",
                "treeview.view",
                "scrolledwindow",
                "paned",
                "actionbar",
                "headerbar",
                "pathbar",
                "filechooser entry",
                "filechooser button",
            ] {
                assert!(gtk.contains(selector), "GTK4 missing `{selector}`");
            }
            for (style, opacity, expected) in [
                ("glass", None, glass),
                ("unknown", None, glass),
                ("frosted", None, frost),
                ("solid", None, "1.0"),
                ("solid", Some(0.37), "0.37"),
            ] {
                palette.set_surface_style(style, opacity);
                assert_eq!(
                    format_alpha_clean(f64::from(palette.glass.cc_bg_alpha)),
                    expected,
                    "{preset} {style}"
                );
                let rgb = palette.glass.cc_bg.rgb_csv();
                let bg = format!("rgba({rgb}, {expected})");
                let waybar = render_template_str(BUILTIN_WAYBAR_J2, &palette, None)?;
                let bar = palette.effective_bar_bg_rgb().rgb_csv();
                assert!(waybar.contains(&format!("@define-color bar_bg rgba({bar}, {expected});")));
                assert!(waybar.contains(
                    "window#waybar,\ntooltip,\ntooltip.background {\n    background: @bar_bg;"
                ));
                assert!(waybar.contains("tooltip > box,\ntooltip box,\ntooltip label,\ntooltip decoration {\n    background-color: transparent;\n    background: transparent;\n    box-shadow: none;"));
                assert!(!waybar.contains("bar_tooltip"));
                for (source, prefix) in [(BUILTIN_GTK4_J2, "soopr"), (BUILTIN_SWAYNC_J2, "cc")] {
                    let css = render_template_str(source, &palette, None)?;
                    assert!(css.contains(&format!(
                        "@define-color {prefix}_bar_bg rgba({bar}, {expected});"
                    )));
                    for (key, value) in [
                        ("panel_bg", bg.clone()),
                        ("card_bg", format!("rgba(255, 255, 255, {card})")),
                        (
                            "panel_border",
                            format!("rgba({}, {border})", border_rgb.rgb_csv()),
                        ),
                    ] {
                        assert!(css.contains(&format!("@define-color {prefix}_{key} {value};")));
                    }
                }
                let center = render_template_str(BUILTIN_SWAYNC_J2, &palette, None)?;
                let (btn_bg, btn_hover, btn_border) = if palette.polarity == ThemePolarity::Dark {
                    ("0.10", "0.17", "0.20")
                } else {
                    ("0.48", "0.64", "0.72")
                };
                assert!(center.contains(&format!(
                    "@define-color cc_button_bg rgba(255, 255, 255, {btn_bg});"
                )));
                assert!(center.contains(&format!(
                    "@define-color cc_button_hover rgba(255, 255, 255, {btn_hover});"
                )));
                assert!(center.contains(&format!(
                    "@define-color cc_button_border rgba(255, 255, 255, {btn_border});"
                )));
                assert!(center.contains(&format!(
                    "@define-color cc_button_active rgba({}, 0.88);",
                    palette.colors.accent_primary.rgb_csv()
                )));
                assert!(center.contains("border-radius: 0 0 18px 18px;"));
                let fuzzel = render_template_str(BUILTIN_FUZZEL_J2, &palette, None)?;
                let hex = palette.glass.cc_bg.hex_rgba(palette.glass.cc_bg_alpha);
                assert!(fuzzel.contains(&format!("background={hex}")));
            }
        }
        Ok(())
    }
}
