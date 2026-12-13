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

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const BUILTIN_WAYBAR_J2: &str = include_str!("../../../assets/templates/waybar.css.j2");
const BUILTIN_FUZZEL_J2: &str = include_str!("../../../assets/templates/fuzzel.ini.j2");
const BUILTIN_ROFI_J2: &str = include_str!("../../../assets/templates/rofi.rasi.j2");
const BUILTIN_KITTY_J2: &str = include_str!("../../../assets/templates/kitty.conf.j2");
const BUILTIN_MAKO_J2: &str = include_str!("../../../assets/templates/mako.conf.j2");
const BUILTIN_GTK_J2: &str = include_str!("../../../assets/templates/gtk.css.j2");

const BUILTIN_TEMPLATES: &[(&str, &str)] = &[
    ("waybar.css.j2", BUILTIN_WAYBAR_J2),
    ("fuzzel.ini.j2", BUILTIN_FUZZEL_J2),
    ("rofi.rasi.j2", BUILTIN_ROFI_J2),
    ("kitty.conf.j2", BUILTIN_KITTY_J2),
    ("mako.conf.j2", BUILTIN_MAKO_J2),
    ("gtk.css.j2", BUILTIN_GTK_J2),
];

/// Rich `minijinja` color object exposing `.hex`, `.hex_strip`, `.rgb`, and `.rgb_csv` while also
/// rendering directly as `#rrggbb` when piped through `lighten(...)` / `darken(...)`.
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
    let clamped = alpha.clamp(0.0, 1.0);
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
/// `alpha`, `lighten`, and `darken` perceptual color filters registered (`03_THEME_SPEC.md` §3.1).
#[must_use]
pub fn create_template_environment() -> Environment<'static> {
    let mut env = Environment::new();
    env.set_auto_escape_callback(|_| AutoEscape::None);
    env.add_filter("alpha", filter_alpha);
    env.add_filter("lighten", filter_lighten);
    env.add_filter("darken", filter_darken);
    env
}

/// Builds the full `colors` dictionary (`24` semantic tokens + `16` `ansi0..15` tokens) for `minijinja`.
#[must_use]
pub fn build_template_context(palette: &SemanticPalette, wallpaper: Option<&Path>) -> Value {
    let mut colors_map = BTreeMap::<String, Value>::new();
    for (name, rgb) in palette.colors.named_tokens() {
        colors_map.insert(name.to_owned(), Value::from_object(TemplateColor(rgb)));
    }
    for (name, rgb) in palette.ansi.named_tokens() {
        colors_map.insert(name.to_owned(), Value::from_object(TemplateColor(rgb)));
    }

    let is_dark = palette.polarity == ThemePolarity::Dark;
    let polarity_str = if is_dark { "dark" } else { "light" };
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

    context! {
        theme_name => &palette.name,
        polarity => polarity_str,
        is_dark => is_dark,
        wallpaper => wallpaper_str,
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
/// Enforces the non-destructive rule (`03_THEME_SPEC.md` §3.1.3): refuses to write into `~/.config/`.
pub fn render_templates_to_cache(
    palette: &SemanticPalette,
    wallpaper: Option<&Path>,
    template_dirs: &[PathBuf],
    output_dir: &Path,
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
            let entry =
                entry_res.map_err(|e| ThemeError::Io(format!("dir entry `{}`: {e}", dir.display())))?;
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

    let env = create_template_environment();
    let ctx = build_template_context(palette, wallpaper);
    let mut written_paths = Vec::with_capacity(templates.len());

    for (j2_name, source) in &templates {
        let out_name = j2_name.strip_suffix(".j2").unwrap_or(j2_name);
        if out_name.is_empty() || out_name.contains('/') || out_name.contains("..") {
            continue;
        }
        let rendered = env.render_str(source, &ctx).map_err(|e| {
            ThemeError::TemplateRender(format!("template `{j2_name}` render failed: {e}"))
        })?;
        let target_path = output_dir.join(out_name);
        atomic_write_file(&target_path, rendered.as_bytes())?;
        written_paths.push(target_path);
    }

    Ok(written_paths)
}
