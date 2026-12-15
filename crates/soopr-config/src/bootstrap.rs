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
const DEFAULT_FUZZEL_INI: &str = include_str!("../../../defaults/fuzzel/fuzzel.ini");
const DEFAULT_ROFI_RASI: &str = include_str!("../../../defaults/rofi/config.rasi");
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
    ("gtk-3.0/gtk.css", DEFAULT_GTK3_CSS),
    ("gtk-4.0/gtk.css", DEFAULT_GTK4_CSS),
    ("kitty/kitty.conf", DEFAULT_KITTY_CONF),
    ("fuzzel/fuzzel.ini", DEFAULT_FUZZEL_INI),
    ("rofi/config.rasi", DEFAULT_ROFI_RASI),
    ("hypr/hypridle.conf", DEFAULT_HYPRIDLE_CONF),
    ("hypr/hyprlock.conf", DEFAULT_HYPRLOCK_CONF),
];

/// Controls first-run or explicit `sooprctl init` configuration bootstrap behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootstrapOptions {
    /// Replace soopr.toml and, when included, Waybar, SwayNC and GTK defaults.
    pub force_soopr_toml: bool,
    /// Also seed companion Wayland app configs (`waybar`, `swaync`, `kitty`, `fuzzel`, `rofi`, `hypridle`, `hyprlock`)
    /// preserving existing files unless covered by `force_soopr_toml`.
    pub include_companions: bool,
}

impl Default for BootstrapOptions {
    fn default() -> Self {
        Self {
            force_soopr_toml: false,
            include_companions: true,
        }
    }
}

/// Summary of files created or preserved during configuration bootstrap.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BootstrapReport {
    pub defaults_source_dir: Option<PathBuf>,
    pub created_files: Vec<PathBuf>,
    pub skipped_existing: Vec<PathBuf>,
    pub theme_cache_rendered: bool,
}

/// Locates the `defaults/` bundle on disk relative to the running executable (e.g.
/// `/mnt/soopr/target/release/../../defaults`) or system data prefixes (`/usr/local/share/soopr/defaults`,
/// `/usr/share/soopr/defaults`). Returns `None` when running as a standalone copied binary, in which
/// case embedded `include_str!` defaults are used seamlessly.
#[must_use]
pub fn resolve_defaults_dir() -> Option<PathBuf> {
    let mut candidates = Vec::with_capacity(5);
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        // `<repo>/target/{release,debug}/<bin>` -> `<repo>/defaults`
        if let Some(repo_root) = exe_dir.parent().and_then(Path::parent) {
            candidates.push(repo_root.join("defaults"));
        }
        // `<prefix>/bin/<bin>` -> `<prefix>/share/soopr/defaults`
        if let Some(prefix_root) = exe_dir.parent() {
            candidates.push(prefix_root.join("share").join("soopr").join("defaults"));
        }
        candidates.push(exe_dir.join("defaults"));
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
    if main_toml.exists() && !opts.force_soopr_toml {
        report.skipped_existing.push(main_toml);
    } else {
        let bytes = read_default_asset(
            defaults_source_dir.as_deref(),
            "soopr.toml",
            DEFAULT_SOOPR_TOML,
        );
        write_file_atomic(&main_toml, &bytes)?;
        report.created_files.push(main_toml);
    }

    if opts.include_companions {
        for &(rel_path, embedded_src) in COMPANION_DEFAULTS {
            let dest = xdg_config_root.join(rel_path);
            let overwrite = opts.force_soopr_toml
                && matches!(
                    rel_path,
                    "waybar/config.jsonc"
                        | "waybar/style.css"
                        | "swaync/config.json"
                        | "swaync/style.css"
                        | "gtk-3.0/gtk.css"
                        | "gtk-4.0/gtk.css"
                );
            if dest.exists() && !overwrite {
                report.skipped_existing.push(dest);
            } else {
                let mut bytes =
                    read_default_asset(defaults_source_dir.as_deref(), rel_path, embedded_src);
                if rel_path == "swaync/config.json" {
                    bytes =
                        adapt_swaync_backlight_device(bytes, detect_backlight_device().as_deref());
                }
                write_file_atomic(&dest, &bytes)?;
                report.created_files.push(dest);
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
    if !force
        && theme_cache_dir.join("waybar.css").is_file()
        && theme_cache_dir.join("swaync.css").is_file()
        && theme_cache_dir.join("gtk3.css").is_file()
        && theme_cache_dir.join("gtk4.css").is_file()
        && theme_cache_dir.join("kitty.conf").is_file()
    {
        return true;
    }

    let sibling_bin = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("sooprtheme")))
        .filter(|p| p.is_file());
    let program = sibling_bin.unwrap_or_else(|| PathBuf::from("sooprtheme"));

    let run_render = |target: &str| -> bool {
        Command::new(&program)
            .args(["set", target, "--no-sync"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|st| st.success())
    };

    if run_render(preset) {
        return true;
    }
    if preset != "catppuccin-mocha" {
        return run_render("catppuccin-mocha");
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
        assert!(DEFAULT_GTK4_CSS.contains(".cache/soopr/theme/gtk4.css"));
        assert!(!DEFAULT_GTK4_CSS.contains("gtk3.css"));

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
            "nmcli radio wifi",
            "bluetoothctl power",
            "hotspot",
            "swaync-client -d",
            "soopr-wallpaper-picker",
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

        // Waybar: adaptive scrim import, Inter sans-serif typography, dynamic numeric workspaces, and custom/clock.
        assert!(DEFAULT_WAYBAR_STYLE.contains(".cache/soopr/theme/waybar.css"));
        assert!(DEFAULT_WAYBAR_STYLE.contains("\"Inter\""));
        assert!(DEFAULT_WAYBAR_STYLE.contains("@bar_bg"));
        assert!(DEFAULT_WAYBAR_STYLE.contains("#custom-clock"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"ext/workspaces\""));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"ignore-hidden\": true"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"sort-by-name\": false"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"sort-by-coordinates\": true"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("swaync-client -t -sw"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("sooprtheme cycle --wallpaper"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"custom/clock\""));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("date '+%^a %I:%M %p'"));
        assert!(!DEFAULT_WAYBAR_CONFIG.contains("{:%^a"));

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
}
