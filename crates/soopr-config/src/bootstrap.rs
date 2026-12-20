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
        "[preferred]\ndefault=gtk\norg.freedesktop.impl.portal.Settings=gtk\n",
    ),
    // The compositor fills this import only for the lifetime of the session.
    ("soopr/gtk-frame.css", ""),
    ("gtk-3.0/gtk.css", DEFAULT_GTK3_CSS),
    ("gtk-4.0/gtk.css", DEFAULT_GTK4_CSS),
    ("kitty/kitty.conf", DEFAULT_KITTY_CONF),
    ("fuzzel/fuzzel.ini", DEFAULT_FUZZEL_INI),
    ("hypr/hypridle.conf", DEFAULT_HYPRIDLE_CONF),
    ("hypr/hyprlock.conf", DEFAULT_HYPRLOCK_CONF),
];

/// Controls first-run or explicit `sooprctl init` configuration bootstrap behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootstrapOptions {
    /// Replace soopr.toml and, when included, Waybar, SwayNC and GTK defaults.
    pub force_soopr_toml: bool,
    /// Safely refresh managed defaults (`soopr.toml`, Waybar, SwayNC, GTK, Hyprlock), creating
    /// timestamped `.bak.<YYYYMMDD-HHMMSS>` backups of any modified existing files and preserving
    /// custom `[swap]`, `[[output]]` and `include` blocks from an existing `soopr.toml`.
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

/// Carries forward user `[swap]` and `[[output]]` blocks and top-level `include` entries from an older
/// `soopr.toml` onto the fresh default template when `--update-configs` is requested.
fn merge_preserved_user_sections(default_bytes: Vec<u8>, existing_path: &Path) -> Vec<u8> {
    let Ok(old_raw) = fs::read_to_string(existing_path) else {
        return default_bytes;
    };
    let Ok(default_raw) = String::from_utf8(default_bytes.clone()) else {
        return default_bytes;
    };
    let (Ok(old_doc), Ok(mut default_doc)) = (
        old_raw.parse::<toml_edit::DocumentMut>(),
        default_raw.parse::<toml_edit::DocumentMut>(),
    ) else {
        return default_bytes;
    };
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
    let default_raw = if let Some(swap) = old_doc.get("swap") {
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
        default_doc.to_string()
    } else if prefix_doc.is_empty() && suffix_doc.is_empty() {
        return default_bytes;
    } else {
        default_raw
    };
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
        default_bytes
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
            bytes = merge_preserved_user_sections(bytes, &main_toml);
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
            let overwrite = replace_managed && managed;
            if dest.exists() && !overwrite {
                report.skipped_existing.push(dest);
            } else {
                let mut bytes =
                    read_default_asset(defaults_source_dir.as_deref(), rel_path, embedded_src);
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
    if !force
        && theme_cache_dir.join("waybar.css").is_file()
        && ["power", "minimized", "ws-tiling", "ws-floating"]
            .iter()
            .all(|name| theme_cache_dir.join(format!("icons/{name}.svg")).is_file())
        && theme_cache_dir.join("swaync.css").is_file()
        && theme_cache_dir.join("gtk3.css").is_file()
        && theme_cache_dir.join("gtk4.css").is_file()
        && theme_cache_dir.join("hyprlock.conf").is_file()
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

    // During first-session startup prefer [theme].preset over a caller's
    // fallback. An explicit init --theme still wins when forcing a render.
    let initial = if force {
        None
    } else {
        crate::load_and_validate_config(&crate::default_config_path())
            .ok()
            .map(|validated| validated.config.theme.preset.clone())
    };
    let preset = initial.as_deref().unwrap_or(preset);
    if run_render(preset) {
        return true;
    }
    if preset != "dark" {
        return run_render("dark");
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
    fn desktop_commands_and_legacy_config() -> Result<(), crate::ConfigError> {
        let path = std::path::Path::new("soopr.toml");
        for text in [DEFAULT_SOOPR_TOML, ""] {
            let cfg = crate::parse_and_validate_str(text, path)?.config;
            assert_eq!(cfg.general.terminal, ["kitty"]);
            for (key, program) in [
                ("Space", "soopr-launcher"),
                ("Return", "kitty"),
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
                (KEY_s, KEY_S, "region"),
                (KEY_Print, KEY_Sys_Req, "window"),
            ] {
                let action = cfg.keymap.match_key(KeyLookupQuery {
                    submap: "default",
                    mods: ModifiersMask {
                        logo: mode == "region",
                        shift: mode == "region",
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
                        "soopr-screenshot".into(),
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
        assert_eq!(validated.config.workspace.default_mode, "tiling");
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
            "soopr-settings",
            "soopr-wallpaper-picker",
            "soopr-clock",
            "soopr-minimized-dock",
            "soopr-monitor",
            "soopr-launcher",
            "soopr-power",
            "soopr-quick-settings",
            "soopr-spotlight",
            "soopr-clipboard",
            "soopy",
        ] {
            assert!(validated.placement_rules.iter().any(|r| {
                r.tier == Some(crate::schema::WindowTier::Popup) && r.matches(app, "")
            }));
        }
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
            rule.match_app_id.as_deref() == Some("^soopr-monitor$")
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
        for module in ["cpu", "memory"] {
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

        // Waybar: adaptive scrim import, Inter sans-serif typography, dynamic numeric workspaces, and native clock.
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
        assert!(DEFAULT_WAYBAR_CONFIG.contains("swaync-client -t -sw"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains(r#""tooltip-format": "Control Center""#));
        assert!(!DEFAULT_WAYBAR_CONFIG.contains("sooprtheme cycle --wallpaper"));
        assert!(DEFAULT_WAYBAR_STYLE.contains("\"JetBrains Mono\", monospace"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains("\"clock\""));
        assert!(!DEFAULT_WAYBAR_CONFIG.contains("{:%^a"));
        assert!(DEFAULT_WAYBAR_CONFIG.contains(r#""on-click": "soopr-clock""#));
        assert!(
            DEFAULT_WAYBAR_CONFIG.contains(r#""tooltip-format": "{:%A, %d %B %Y\n%I:%M:%S %p}""#)
        );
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

        let stale_toml = "[swap]\nmode = 'zswap'\n[general]\ngaps_in = 5.0\n\n[[output]]\nmatch_name = \"eDP-1\"\nscale = 1.5\n";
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
        assert_eq!(report.backed_up_files.len(), 3);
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
        assert!(validated.config.bind.iter().any(|b| b.key == "v"
            && b.action == crate::BindAction::Spawn(vec!["soopr-clipboard".into()])));
        assert!(!validated.config.bindel.is_empty());

        let updated_waybar = fs::read_to_string(root.join("waybar/config.jsonc"))?;
        assert!(updated_waybar.contains("custom/network"));
        assert!(!updated_waybar.contains("custom/caffeine"));
        assert!(updated_waybar.contains("custom/battery"));
        assert_eq!(
            fs::read_to_string(root.join("kitty/kitty.conf"))?,
            "font_size 13.5\n"
        );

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
