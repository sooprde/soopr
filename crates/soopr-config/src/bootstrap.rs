use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::Serialize;

use crate::schema::ConfigError;

static BOOTSTRAP_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Embedded portable default `soopr.toml` (`defaults/soopr.toml`).
pub const DEFAULT_SOOPR_TOML: &str = include_str!("../../../defaults/soopr.toml");

const DEFAULT_WAYBAR_CONFIG: &str = include_str!("../../../defaults/waybar/config.jsonc");
const DEFAULT_WAYBAR_STYLE: &str = include_str!("../../../defaults/waybar/style.css");
const DEFAULT_SWAYNC_CONFIG: &str = include_str!("../../../defaults/swaync/config.json");
const DEFAULT_SWAYNC_STYLE: &str = include_str!("../../../defaults/swaync/style.css");
const DEFAULT_GTK3_CSS: &str = include_str!("../../../defaults/gtk-3.0/gtk.css");
const DEFAULT_GTK4_CSS: &str = include_str!("../../../defaults/gtk-4.0/gtk.css");
const DEFAULT_KITTY_CONF: &str = include_str!("../../../defaults/kitty/kitty.conf");
const DEFAULT_FASTFETCH: &str = include_str!("../../../defaults/fastfetch/config.jsonc");
const DEFAULT_FISH: &str = include_str!("../../../defaults/fish/conf.d/soopr.fish");
const DEFAULT_FUZZEL_INI: &str = include_str!("../../../defaults/fuzzel/fuzzel.ini");
const DEFAULT_HYPRIDLE_CONF: &str = include_str!("../../../defaults/hypr/hypridle.conf");
const DEFAULT_HYPRLOCK_CONF: &str = include_str!("../../../defaults/hypr/hyprlock.conf");

/// Backlight device name shipped in `defaults/swaync/config.json` (AMD Radeon 780M eDP panel).
const DEFAULT_SWAYNC_BACKLIGHT_DEVICE: &str = "amdgpu_bl1";

/// Companion configs seeded on first run. `defaults/mako/config` is kept in the repo as an optional
/// legacy notification daemon config but is no longer bootstrapped (SwayNC is the default).
const COMPANION_DEFAULTS: &[(&str, &str)] = &[
    ("waybar/config.jsonc", DEFAULT_WAYBAR_CONFIG),
    ("waybar/style.css", DEFAULT_WAYBAR_STYLE),
    ("swaync/config.json", DEFAULT_SWAYNC_CONFIG),
    ("swaync/style.css", DEFAULT_SWAYNC_STYLE),
    // Only seed the soopr session. Respect existing portal/backend preferences.
    (
        "xdg-desktop-portal/soopr-portals.conf",
        include_str!("../../../packaging/soopr-portals.conf"),
    ),
    // The compositor fills this import only for the lifetime of the session.
    ("soopr/gtk-frame.css", ""),
    ("gtk-3.0/gtk.css", DEFAULT_GTK3_CSS),
    ("gtk-4.0/gtk.css", DEFAULT_GTK4_CSS),
    ("kitty/kitty.conf", DEFAULT_KITTY_CONF),
    ("fastfetch/config.jsonc", DEFAULT_FASTFETCH),
    ("fish/conf.d/soopr.fish", DEFAULT_FISH),
    ("fuzzel/fuzzel.ini", DEFAULT_FUZZEL_INI),
    ("hypr/hypridle.conf", DEFAULT_HYPRIDLE_CONF),
    ("hypr/hyprlock.conf", DEFAULT_HYPRLOCK_CONF),
];

/// Controls first-run or explicit `sooprctl init` configuration bootstrap behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootstrapOptions {
    /// Replace soopr.toml and, when included, Waybar, SwayNC and GTK defaults.
    pub force_soopr_toml: bool,
    /// Safely refresh managed defaults (`soopr.toml`, Waybar, SwayNC, GTK, Hyprlock, Kitty and Fastfetch), creating
    /// timestamped `.bak.<YYYYMMDD-HHMMSS>` backups of any modified existing files and preserving
    /// panel and shake settings, custom `[swap]`, `[[output]]` and `include` blocks from an existing `soopr.toml`.
    pub update_configs: bool,
    /// Also seed companion Wayland app configs (`waybar`, `swaync`, `kitty`, `fuzzel`, `hypridle`, `hyprlock`)
    /// preserving existing files unless covered by `force_soopr_toml` or `update_configs`.
    pub include_companions: bool,
}

impl Default for BootstrapOptions {
    fn default() -> Self {
        Self {
            force_soopr_toml: false,
            update_configs: false,
            include_companions: true,
        }
    }
}

/// Summary of files created, backed up, or preserved during configuration bootstrap.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BootstrapReport {
    pub defaults_source_dir: Option<PathBuf>,
    pub created_files: Vec<PathBuf>,
    pub backed_up_files: Vec<PathBuf>,
    pub skipped_existing: Vec<PathBuf>,
    pub theme_cache_rendered: bool,
    pub warnings: Vec<String>,
}

/// Locates the `defaults/` bundle on disk relative to the running executable (e.g.
/// `/mnt/soopr/target/release/../../defaults`) or system data prefixes (`/usr/local/share/soopr/defaults`,
/// `/usr/share/soopr/defaults`). Returns `None` when running as a standalone copied binary, in which
/// case embedded `include_str!` defaults are used seamlessly.
#[must_use]
pub fn resolve_defaults_dir() -> Option<PathBuf> {
    let mut candidates = Vec::with_capacity(8);
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        // `<prefix>/bin/<bin>` -> `<prefix>/share/soopr/defaults`
        if let Some(prefix_root) = exe_dir.parent() {
            candidates.push(prefix_root.join("share").join("soopr").join("defaults"));
        }
        // `<repo>/target/{release,debug}[/deps|/build/...]/<bin>` -> `<repo>/defaults`
        for ancestor in exe_dir.ancestors().take(7) {
            candidates.push(ancestor.join("defaults"));
        }
    }
    candidates.push(PathBuf::from("/usr/local/share/soopr/defaults"));
    candidates.push(PathBuf::from("/usr/share/soopr/defaults"));

    for dir in candidates {
        if dir.join("soopr.toml").is_file() {
            return Some(fs::canonicalize(&dir).unwrap_or(dir));
        }
    }
    None
}

/// Resolves the user's `$XDG_CONFIG_HOME` (or `~/.config`).
#[must_use]
pub fn default_xdg_config_root() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg);
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".config");
    }
    PathBuf::from("/tmp/soopr-config")
}

/// Resolves the user's `$XDG_CACHE_HOME` (or `~/.cache`).
#[must_use]
pub fn default_xdg_cache_root() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg);
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".cache");
    }
    PathBuf::from("/tmp/soopr-cache")
}

fn write_file_atomic(dest: &Path, contents: &[u8]) -> Result<(), ConfigError> {
    let parent = dest.parent().ok_or_else(|| ConfigError::Io {
        path: dest.to_path_buf(),
        message: String::from("target path has no parent directory"),
    })?;
    fs::create_dir_all(parent).map_err(|e| ConfigError::Io {
        path: parent.to_path_buf(),
        message: e.to_string(),
    })?;

    let fname = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let pid = std::process::id();
    let seq = BOOTSTRAP_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{fname}.bootstrap.{pid}.{seq}"));

    let res = (|| -> Result<(), std::io::Error> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(contents)?;
        f.sync_data()?;
        Ok(())
    })();

    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(ConfigError::Io {
            path: dest.to_path_buf(),
            message: err.to_string(),
        });
    }

    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(ConfigError::Io {
            path: dest.to_path_buf(),
            message: err.to_string(),
        });
    }
    Ok(())
}

fn read_default_asset(
    source_dir: Option<&Path>,
    rel_path: &str,
    embedded_fallback: &str,
) -> Vec<u8> {
    if let Some(dir) = source_dir {
        let disk_path = dir.join(rel_path);
        if let Ok(bytes) = fs::read(&disk_path) {
            return bytes;
        }
    }
    embedded_fallback.as_bytes().to_vec()
}

/// Returns the first (sorted) `/sys/class/backlight/*` device, if any.
fn detect_backlight_device() -> Option<String> {
    let mut names: Vec<String> = fs::read_dir("/sys/class/backlight")
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.is_empty())
        .collect();
    names.sort();
    names.into_iter().next()
}

/// Rewrites the shipped SwayNC backlight device to the host's actual panel device
/// (e.g. `intel_backlight`) so the Display slider works out of the box on non-AMD laptops.
fn adapt_swaync_backlight_device(bytes: Vec<u8>, detected: Option<&str>) -> Vec<u8> {
    let Some(device) = detected else {
        return bytes;
    };
    if device == DEFAULT_SWAYNC_BACKLIGHT_DEVICE
        || !device
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        return bytes;
    }
    match String::from_utf8(bytes) {
        Ok(text) => text
            .replace(
                &format!("\"device\": \"{DEFAULT_SWAYNC_BACKLIGHT_DEVICE}\""),
                &format!("\"device\": \"{device}\""),
            )
            .into_bytes(),
        Err(err) => err.into_bytes(),
    }
}

fn backup_timestamp_suffix() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0_u64, |d| d.as_secs());
    let days = (secs / 86_400) as i64 + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let doe = (days - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    format!("{year:04}{month:02}{day:02}-{hour:02}{min:02}{sec:02}")
}

fn backup_file_if_changed(
    dest: &Path,
    new_bytes: &[u8],
    suffix: &str,
) -> Result<Option<PathBuf>, ConfigError> {
    let Ok(existing) = fs::read(dest) else {
        return Ok(None);
    };
    if existing == new_bytes {
        return Ok(None);
    }
    let fname = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let mut bak = dest.with_file_name(format!("{fname}.bak.{suffix}"));
    if bak.exists() {
        let seq = BOOTSTRAP_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        bak = dest.with_file_name(format!("{fname}.bak.{suffix}.{seq}"));
    }
    write_file_atomic(&bak, &existing)?;
    Ok(Some(bak))
}

// Only the exact shipped table, in its original position between the two
// neighboring defaults, is distinguishable from an explicit user command.
const OLD_PICKER: &str = r#"[[bind]]
mods = ["SUPER", "SHIFT"]
key = "p"
action = { spawn = ["hyprpicker", "-a"] }

"#;

fn migrate_picker(old: &mut toml_edit::DocumentMut, defaults: &toml_edit::DocumentMut) {
    let Some(bindings) = old
        .get_mut("bind")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
    else {
        return;
    };
    let Some(stock) = defaults
        .get("bind")
        .and_then(toml_edit::Item::as_array_of_tables)
    else {
        return;
    };
    let Some(position) = stock.iter().position(|t| {
        t.get("key").and_then(toml_edit::Item::as_str) == Some("t")
            && t.to_string().contains("sooprtheme presets")
    }) else {
        return;
    };
    let Some((before, after)) = position
        .checked_sub(1)
        .and_then(|i| stock.get(i))
        .zip(stock.get(position))
    else {
        return;
    };
    let mut matches = bindings
        .iter()
        .enumerate()
        .filter(|(i, table)| {
            [table.decor().prefix(), table.decor().suffix()]
                .into_iter()
                .flatten()
                .all(|raw| raw.as_str().is_some_and(|s| s.trim().is_empty()))
                && format!("[[bind]]\n{}", table).trim() == OLD_PICKER.trim()
                && i.checked_sub(1)
                    .and_then(|n| bindings.get(n))
                    .is_some_and(|b| b.to_string() == before.to_string())
                && bindings
                    .get(i + 1)
                    .is_some_and(|b| b.to_string() == after.to_string())
        })
        .map(|(i, _)| i);
    if let (Some(index), None) = (matches.next(), matches.next()) {
        drop(matches);
        bindings.remove(index);
    }
}

// Only retire a complete stock block with all four arrow replacements.
// Included bindings contribute to ambiguity checks but are never edited.
fn migrate_focus(
    old: &mut toml_edit::DocumentMut,
    map: &crate::CompiledKeymap,
    warnings: &mut Vec<String>,
) {
    use crate::{KeyTrigger, ModifiersMask};
    use xkbcommon::xkb::Keysym;
    let count = |key: Keysym, alt| {
        map.default_press_count(
            ModifiersMask {
                logo: true,
                alt,
                ..Default::default()
            },
            KeyTrigger::Keysym(key.raw()),
        )
    };
    let Some(tables) = old
        .get_mut("bind")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
    else {
        return;
    };
    let plain = |table: &toml_edit::Table| {
        [table.decor().prefix(), table.decor().suffix()]
            .into_iter()
            .flatten()
            .all(|s| s.as_str().is_some_and(|s| s.trim().is_empty()))
    };
    let directions = [
        ("Left", "h", "left", Keysym::h),
        ("Right", "l", "right", Keysym::l),
        ("Up", "k", "up", Keysym::k),
        ("Down", "j", "down", Keysym::j),
    ];
    let stock = |key: &str, dir: &str, alt: bool| {
        let mods = if alt {
            r#""SUPER", "ALT""#
        } else {
            r#""SUPER""#
        };
        format!(
            r#"mods = [{mods}]
key = "{key}"
action = {{ focus = "{dir}" }}"#
        )
    };
    let legacy = count(Keysym::l, false) == 2;
    let lock = r#"mods = ["SUPER"]
key = "l"
action = { spawn = ["soopr-lock"] }"#;
    let position = tables
        .iter()
        .position(|t| t.to_string().trim() == stock("h", "left", false));
    if let Some(index) = position
        && index >= 4
        && count(Keysym::l, false) == 1 + usize::from(legacy)
        && count(Keysym::l, true) == usize::from(!legacy)
        && tables
            .iter()
            .take(index)
            .any(|t| plain(t) && t.to_string().trim() == lock)
        && directions
            .iter()
            .enumerate()
            .all(|(offset, (arrow, key, dir, sym))| {
                (*sym == Keysym::l || count(*sym, false) == 1)
                    && tables
                        .get(index - 4 + offset)
                        .is_some_and(|t| t.to_string().trim() == stock(arrow, dir, false))
                    && tables.get(index + offset).is_some_and(|t| {
                        plain(t) && t.to_string().trim() == stock(key, dir, *key == "l" && !legacy)
                    })
            })
    {
        for _ in directions {
            tables.remove(index);
        }
    } else if count(Keysym::l, false) > 1 {
        warnings.push("Preserved ambiguous Super+L bindings. Check Keyboard Shortcuts.".into());
    }
}

/// Keep user bindings and managed preferences during an explicit refresh.
fn merge_preserved_user_sections(
    default_bytes: Vec<u8>,
    existing_path: &Path,
    warnings: &mut Vec<String>,
) -> Vec<u8> {
    let Ok(old_raw) = fs::read_to_string(existing_path) else {
        return default_bytes;
    };
    let (Ok(mut old_doc), Some(mut default_doc)) = (
        old_raw.parse::<toml_edit::DocumentMut>(),
        std::str::from_utf8(&default_bytes)
            .ok()
            .and_then(|s| s.parse::<toml_edit::DocumentMut>().ok()),
    ) else {
        warnings.push("Could not parse configuration. Preserved soopr.toml.".into());
        return old_raw.into_bytes();
    };
    let Ok(active) = crate::load_and_validate_config(existing_path) else {
        warnings.push(
            "Could not validate the current configuration and includes. Preserved soopr.toml."
                .into(),
        );
        return old_raw.into_bytes();
    };
    migrate_focus(&mut old_doc, &active.keymap, warnings);
    migrate_picker(&mut old_doc, &default_doc);

    // Includes append binding arrays. Do not seed a second set on top of
    // an explicitly configured group that lives entirely in another file.
    for source in active.source_files.iter().skip(1) {
        let Some(doc) = fs::read_to_string(source)
            .ok()
            .and_then(|s| s.parse::<toml_edit::DocumentMut>().ok())
        else {
            warnings.push("Could not read included bindings. Preserved soopr.toml.".into());
            return old_raw.into_bytes();
        };
        for section in ["bind", "binde", "bindl", "bindel", "bindr", "bindm"] {
            if doc.contains_key(section) && !old_doc.contains_key(section) {
                default_doc.remove(section);
            }
        }
    }
    let mut kept_preferences = false;
    for section in ["bind", "binde", "bindl", "bindel", "bindr", "bindm"] {
        if let Some(bindings) = old_doc.get(section) {
            if bindings.to_string().contains("hyprpicker") {
                warnings.push(format!(
                    "Preserved a custom or ambiguous hyprpicker binding in {section}."
                ));
            }
            // Old table positions refer to a different document. Keep the
            // whole keymap together after the refreshed non-binding sections.
            let mut bindings = bindings.clone();
            if let Some(tables) = bindings.as_array_of_tables_mut() {
                for table in tables.iter_mut() {
                    table.set_position(table.position().map(|p| p.saturating_add(isize::MAX / 2)));
                }
            }
            default_doc.insert(section, bindings);
            kept_preferences = true;
        }
    }
    let mut prefix_doc = toml_edit::DocumentMut::new();
    if let Some(inc) = old_doc.get("include")
        && default_doc.get("include").is_none()
    {
        prefix_doc.insert("include", inc.clone());
    }
    let mut suffix_doc = toml_edit::DocumentMut::new();
    if let Some(outputs) = old_doc.get("output")
        && default_doc.get("output").is_none()
    {
        suffix_doc.insert("output", outputs.clone());
    }
    for (section, key) in [
        ("workspace", "default_mode"),
        ("theme", "cursor_size"),
        ("theme", "surface_style"),
        ("theme", "surface_opacity"),
        ("theme", "glass_opacity"),
        ("theme", "wallpaper_colors"),
        ("theme", "wallpaper_speed"),
        ("theme", "signin_wallpaper"),
        ("appearance", "bar_position"),
        ("animations", "duration_scale"),
        ("animations", "enabled"),
        ("input", "shake_cursor"),
        ("input", "shake_cursor_max_size"),
        ("input", "accel_speed"),
        ("input", "accel_speed_touchpad"),
        ("input", "accel_profile"),
        ("input", "accel_profile_touchpad"),
        ("input", "scroll_factor"),
        ("input", "scroll_factor_touchpad"),
        ("input", "natural_scroll"),
        ("input", "natural_scroll_touchpad"),
        ("input", "tap_to_click"),
    ] {
        if let Some(value) = old_doc.get(section).and_then(|table| table.get(key))
            && let Some(table) = default_doc.get_mut(section).and_then(|s| s.as_table_mut())
        {
            // Replacing the key itself drops its leading comments and creates
            // a spurious backup on the second refresh.
            if let Some(item) = table.get_mut(key) {
                *item = value.clone();
            } else {
                table.insert(key, value.clone());
            }
            kept_preferences = true;
        }
    }
    if let Some(swap) = old_doc.get("swap") {
        let mut swap = swap.clone();
        if let Some(table) = swap.as_table_mut() {
            table.set_position(
                default_doc
                    .get("swap")
                    .and_then(|item| item.as_table())
                    .and_then(|t| t.position()),
            );
        }
        default_doc.insert("swap", swap);
        kept_preferences = true;
    }
    if !kept_preferences && prefix_doc.is_empty() && suffix_doc.is_empty() {
        return default_bytes;
    }
    let default_raw = default_doc.to_string();
    let mut parts = Vec::with_capacity(3);
    let p_str = prefix_doc.to_string();
    if !p_str.trim().is_empty() {
        parts.push(p_str.trim().to_owned());
    }
    parts.push(default_raw.trim().to_owned());
    let s_str = suffix_doc.to_string();
    if !s_str.trim().is_empty() {
        parts.push(s_str.trim().to_owned());
    }
    let candidate = format!("{}\n", parts.join("\n\n"));
    if crate::parse_and_validate_str(&candidate, existing_path).is_ok() {
        candidate.into_bytes()
    } else {
        warnings.push("Could not validate refreshed configuration. Preserved soopr.toml.".into());
        old_raw.into_bytes()
    }
}

/// Bootstraps `soopr/soopr.toml` (plus `soopr/themes/`, `soopr/templates/`, and missing companion
/// configs when requested) inside `xdg_config_root`.
pub fn bootstrap_user_config_dir(
    xdg_config_root: &Path,
    opts: BootstrapOptions,
) -> Result<BootstrapReport, ConfigError> {
    let defaults_source_dir = resolve_defaults_dir();
    let mut report = BootstrapReport {
        defaults_source_dir: defaults_source_dir.clone(),
        ..BootstrapReport::default()
    };
    let bak_suffix = backup_timestamp_suffix();
    let replace_managed = opts.force_soopr_toml || opts.update_configs;

    let soopr_dir = xdg_config_root.join("soopr");
    for sub in [
        &soopr_dir,
        &soopr_dir.join("themes"),
        &soopr_dir.join("templates"),
    ] {
        fs::create_dir_all(sub).map_err(|e| ConfigError::Io {
            path: sub.clone(),
            message: e.to_string(),
        })?;
    }

    let main_toml = soopr_dir.join("soopr.toml");
    if main_toml.exists() && !replace_managed {
        report.skipped_existing.push(main_toml);
    } else {
        let mut bytes = read_default_asset(
            defaults_source_dir.as_deref(),
            "soopr.toml",
            DEFAULT_SOOPR_TOML,
        );
        if opts.update_configs && main_toml.exists() {
            bytes = merge_preserved_user_sections(bytes, &main_toml, &mut report.warnings);
            if let Some(bak) = backup_file_if_changed(&main_toml, &bytes, &bak_suffix)? {
                report.backed_up_files.push(bak);
                write_file_atomic(&main_toml, &bytes)?;
                report.created_files.push(main_toml);
            } else {
                report.skipped_existing.push(main_toml);
            }
        } else {
            write_file_atomic(&main_toml, &bytes)?;
            report.created_files.push(main_toml);
        }
    }

    if opts.include_companions {
        for &(rel_path, embedded_src) in COMPANION_DEFAULTS {
            let dest = xdg_config_root.join(rel_path);
            let managed = matches!(
                rel_path,
                "waybar/config.jsonc"
                    | "waybar/style.css"
                    | "swaync/config.json"
                    | "swaync/style.css"
                    | "gtk-3.0/gtk.css"
                    | "gtk-4.0/gtk.css"
                    | "hypr/hyprlock.conf"
            );
            // Migrate only the old stock command, retaining custom idle and DPMS timers.
            if opts.update_configs && rel_path == "hypr/hypridle.conf" && dest.exists() {
                if let Ok(old) = std::fs::read_to_string(&dest) {
                    let updated = old.replace(
                        "lock_cmd = pidof hyprlock || hyprlock",
                        "lock_cmd = soopr-lock",
                    );
                    if let Some(bak) =
                        backup_file_if_changed(&dest, updated.as_bytes(), &bak_suffix)?
                    {
                        report.backed_up_files.push(bak);
                        write_file_atomic(&dest, updated.as_bytes())?;
                        report.created_files.push(dest);
                        continue;
                    }
                }
                report.skipped_existing.push(dest);
                continue;
            }
            // Migrate the previous stock Fish snippet, preserving user replacements.
            let old_fish = opts.update_configs
                && rel_path == "fish/conf.d/soopr.fish"
                && std::fs::read_to_string(&dest)
                    .is_ok_and(|text| text == DEFAULT_FISH.replace("set -g fish_greeting\n", ""));
            // Only the explicit backup-producing refresh may replace personal terminal configs.
            let old_portal = opts.update_configs
                && rel_path == "xdg-desktop-portal/soopr-portals.conf"
                && std::fs::read_to_string(&dest).is_ok_and(|text| {
                    text == "[preferred]\ndefault=gtk\norg.freedesktop.impl.portal.Settings=gtk\n"
                });
            let overwrite = old_fish
                || old_portal
                || (replace_managed && managed)
                || (opts.update_configs
                    && matches!(rel_path, "kitty/kitty.conf" | "fastfetch/config.jsonc"));
            if dest.exists() && !overwrite {
                report.skipped_existing.push(dest);
            } else {
                let mut bytes =
                    read_default_asset(defaults_source_dir.as_deref(), rel_path, embedded_src);
                if rel_path == "kitty/kitty.conf" && !Path::new("/usr/bin/fish").is_file() {
                    bytes = String::from_utf8_lossy(&bytes)
                        .replace("shell /usr/bin/fish\n", "")
                        .into_bytes();
                }
                if rel_path == "swaync/config.json" {
                    bytes =
                        adapt_swaync_backlight_device(bytes, detect_backlight_device().as_deref());
                }
                if opts.update_configs && dest.exists() {
                    if let Some(bak) = backup_file_if_changed(&dest, &bytes, &bak_suffix)? {
                        report.backed_up_files.push(bak);
                        write_file_atomic(&dest, &bytes)?;
                        report.created_files.push(dest);
                    } else {
                        report.skipped_existing.push(dest);
                    }
                } else {
                    write_file_atomic(&dest, &bytes)?;
                    report.created_files.push(dest);
                }
            }
        }
    }

    Ok(report)
}

/// Derives the enclosing XDG config root from a `.../soopr/soopr.toml` path and runs [`bootstrap_user_config_dir`].
pub fn bootstrap_for_config_path(
    soopr_toml_path: &Path,
    opts: BootstrapOptions,
) -> Result<BootstrapReport, ConfigError> {
    let xdg_root = soopr_toml_path
        .parent()
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("soopr"))
        .and_then(Path::parent)
        .map_or_else(default_xdg_config_root, Path::to_path_buf);

    bootstrap_user_config_dir(&xdg_root, opts)
}

/// Ensures `~/.cache/soopr/theme/{waybar.css, kitty.conf, ...}` exists prior to launching `[autostart]`
/// clients by invoking `sooprtheme set <preset> --no-sync` (resolving sibling binary first so running
/// directly from `/mnt/soopr/target/release/sooprwm` works without `PATH` edits).
#[must_use]
pub fn ensure_initial_theme_cache_rendered(preset: &str, force: bool) -> bool {
    let theme_cache_dir = default_xdg_cache_root().join("soopr").join("theme");
    let cached = !force
        && theme_cache_dir.join("waybar.css").is_file()
        && ["power", "minimized", "ws-tiling", "ws-floating", "soopr"]
            .iter()
            .all(|name| theme_cache_dir.join(format!("icons/{name}.svg")).is_file())
        && theme_cache_dir.join("swaync.css").is_file()
        && theme_cache_dir.join("gtk3.css").is_file()
        && theme_cache_dir.join("gtk4.css").is_file()
        && theme_cache_dir.join("hyprlock.conf").is_file()
        && theme_cache_dir.join("kitty.conf").is_file();
    let initial = if force {
        None
    } else {
        crate::load_and_validate_config(&crate::default_config_path()).ok()
    };
    // Apply an offline panel change before Waybar maps. The live daemon skips
    // signaling processes that are less than 500 ms old.
    if cached {
        let left = initial
            .as_ref()
            .is_some_and(|v| v.config.appearance.bar_position == crate::BarPosition::Left);
        let generated = fs::read_to_string(default_xdg_config_root().join("waybar/config.jsonc"))
            .is_ok_and(|s| s.starts_with("// Generated by sooprtheme for the left panel."));
        if left == generated {
            return true;
        }
    }

    let sibling_bin = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("sooprtheme")))
        .filter(|p| p.is_file());
    let program = sibling_bin.unwrap_or_else(|| PathBuf::from("sooprtheme"));

    let run = |args: &[&str]| -> bool {
        Command::new(&program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|st| st.success())
    };

    // During first-session startup prefer [theme].preset over a caller's
    // fallback. An explicit init --theme still wins when forcing a render.
    if cached && run(&["reload", "--no-sync"]) {
        return true;
    }
    let preset = initial
        .as_ref()
        .map_or(preset, |v| v.config.theme.preset.as_str());
    if run(&["set", preset, "--no-sync"]) {
        return true;
    }
    if preset != "dark" {
        return run(&["set", "dark", "--no-sync"]);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{
        COMPANION_DEFAULTS, DEFAULT_GTK3_CSS, DEFAULT_GTK4_CSS, DEFAULT_SOOPR_TOML,
        DEFAULT_SWAYNC_CONFIG, DEFAULT_SWAYNC_STYLE, DEFAULT_WAYBAR_CONFIG, DEFAULT_WAYBAR_STYLE,
        adapt_swaync_backlight_device,
    };

    #[test]
    fn picker_is_unassigned_in_fresh_and_legacy_defaults() -> Result<(), crate::ConfigError> {
        for source in [DEFAULT_SOOPR_TOML, ""] {
            let cfg =
                crate::parse_and_validate_str(source, std::path::Path::new("soopr.toml"))?.config;
            assert!(
                !cfg.bind
                    .iter()
                    .any(|b| b.mods == ["SUPER", "SHIFT"] && b.key.eq_ignore_ascii_case("p"))
            );
        }
        Ok(())
    }

    #[test]
    fn refresh_resolves_only_identifiable_lock_conflicts() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = std::env::temp_dir().join(format!("soopr-focus-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let file = root.join("soopr.toml");
        let new = r#"mods = ["SUPER", "ALT"]
key = "l"
action = { focus = "right" }"#;
        let marker = "[[bind]]\nmods = [\"SUPER\", \"SHIFT\"]\nkey = \"h\"";
        let block = r#"[[bind]]
mods = ["SUPER"]
key = "h"
action = { focus = "left" }

[[bind]]
mods = ["SUPER", "ALT"]
key = "l"
action = { focus = "right" }

[[bind]]
mods = ["SUPER"]
key = "k"
action = { focus = "up" }

[[bind]]
mods = ["SUPER"]
key = "j"
action = { focus = "down" }

"#;
        let recent = DEFAULT_SOOPR_TOML.replacen(marker, &format!("{block}{marker}"), 1);
        let old = recent.replace(new, &new.replace(", \"ALT\"", ""));
        assert_ne!(old, DEFAULT_SOOPR_TOML);
        let custom = "[[bind]]\nmods=['mod1','win']\nkey='L'\naction='exit'\n";
        std::fs::write(root.join("keys.toml"), custom)?;
        for (source, ambiguous) in [
            (recent.clone(), false),
            (old.clone(), false),
            (old.replace("soopr-lock", "custom-lock"), true),
            (format!("{old}\n{custom}"), true),
            (format!("include=['keys.toml']\n{old}"), true),
            (format!("{old}\n{custom}submap='media'\n"), false),
            (
                format!("{old}\n{}", custom.replace("[[bind]]", "[[bindr]]")),
                false,
            ),
        ] {
            std::fs::write(&file, source)?;
            let mut warnings = Vec::new();
            let result = super::merge_preserved_user_sections(
                DEFAULT_SOOPR_TOML.as_bytes().to_vec(),
                &file,
                &mut warnings,
            );
            let text = std::str::from_utf8(&result)?;
            assert_eq!(text.contains("key = \"h\"\naction = { focus"), ambiguous);
            assert!(!text.contains(new));
            assert_eq!(!warnings.is_empty(), ambiguous);
            std::fs::write(&file, &result)?;
            assert_eq!(
                super::merge_preserved_user_sections(
                    DEFAULT_SOOPR_TOML.as_bytes().to_vec(),
                    &file,
                    &mut warnings
                ),
                result
            );
        }
        for modified in [
            recent.replace(new, &new.replace("right", "left")),
            recent.replace(new, &format!("# personal choice\n{new}")),
            recent.replace("key = \"Right\"", "key = \"F9\""),
            format!("include=['keys.toml']\n{recent}"),
        ] {
            std::fs::write(&file, modified)?;
            let result = super::merge_preserved_user_sections(
                DEFAULT_SOOPR_TOML.as_bytes().to_vec(),
                &file,
                &mut Vec::new(),
            );
            let text = std::str::from_utf8(&result)?;
            assert!(text.contains("key = \"h\"\naction = { focus"));
            assert!(text.contains("mods = [\"SUPER\", \"ALT\"]\nkey = \"l\""));
        }
        std::fs::write(&file, "include=['keys.toml']\n")?;
        let result = super::merge_preserved_user_sections(
            DEFAULT_SOOPR_TOML.as_bytes().to_vec(),
            &file,
            &mut Vec::new(),
        );
        std::fs::write(&file, result)?;
        let cfg = crate::load_and_validate_config(&file)?;
        assert_eq!(cfg.config.bind.len(), 1);
        assert_eq!(std::fs::read_to_string(root.join("keys.toml"))?, custom);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn update_removes_only_the_stock_picker() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("soopr-picker-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let file = root.join("soopr.toml");
        let marker = "[[bind]]\nmods = [\"SUPER\", \"SHIFT\"]\nkey = \"t\"";
        let old = DEFAULT_SOOPR_TOML.replacen(marker, &format!("{}{marker}", super::OLD_PICKER), 1);
        assert!(old.contains("hyprpicker"));
        for (source, expected, warn) in [
            (
                old.replace("soopr-launcher", "my-launcher"),
                "my-launcher",
                false,
            ),
            (old.replace("hyprpicker", "my-picker"), "my-picker", false),
            (old.replace("-a\"]", "-custom\"]"), "-custom", true),
            (super::OLD_PICKER.to_string(), "hyprpicker", true),
            (
                old.replace(
                    super::OLD_PICKER,
                    &format!("# keep this shortcut\n{}", super::OLD_PICKER),
                ),
                "hyprpicker",
                true,
            ),
            (
                old.replace("key = \"p\"", "key = \"u\""),
                "hyprpicker",
                true,
            ),
        ] {
            std::fs::write(&file, source)?;
            let mut warnings = Vec::new();
            let result = super::merge_preserved_user_sections(
                DEFAULT_SOOPR_TOML.as_bytes().to_vec(),
                &file,
                &mut warnings,
            );
            let text = std::str::from_utf8(&result)?;
            assert!(text.contains(expected));
            assert_eq!(text.contains("hyprpicker"), warn);
            assert_eq!(!warnings.is_empty(), warn);
            std::fs::write(&file, &result)?;
            assert_eq!(
                super::merge_preserved_user_sections(
                    DEFAULT_SOOPR_TOML.as_bytes().to_vec(),
                    &file,
                    &mut warnings
                ),
                result
            );
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn desktop_commands_and_legacy_config() -> Result<(), crate::ConfigError> {
        let path = std::path::Path::new("soopr.toml");
        for text in [DEFAULT_SOOPR_TOML, ""] {
            let cfg = crate::parse_and_validate_str(text, path)?.config;
            assert_eq!(cfg.general.terminal, ["kitty"]);
            for (key, program) in [
                ("Space", "soopr-launcher"),
                ("Return", "kitty"),
                ("e", "soopr-files"),
                ("v", "soopr-clipboard"),
            ] {
                assert!(cfg.bind.iter().any(|b| b.mods == ["SUPER"]
                    && b.key == key
                    && b.action == crate::BindAction::Spawn(vec![program.to_owned()])));
            }
        }
        for text in [DEFAULT_SOOPR_TOML, include_str!("../../../install.sh")] {
            for token in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
                assert!(!matches!(token, "rofi" | "rofi-wayland" | "foot"));
            }
        }
        let legacy = crate::parse_and_validate_str(
            "[general]\nlegacy = true\nterminal = ['custom-term', '--flag']",
            path,
        )?;
        assert!(legacy.config.bind.iter().any(|b| b.key == "Return"
            && b.action == crate::BindAction::Spawn(vec!["custom-term".into(), "--flag".into()])));

        let custom_fm = crate::parse_and_validate_str(
            "[[bind]]\nmods = ['SUPER']\nkey = 'e'\naction = { spawn = ['dolphin'] }\n",
            path,
        )?;
        assert!(custom_fm.config.bind.iter().any(|b| b.mods == ["SUPER"]
            && b.key == "e"
            && b.action == crate::BindAction::Spawn(vec!["dolphin".into()])));
        Ok(())
    }

    #[test]
    fn screenshot_shortcuts_resolve_in_both_default_keymaps()
    -> Result<(), crate::schema::ConfigError> {
        use crate::keybind::{BindAction, KeyLookupQuery, ModifiersMask};
        use xkbcommon::xkb::keysyms::{KEY_Print, KEY_S, KEY_Sys_Req, KEY_s};
        for source in ["", DEFAULT_SOOPR_TOML] {
            let cfg =
                crate::schema::parse_and_validate_str(source, std::path::Path::new("soopr.toml"))?;
            for (raw_keysym, modified_keysym, mode) in [
                (KEY_Print, KEY_Print, "full"),
                (KEY_Print, KEY_Print, "toggle"),
                (KEY_s, KEY_S, "region"),
                (KEY_Print, KEY_Sys_Req, "window"),
            ] {
                let action = cfg.keymap.match_key(KeyLookupQuery {
                    submap: "default",
                    mods: ModifiersMask {
                        logo: mode == "region",
                        shift: matches!(mode, "region" | "toggle"),
                        alt: mode == "window",
                        ctrl: false,
                    },
                    raw_keysym,
                    modified_keysym,
                    raw_keycode: 0,
                    on_release: false,
                    is_repeat: false,
                    session_locked: false,
                });
                assert_eq!(
                    action,
                    Some(Some(BindAction::Spawn(vec![
                        if mode == "toggle" {
                            "soopr-record"
                        } else {
                            "soopr-screenshot"
                        }
                        .into(),
                        mode.into()
                    ])))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn settings_defaults_compile() -> Result<(), crate::schema::ConfigError> {
        let validated = crate::schema::parse_and_validate_str(
            DEFAULT_SOOPR_TOML,
            std::path::Path::new("soopr.toml"),
        )?;
        assert_eq!(validated.config.workspace.default_mode, "floating");
        assert_eq!(validated.config.theme.cursor_size, Some(34));
        assert_eq!(validated.config.input.shake_cursor_max_size, 450);
        assert_eq!(
            validated
                .config
                .autostart
                .commands
                .iter()
                .filter(|cmd| cmd.as_slice() == ["waybar"])
                .count(),
            1
        );
        for app in [
            "soopr-clock",
            "soopr-minimized-dock",
            "soopr-monitor",
            "soopr-sysmon",
            "soopr-launcher",
            "soopr-power",
            "soopr-quick-settings",
            "soopr-spotlight",
            "soopr-clipboard",
            "xdg-desktop-portal-gtk",
            "org.freedesktop.impl.portal.desktop.gtk",
        ] {
            assert!(
                validated.placement_rules.iter().any(|r| {
                    r.tier == Some(crate::schema::WindowTier::Popup) && r.matches(app, "")
                }),
                "expected popup rule for `{app}`"
            );
        }
        for id in [
            "xdg-desktop-portal-gtk",
            "org.freedesktop.impl.portal.desktop.gtk",
            "org.freedesktop.portal.desktop.gtk",
            "soopr-settings",
            "soopr-wallpaper-picker",
        ] {
            let visual = validated.rules.evaluate_dynamic(id, "");
            assert_eq!(visual.blur, Some(soopr_core::rules::BlurMode::Live), "{id}");
            assert_eq!(visual.rounding, Some(18.), "{id}");
        }
        assert!(validated.config.input.numlock_by_default);
        use crate::schema::DecorationRule::{Csd, Ssd};
        for (app, mode) in [
            ("soopr-settings", Csd),
            ("soopy", Csd),
            ("soopr-wallpaper-picker", Csd),
            ("soopr-monitor", Csd),
            ("soopr-sysmon", Csd),
            ("xdg-desktop-portal-gtk", Csd),
            ("soopr-files", Ssd),
            ("org.soopr.files", Ssd),
        ] {
            assert!(
                validated
                    .placement_rules
                    .iter()
                    .any(|r| r.matches(app, "") && r.decoration == Some(mode)),
                "expected decoration {mode:?} for `{app}`"
            );
        }
        for app in [
            "soopr-settings",
            "soopy",
            "soopr-wallpaper-picker",
            "soopr-files",
            "org.soopr.files",
        ] {
            let tier = validated
                .placement_rules
                .iter()
                .rev()
                .find(|rule| rule.tier.is_some() && rule.matches(app, ""))
                .and_then(|rule| rule.tier);
            assert_eq!(tier, Some(crate::schema::WindowTier::Workspace), "{app}");
        }
        assert!(validated.config.window_rule.iter().any(|r| {
            r.match_app_id
                .as_deref()
                .is_some_and(|pat| pat == "^soopr-settings$")
                && r.blur.is_some()
                && r.float.is_none()
        }));
        assert!(validated.config.window_rule.iter().any(|r| {
            r.match_app_id
                .as_deref()
                .is_some_and(|pat| pat == "^soopr-wallpaper-picker$")
                && r.float == Some(true)
        }));
        assert!(validated.config.window_rule.iter().any(|r| {
            r.match_app_id
                .as_deref()
                .is_some_and(|pat| pat.contains("soopr-files"))
                && r.blur.is_some()
                && r.float.is_none()
        }));
        assert!(
            validated
                .config
                .autostart
                .commands
                .iter()
                .any(|cmd| cmd.first().is_some_and(|arg| arg == "hypridle"))
        );
        Ok(())
    }

    #[test]
    fn force_replaces_only_managed_defaults() -> Result<(), Box<dyn std::error::Error>> {
        use super::{BootstrapOptions, bootstrap_user_config_dir};
        use std::fs;
        let root = std::env::temp_dir().join(format!("soopr-force-{}", std::process::id()));
        fs::create_dir(&root)?;
        let mut opts = BootstrapOptions::default();
        bootstrap_user_config_dir(&root, opts)?;
        let mut originals = Vec::new();
        for rel in [
            "soopr/soopr.toml",
            "waybar/config.jsonc",
            "waybar/style.css",
            "swaync/config.json",
            "swaync/style.css",
            "gtk-3.0/gtk.css",
            "gtk-4.0/gtk.css",
            "hypr/hyprlock.conf",
        ] {
            let path = root.join(rel);
            originals.push((path.clone(), fs::read(&path)?));
            fs::write(path, "old")?;
        }
        let kitty = root.join("kitty/kitty.conf");
        fs::write(&kitty, "custom")?;
        bootstrap_user_config_dir(&root, opts)?;
        for (path, _) in &originals {
            assert_eq!(fs::read(path)?, b"old");
        }
        opts.force_soopr_toml = true;
        bootstrap_user_config_dir(&root, opts)?;
        for (path, bytes) in originals {
            assert_eq!(fs::read(path)?, bytes);
        }
        assert_eq!(fs::read(kitty)?, b"custom");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn default_clock_rule_is_anchored_and_floating() -> Result<(), toml::de::Error> {
        let cfg: crate::schema::SooprConfig = toml::from_str(DEFAULT_SOOPR_TOML)?;
        assert_eq!(cfg.decoration.blur.passes, 5);
        assert!(cfg.window_rule.iter().any(|rule| {
            rule.match_app_id.as_deref() == Some("^soopr-(monitor|sysmon)$")
                && rule.anchor == Some(crate::schema::WindowAnchor::TopLeft)
                && rule.float == Some(true)
                && rule.size == Some([860., 580.])
        }));
        assert!(DEFAULT_SOOPR_TOML.contains(
            r#"mods = ["CTRL", "SHIFT"]
key = "Escape"
action = { spawn = ["soopr-monitor"] }"#
        ));
        assert!(
            cfg.window_rule
                .iter()
                .any(
                    |rule| rule.match_app_id.as_deref() == Some("^soopr-minimized-dock$")
                        && rule.anchor == Some(crate::schema::WindowAnchor::TopCursor)
                )
        );
        assert!(
            cfg.layer_rule
                .iter()
                .any(|rule| rule.match_namespace.as_deref() == Some("^waybar$")
                    && rule.rounding == Some(12.0))
        );
        assert_eq!(cfg.theme.surface_style, "glass");
        assert!(
            cfg.autostart
                .commands
                .iter()
                .any(|cmd| cmd == &["soopr-check-updates"])
        );
        assert!(cfg.window_rule.iter().any(|rule| {
            rule.anchors_top_right("soopr-clock", "Clock")
                && rule.anchors_top_right("org.soopr.Clock", "Clock")
                && rule.rounding == Some(0.0)
                && !rule.anchors_top_right("other", "Clock")
                && rule.float == Some(true)
                && rule.size == Some([356.0, 396.0])
        }));
        Ok(())
    }

    #[test]
    fn swaync_control_center_and_waybar_defaults_are_bootstrapped_without_mako() {
        let rels: Vec<&str> = COMPANION_DEFAULTS.iter().map(|(rel, _)| *rel).collect();
        for expected in [
            "waybar/config.jsonc",
            "waybar/style.css",
            "swaync/config.json",
            "swaync/style.css",
            "gtk-3.0/gtk.css",
            "gtk-4.0/gtk.css",
        ] {
            assert!(rels.contains(&expected), "missing companion `{expected}`");
        }
        assert!(!rels.iter().any(|rel| rel.starts_with("mako/")));
        assert!(DEFAULT_GTK3_CSS.contains(".cache/soopr/theme/gtk3.css"));
        assert!(!DEFAULT_GTK3_CSS.contains("gtk4.css"));
        assert!(!DEFAULT_GTK3_CSS.contains("--"));
        assert!(
            super::DEFAULT_HYPRLOCK_CONF.contains("source = ~/.cache/soopr/theme/hyprlock.conf")
        );
        assert!(DEFAULT_GTK4_CSS.contains(".cache/soopr/theme/gtk4.css"));
        assert!(!DEFAULT_GTK4_CSS.contains("gtk3.css"));

        assert!(DEFAULT_SOOPR_TOML.contains(r#"surface_style = "glass""#));
        for css in [DEFAULT_WAYBAR_STYLE, DEFAULT_SWAYNC_STYLE] {
            assert!(css.contains("tooltip.background"));
            assert!(css.contains("tooltip label"));
        }
        assert!(DEFAULT_SWAYNC_STYLE.contains(".cache/soopr/theme/swaync.css"));
        assert!(DEFAULT_SWAYNC_STYLE.contains("background: @cc_panel_bg;"));
        for selector in ["window#waybar {", "tooltip.background {"] {
            let block = DEFAULT_WAYBAR_STYLE
                .split_once(selector)
                .and_then(|(_, body)| body.split_once('}'))
                .map(|(body, _)| body)
                .unwrap_or_default();
            for rule in [
                "background: @bar_bg;",
                "border: none;",
                "border-radius: 12px;",
            ] {
                assert!(block.contains(rule));
            }
        }
        assert!(DEFAULT_WAYBAR_STYLE.contains("tooltip > box,\ntooltip box,\ntooltip label,\ntooltip decoration {\n    background-color: transparent;\n    background: transparent;\n    box-shadow: none;"));
        for module in ["cpu", "temperature", "memory"] {
            let start = format!(r#""{module}": {{"#);
            assert!(
                DEFAULT_WAYBAR_CONFIG
                    .split_once(&start)
                    .is_some_and(|(_, body)| body
                        .trim_start()
                        .starts_with(r#""on-click": "soopr-monitor""#))
            );
        }

        // SwayNC layout: floating top-right ~340px panel with the macOS Control Center widget order.
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"positionX\": \"right\""));
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"positionY\": \"top\""));
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"control-center-width\": 340"));
        let order = [
            "\"buttons-grid\",",
            "\"backlight\",",
            "\"volume\",",
            "\"mpris\",",
            "\"title\",",
            "\"notifications\"",
        ];
        let mut cursor = 0_usize;
        for needle in order {
            let tail = DEFAULT_SWAYNC_CONFIG.get(cursor..).unwrap_or_default();
            let found = tail.find(needle);
            assert!(found.is_some(), "widget `{needle}` missing or out of order");
            cursor += found.unwrap_or(0) + needle.len();
        }
        for cmd in [
            "soopr-quick-settings --mode connectivity --expand wifi",
            "sooprctl caffeine status --json",
            "sooprctl caffeine toggle",
            "soopr-quick-settings --mode nightlight",
            "sooprctl night-light status --json",
            "sooprctl night-light set toggle --persist",
            "swaync-client -d",
            "soopr-wallpaper-picker",
            "soopr-settings",
            "hyprlock",
        ] {
            assert!(
                DEFAULT_SWAYNC_CONFIG.contains(cmd),
                "missing quick toggle `{cmd}`"
            );
        }
        assert!(DEFAULT_SWAYNC_STYLE.contains(".cache/soopr/theme/swaync.css"));
        assert!(DEFAULT_SWAYNC_STYLE.contains("\"Inter\""));
        assert!(DEFAULT_SWAYNC_STYLE.contains("border-radius: 16px"));

        // Waybar: adaptive scrim import, Inter sans-serif typography, dynamic numeric workspaces, and clock feed.
        assert!(DEFAULT_WAYBAR_STYLE.contains(".cache/soopr/theme/waybar.css"));
        assert!(DEFAULT_WAYBAR_STYLE.contains("\"Inter\""));
        assert!(DEFAULT_WAYBAR_STYLE.contains("@bar_bg"));
        assert!(DEFAULT_WAYBAR_STYLE.contains("border-radius: 12px;"));
        assert!(DEFAULT_WAYBAR_STYLE.contains("window#waybar {\n    border: none;"));
        for name in ["power", "minimized", "ws-tiling", "ws-floating"] {
            assert!(DEFAULT_WAYBAR_STYLE.contains(&format!("theme/icons/{name}.svg")));
        }
        assert!(DEFAULT_WAYBAR_STYLE.contains("#clock"));
        for class in ["tiling", "floating"] {
            assert!(DEFAULT_WAYBAR_STYLE.contains(&format!("#custom-ws-mode.{class}")));
        }
        assert!(!DEFAULT_WAYBAR_STYLE.contains("cursor:"));
        assert!(DEFAULT_WAYBAR_STYLE.contains("#custom-minimized:hover"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains(r#""signal": 9"#));
        assert!(
            DEFAULT_WAYBAR_CONFIG
                .contains("sooprctl minimized --json | soopr-minimized-dock --waybar")
        );
        assert!(DEFAULT_SOOPR_TOML.contains(r#"["sooprctl", "dispatch", "minimize-focused"]"#));
        assert!(DEFAULT_WAYBAR_CONFIG.contains(r#""signal": 8"#));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("sooprctl workspace-modes --waybar"));
        for click in ["on-click", "on-click-right"] {
            assert!(DEFAULT_WAYBAR_CONFIG.contains(&format!(
                r#""{click}": "PATH=/usr/local/bin:$PATH sooprctl dispatch toggle-workspace-mode""#
            )));
        }
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"ext/workspaces\""));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"ignore-hidden\": true"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"sort-by-name\": false"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"sort-by-coordinates\": true"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("soopr-panel swaync"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains(r#""tooltip-format": "Control Center""#));
        assert!(!DEFAULT_WAYBAR_CONFIG.contains("sooprtheme cycle --wallpaper"));
        assert!(DEFAULT_WAYBAR_STYLE.contains("\"JetBrains Mono\", monospace"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"custom/clock\""));
        assert!(!DEFAULT_WAYBAR_CONFIG.contains("{:%^a"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains(r#""on-click": "soopr-clock""#));
        assert!(DEFAULT_WAYBAR_CONFIG.contains(r#""exec": "exec soopr-clock --waybar 12""#));
        assert!(!DEFAULT_WAYBAR_CONFIG.contains("calendar"));
        assert!(DEFAULT_SOOPR_TOML.contains("passes = 5"));

        assert!(DEFAULT_SOOPR_TOML.contains(r#"spawn = ["soopr-settings"]"#));
        assert!(DEFAULT_SOOPR_TOML.contains(r#"key = "comma""#));
        // Autostart & live wallpaper cycling in embedded `soopr.toml`.
        assert!(DEFAULT_SOOPR_TOML.contains("sooprtheme wallpaper"));
        assert!(DEFAULT_SOOPR_TOML.contains("spawn = [\"soopr-wallpaper-picker\"]"));
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"text-empty\": \"No Notifications\""));
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"control-center-height\": 600"));
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"vexpand\": false"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains(">•</span>"));
        assert!(DEFAULT_SOOPR_TOML.contains("\"cycle\", \"--wallpaper\""));
    }

    #[test]
    fn swaync_backlight_device_adapts_to_host_panel_safely() {
        let src = DEFAULT_SWAYNC_CONFIG.as_bytes().to_vec();

        let intel = adapt_swaync_backlight_device(src.clone(), Some("intel_backlight"));
        let intel_txt = String::from_utf8(intel).unwrap_or_default();
        assert!(intel_txt.contains("\"device\": \"intel_backlight\""));
        assert!(!intel_txt.contains("amdgpu_bl1"));

        // No device / default device / suspicious names leave the config byte-identical.
        assert_eq!(adapt_swaync_backlight_device(src.clone(), None), src);
        assert_eq!(
            adapt_swaync_backlight_device(src.clone(), Some("amdgpu_bl1")),
            src
        );
        assert_eq!(
            adapt_swaync_backlight_device(src.clone(), Some("evil\", \"x")),
            src
        );
    }

    #[test]
    fn refresh_migrates_only_stock_lock_command() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("soopr-lock-update-{}", std::process::id()));
        let path = root.join("hypr/hypridle.conf");
        std::fs::create_dir_all(root.join("hypr"))?;
        std::fs::write(
            &path,
            "lock_cmd = pidof hyprlock || hyprlock\ntimeout = 1234\n",
        )?;
        let options = super::BootstrapOptions {
            update_configs: true,
            ..Default::default()
        };
        super::bootstrap_user_config_dir(&root, options)?;
        assert_eq!(
            std::fs::read_to_string(&path)?,
            "lock_cmd = soopr-lock\ntimeout = 1234\n"
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn update_configs_creates_timestamped_backups_and_preserves_custom_outputs()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{BootstrapOptions, bootstrap_user_config_dir};
        use std::fs;

        let root = std::env::temp_dir().join(format!("soopr-update-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("soopr"))?;
        fs::create_dir_all(root.join("waybar"))?;
        fs::create_dir_all(root.join("swaync"))?;
        fs::create_dir_all(root.join("kitty"))?;
        fs::create_dir_all(root.join("fastfetch"))?;
        fs::write(root.join("fastfetch/config.jsonc"), "{}")?;
        fs::create_dir_all(root.join("fish/conf.d"))?;
        fs::write(root.join("fish/conf.d/soopr.fish"), "# custom")?;

        let stale_toml = "[workspace]\ndefault_mode = 'tiling'\n[theme]\ncursor_size = 24\nsurface_opacity = '48%'\n[appearance]\nbar_position = 'left'\n[input]\nshake_cursor = false\nshake_cursor_max_size = 160\naccel_speed = 0.35\nscroll_factor_touchpad = 1.5\n[swap]\nmode = 'zswap'\n[general]\ngaps_in = 5.0\n\n[[output]]\nmatch_name = \"eDP-1\"\nscale = 1.5\n";
        fs::write(root.join("soopr/soopr.toml"), stale_toml)?;
        fs::write(
            root.join("waybar/config.jsonc"),
            "{\"modules-right\": [\"battery\"]}",
        )?;
        fs::write(
            root.join("swaync/config.json"),
            "{\"notification-grouping\": true}",
        )?;
        fs::write(root.join("kitty/kitty.conf"), "font_size 13.5\n")?;

        let report = bootstrap_user_config_dir(
            &root,
            BootstrapOptions {
                force_soopr_toml: false,
                update_configs: true,
                include_companions: true,
            },
        )?;
        assert_eq!(report.backed_up_files.len(), 5);
        for bak in &report.backed_up_files {
            assert!(bak.is_file());
            assert!(
                bak.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(".bak."))
            );
        }

        // Custom `[[output]]` survived while new `[[bindel]]` and Waybar modules were synced.
        let validated = crate::load_and_validate_config(&root.join("soopr/soopr.toml"))?;
        assert_eq!(validated.config.output.len(), 1);
        assert_eq!(validated.config.output.first().map(|o| o.scale), Some(1.5));
        assert_eq!(validated.config.swap.mode, crate::schema::SwapMode::Zswap);
        assert_eq!(
            validated.config.appearance.bar_position,
            crate::BarPosition::Left
        );
        assert_eq!(validated.config.workspace.default_mode, "tiling");
        assert_eq!(validated.config.theme.cursor_size, Some(24));
        assert_eq!(validated.config.theme.glass_opacity, Some(0.48));
        assert!(!validated.config.input.shake_cursor);
        assert_eq!(validated.config.input.shake_cursor_max_size, 160);
        assert_eq!(validated.config.input.accel_speed, 0.35);
        assert_eq!(validated.config.input.scroll_factor_touchpad, 1.5);
        assert!(validated.config.bind.iter().any(|b| b.key == "v"
            && b.action == crate::BindAction::Spawn(vec!["soopr-clipboard".into()])));
        assert!(!validated.config.bindel.is_empty());

        let updated_waybar = fs::read_to_string(root.join("waybar/config.jsonc"))?;
        assert!(updated_waybar.contains("custom/network"));
        assert!(!updated_waybar.contains("custom/caffeine"));
        assert!(updated_waybar.contains("custom/battery"));
        let kitty = fs::read_to_string(root.join("kitty/kitty.conf"))?;
        assert_eq!(
            kitty.contains("shell /usr/bin/fish"),
            std::path::Path::new("/usr/bin/fish").is_file()
        );
        assert_eq!(
            fs::read_to_string(root.join("fastfetch/config.jsonc"))?,
            super::DEFAULT_FASTFETCH
        );
        assert_eq!(
            fs::read_to_string(root.join("fish/conf.d/soopr.fish"))?,
            "# custom"
        );

        let fish = root.join("fish/conf.d/soopr.fish");
        fs::write(
            &fish,
            super::DEFAULT_FISH.replace("set -g fish_greeting\n", ""),
        )?;
        let refreshed = bootstrap_user_config_dir(
            &root,
            BootstrapOptions {
                update_configs: true,
                ..BootstrapOptions::default()
            },
        )?;
        assert!(refreshed.created_files.contains(&fish));
        assert!(fs::read_to_string(fish)?.contains("set -g fish_greeting"));

        // Re-running `--update-configs` when already synced is idempotent (0 new `.bak` files).
        let second = bootstrap_user_config_dir(
            &root,
            BootstrapOptions {
                force_soopr_toml: false,
                update_configs: true,
                include_companions: true,
            },
        )?;
        assert!(second.backed_up_files.is_empty());

        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn notification_configs_enforce_vertical_downward_flow_without_stack_grouping() {
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"positionX\": \"right\""));
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"positionY\": \"top\""));
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"notification-grouping\": false"));
        // Let SwayNC catch outside clicks below Waybar, while keeping the bar clickable.
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"layer-shell-cover-screen\": true"));
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"control-center-exclusive-zone\": true"));
        assert!(DEFAULT_SWAYNC_CONFIG.contains("\"notification-window-height\": -1"));
        assert!(
            DEFAULT_SWAYNC_STYLE.contains(".floating-notifications .notification-row,\n.floating-notifications.background .notification-row")
        );

        let mako = include_str!("../../../defaults/mako/config");
        assert!(mako.contains("anchor=top-right"));
        assert!(mako.contains("sort=-time"));
        assert!(mako.contains("max-visible=5"));
    }
}
