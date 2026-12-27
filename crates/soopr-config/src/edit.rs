use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value};

use crate::schema::{
    ConfigError, ValidatedConfig, load_and_validate_config, parse_and_validate_str,
};

/// Address a monitor by connector, never by its position in a hotplug snapshot.
fn output_table<'a>(root: &'a mut Table, name: &str) -> Result<&'a mut Table, ConfigError> {
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(ConfigError::EditError("invalid output name".into()));
    }
    let outputs = root
        .entry("output")
        .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .ok_or_else(|| ConfigError::EditError("expected [[output]] tables".into()))?;
    let index = outputs
        .iter()
        .position(|table| table.get("match_name").and_then(Item::as_str) == Some(name));
    let index = index.unwrap_or_else(|| {
        let mut output = Table::new();
        output.insert("match_name", toml_edit::value(name));
        outputs.push(output);
        outputs.len().saturating_sub(1)
    });
    outputs
        .get_mut(index)
        .ok_or_else(|| ConfigError::EditError("missing output".into()))
}

/// Mutates a single dotted key (e.g., `"general.gaps_in"`) inside `source_toml` while strictly
/// preserving user comments, whitespace, and unrelated formatting (`02_WM_SPEC.md` §4.1).
pub fn set_dotted_key_preserving_format(
    source_toml: &str,
    dotted_key: &str,
    raw_toml_value: &str,
) -> Result<String, ConfigError> {
    edit_keys(source_toml, &[(dotted_key, raw_toml_value)])
}

fn edit_keys(source_toml: &str, edits: &[(&str, &str)]) -> Result<String, ConfigError> {
    let mut doc: DocumentMut = source_toml.parse().map_err(|err| {
        ConfigError::EditError(format!("existing configuration has invalid TOML: {err}"))
    })?;

    for &(key, value) in edits {
        edit_key(&mut doc, key, value)?;
    }
    let updated = doc.to_string();
    // Pre-validate schema & regexes in-memory before returning!
    let _ = parse_and_validate_str(&updated, Path::new("soopr.toml"))?;
    Ok(updated)
}

fn edit_key(
    doc: &mut DocumentMut,
    dotted_key: &str,
    raw_toml_value: &str,
) -> Result<(), ConfigError> {
    let segments: Vec<&str> = dotted_key
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let Some((&leaf_key, parent_segments)) = segments.split_last() else {
        return Err(ConfigError::EditError(String::from(
            "dotted key must not be empty",
        )));
    };

    // Accept a bare CLI mode as well as a quoted TOML string from Settings.
    let mode_key = leaf_key == "default_mode" && parent_segments == ["workspace"];
    let mut parsed_value: Value =
        if mode_key && matches!(raw_toml_value.trim(), "tiling" | "floating") {
            Value::from(raw_toml_value.trim())
        } else {
            raw_toml_value.trim().parse().map_err(|err| {
                ConfigError::EditError(format!(
                    "invalid TOML literal `{raw_toml_value}` for `{dotted_key}`: {err}"
                ))
            })?
        };
    // File loading tolerates older out-of-range preferences. An explicit edit
    // must never report success while persisting a different effective value.
    if parent_segments == ["input"] {
        let range = match leaf_key {
            "accel_speed" | "accel_speed_touchpad" => Some(-1.0..=1.0),
            "scroll_factor" | "scroll_factor_touchpad" => Some(0.25..=3.0),
            _ => None,
        };
        if let Some(range) = range {
            let number = parsed_value
                .as_float()
                .or_else(|| parsed_value.as_integer().map(|n| n as f64))
                .filter(|v| range.contains(v))
                .ok_or_else(|| {
                    ConfigError::EditError(format!("{dotted_key} must be in {range:?}"))
                })?;
            parsed_value = Value::from(if number == 0. { 0. } else { number });
        }
    }

    if mode_key && !matches!(parsed_value.as_str(), Some("tiling" | "floating")) {
        return Err(ConfigError::EditError(
            "workspace.default_mode must be tiling or floating".into(),
        ));
    }

    if leaf_key == "lock_timeout_secs" && parent_segments == ["idle"] {
        let secs = parsed_value
            .as_integer()
            .and_then(|v| u64::try_from(v).ok())
            .filter(|&v| v <= crate::schema::MAX_IDLE_SECS)
            .ok_or_else(|| {
                ConfigError::EditError("idle.lock_timeout_secs must be 0..=43200".into())
            })?;
        // Keep the legacy login override in sync, including configs without a hypridle command.
        let startup = doc
            .as_table_mut()
            .entry("autostart")
            .or_insert(Item::Table(Table::new()))
            .as_table_mut()
            .ok_or_else(|| ConfigError::EditError("expected [autostart]".into()))?;
        startup.insert("idle_enabled", toml_edit::value(secs != 0));
    }
    let mut current_table: &mut Table = doc.as_table_mut();
    if let Some(name) = dotted_key
        .strip_prefix("output.")
        .and_then(|key| key.strip_suffix(".scale"))
    {
        current_table = output_table(current_table, name)?;
    } else {
        for &seg in parent_segments {
            if !current_table.contains_key(seg) {
                current_table.insert(seg, Item::Table(Table::new()));
            }
            let Some(next_table) = current_table.get_mut(seg).and_then(Item::as_table_mut) else {
                return Err(ConfigError::EditError(format!(
                    "intermediate key `{seg}` in `{dotted_key}` is not a TOML table"
                )));
            };
            current_table = next_table;
        }
    }

    // Selecting a visible mode also re-enables an explicitly disabled dock.
    if dotted_key == "dock.mode"
        && matches!(
            parsed_value.as_str(),
            Some("intellihide" | "always_visible")
        )
        && let Some(enabled) = current_table
            .get_mut("enabled")
            .and_then(Item::as_value_mut)
        && enabled.as_bool() == Some(false)
    {
        let decor = enabled.decor().clone();
        *enabled = Value::from(true);
        *enabled.decor_mut() = decor;
    }
    // TOML has no null literal. Resetting the override restores style-dependent opacity.
    let opacity = matches!(dotted_key, "theme.glass_opacity" | "theme.surface_opacity");
    let leaf_key = if opacity && current_table.contains_key("surface_opacity") {
        "surface_opacity"
    } else if opacity && current_table.contains_key("glass_opacity") {
        "glass_opacity"
    } else {
        leaf_key
    };
    if opacity && parsed_value.as_str() == Some("auto") {
        current_table.remove(leaf_key);
    } else if let Some(existing_val) = current_table.get_mut(leaf_key).and_then(Item::as_value_mut)
    {
        // Preserve leading/trailing inline decor (spaces + trailing inline `# comment`)!
        let prefix = existing_val.decor().prefix().cloned();
        let suffix = existing_val.decor().suffix().cloned();
        *existing_val = parsed_value;
        if let Some(p) = prefix {
            existing_val.decor_mut().set_prefix(p);
        }
        if let Some(s) = suffix {
            existing_val.decor_mut().set_suffix(s);
        }
    } else {
        current_table.insert(leaf_key, Item::Value(parsed_value));
    }

    Ok(())
}

/// Atomically updates `dotted_key` inside `config_path` via `temp file + sync_data + rename` so
/// parent-directory watchers observe a complete atomic swap and user comments stay intact.
pub fn persist_dotted_key_atomic(
    config_path: &Path,
    dotted_key: &str,
    raw_toml_value: &str,
) -> Result<ValidatedConfig, ConfigError> {
    persist_dotted_keys_atomic(config_path, &[(dotted_key, raw_toml_value)])
}

/// Validate all edits together, then publish a single snapshot to the config watcher.
pub fn persist_dotted_keys_atomic(
    config_path: &Path,
    edits: &[(&str, &str)],
) -> Result<ValidatedConfig, ConfigError> {
    let existing = if config_path.exists() {
        fs::read_to_string(config_path).map_err(|err| ConfigError::Io {
            path: config_path.to_path_buf(),
            message: err.to_string(),
        })?
    } else {
        String::new()
    };

    let updated = edit_keys(&existing, edits)?;

    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent).map_err(|err| ConfigError::Io {
            path: parent.to_path_buf(),
            message: err.to_string(),
        })?;
    }

    let pid = std::process::id();
    let tmp_name = format!(
        ".{}.tmp.{pid}",
        config_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("soopr.toml")
    );
    let tmp_path = config_path.with_file_name(tmp_name);

    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|err| ConfigError::Io {
                path: tmp_path.clone(),
                message: err.to_string(),
            })?;
        file.write_all(updated.as_bytes())
            .map_err(|err| ConfigError::Io {
                path: tmp_path.clone(),
                message: err.to_string(),
            })?;
        file.sync_data().map_err(|err| ConfigError::Io {
            path: tmp_path.clone(),
            message: err.to_string(),
        })?;
    }

    fs::rename(&tmp_path, config_path).map_err(|err| ConfigError::Io {
        path: config_path.to_path_buf(),
        message: err.to_string(),
    })?;

    load_and_validate_config(config_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_reset_defaults_match_shipped_config() -> Result<(), ConfigError> {
        let shipped = parse_and_validate_str(
            include_str!("../../../defaults/soopr.toml"),
            Path::new("soopr.toml"),
        )?;
        let input = &shipped.config.input;
        let defaults = crate::InputConfig::default();
        assert_eq!(input.scroll_factor, defaults.scroll_factor);
        assert_eq!(
            input.scroll_factor_touchpad,
            defaults.scroll_factor_touchpad
        );
        assert_eq!(input.accel_speed, defaults.accel_speed);
        assert_eq!(input.accel_speed_touchpad, defaults.accel_speed_touchpad);
        assert_eq!(
            shipped.config.animations.duration_scale,
            crate::SooprConfig::default().animations.duration_scale
        );
        for key in ["input.scroll_factor", "input.scroll_factor_touchpad"] {
            for value in ["0.25", "1", "3.0"] {
                set_dotted_key_preserving_format("", key, value)?;
            }
            for bad in ["0.24", "3.01", "nan", "inf", "false"] {
                assert!(set_dotted_key_preserving_format("", key, bad).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn wallpaper_speed_is_independent_of_motion() -> Result<(), ConfigError> {
        let key = "theme.wallpaper_speed";
        let path = Path::new("soopr.toml");
        let legacy = "[animations]\nduration_scale = 4.0\nenabled = false\n";
        assert_eq!(
            parse_and_validate_str(legacy, path)?
                .config
                .theme
                .wallpaper_speed,
            1.
        );
        for speed in [0.1, 0.25, 0.5, 1., 1.5, 2., 4., 8.] {
            let updated = set_dotted_key_preserving_format(legacy, key, &format!("{speed:?}"))?;
            let cfg = parse_and_validate_str(&updated, path)?.config;
            assert_eq!(cfg.theme.wallpaper_speed, speed);
            assert_eq!(cfg.animations.duration_scale, 4.);
            assert!(!cfg.animations.enabled);
        }
        for bad in ["0", "-1.0", "1.25", "8.01", "nan", "inf", "'2'"] {
            assert!(set_dotted_key_preserving_format(legacy, key, bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn motion_scale_validates_before_edit() -> Result<(), ConfigError> {
        let path = Path::new("soopr.toml");
        let mut config = String::from("[animations]\nenabled = false\n");
        assert_eq!(
            parse_and_validate_str(&config, path)?
                .config
                .animations
                .duration_scale,
            1.
        );
        for scale in [0.25, 0.5, 1., 1.5, 2., 4., 8.] {
            config = set_dotted_key_preserving_format(
                &config,
                "animations.duration_scale",
                &format!("{scale:?}"),
            )?;
            let updated = parse_and_validate_str(&config, path)?;
            assert_eq!(updated.config.animations.duration_scale, scale);
            assert!(!updated.config.animations.enabled);
        }
        for bad in ["0", "-1.0", "1.25", "8.01", "nan", "inf", "'2'"] {
            assert!(
                set_dotted_key_preserving_format(&config, "animations.duration_scale", bad)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn default_apps_round_trip() -> Result<(), ConfigError> {
        let source = "[general] # keep\n";
        let manager =
            set_dotted_key_preserving_format(source, "default_apps.file_manager", "'thunar'")?;
        let both = set_dotted_key_preserving_format(&manager, "default_apps.file_picker", "'gtk'")?;
        let updated = parse_and_validate_str(&both, Path::new("soopr.toml"))?;
        assert_eq!(updated.config.default_apps.file_manager, "thunar");
        assert_eq!(updated.config.default_apps.file_picker, "gtk");
        assert!(both.contains("# keep"));
        Ok(())
    }

    #[test]
    fn watermark_round_trips_through_atomic_settings_edits()
    -> Result<(), Box<dyn std::error::Error>> {
        let path =
            std::env::temp_dir().join(format!("soopr-watermark-{}.toml", std::process::id()));
        fs::write(
            &path,
            "[appearance]\nactivate_linux_watermark = false # keep\n",
        )?;
        for enabled in [true, false] {
            let result = persist_dotted_key_atomic(
                &path,
                "appearance.activate_linux_watermark",
                &enabled.to_string(),
            )?;
            assert_eq!(result.config.appearance.activate_linux_watermark, enabled);
            assert!(fs::read_to_string(&path)?.contains(&format!("= {enabled} # keep")));
        }
        fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn surface_override_edits_keep_the_existing_key_and_comment() -> Result<(), ConfigError> {
        let source = "[theme]\nsurface_opacity = '48%' # keep\n";
        let updated = set_dotted_key_preserving_format(source, "theme.glass_opacity", "0.62")?;
        assert!(updated.contains("surface_opacity = 0.62 # keep"));
        assert!(!updated.contains("glass_opacity"));
        let cleared =
            set_dotted_key_preserving_format(&updated, "theme.surface_opacity", "'auto'")?;
        assert!(!cleared.contains("surface_opacity"));
        Ok(())
    }

    #[test]
    fn idle_edit_updates_login_override() -> Result<(), ConfigError> {
        let key = "idle.lock_timeout_secs";
        let disabled =
            set_dotted_key_preserving_format("[autostart]\ncommands = [['hypridle']]", key, "0")?;
        let enabled = set_dotted_key_preserving_format(&disabled, key, "3600")?;
        for (source, secs) in [(disabled, 0), (enabled, 3600)] {
            let cfg = parse_and_validate_str(&source, Path::new("soopr.toml"))?.config;
            assert_eq!(cfg.idle.lock_timeout_secs, secs);
            assert_eq!(cfg.autostart.commands.is_empty(), secs == 0);
        }
        assert!(set_dotted_key_preserving_format("", key, "-1").is_err());
        Ok(())
    }

    #[test]
    fn live_workspace_mode_edits_validate_and_keep_comments() -> Result<(), ConfigError> {
        let key = "workspace.default_mode";
        let edited = set_dotted_key_preserving_format(
            "[workspace]\ndefault_mode = 'tiling' # keep",
            key,
            "floating",
        )?;
        assert!(edited.contains("# keep"));
        assert_eq!(
            parse_and_validate_str(&edited, Path::new("soopr.toml"))?
                .config
                .workspace
                .default_mode,
            "floating"
        );
        assert!(set_dotted_key_preserving_format("", key, "'tiling'").is_ok());
        assert!(set_dotted_key_preserving_format("", key, "'grid'").is_err());
        Ok(())
    }

    #[test]
    fn clock_defaults_and_persistent_edits() -> Result<(), ConfigError> {
        let path = Path::new("soopr.toml");
        let initial = parse_and_validate_str("", path)?.config.clock;
        assert!(!initial.use_24h && !initial.show_seconds);
        let source = set_dotted_key_preserving_format("# keep\n", "clock.use_24h", "true")?;
        let partial = parse_and_validate_str(&source, path)?.config.clock;
        assert!(partial.use_24h && !partial.show_seconds);
        let source = set_dotted_key_preserving_format(&source, "clock.show_seconds", "true")?;
        let both = parse_and_validate_str(&source, path)?.config.clock;
        assert!(both.use_24h && both.show_seconds);
        assert!(source.contains("# keep"));
        assert!(set_dotted_key_preserving_format(&source, "clock.use_24h", "42").is_err());
        Ok(())
    }

    #[test]
    fn settings_edits_keep_other_outputs_and_comments() -> Result<(), ConfigError> {
        let source =
            "[theme]\nglass_opacity = 0.7\n[[output]]\nmatch_name = 'DP-1'\nscale = 1.0 # keep\n";
        let updated = set_dotted_key_preserving_format(source, "output.eDP-1.scale", "1.5")?;
        let updated = set_dotted_key_preserving_format(&updated, "output.eDP-1.scale", "1.25")?;
        let updated = set_dotted_key_preserving_format(&updated, "theme.glass_opacity", "'auto'")?;
        assert!(updated.contains("scale = 1.0 # keep"));
        assert!(updated.contains("scale = 1.25"));
        assert_eq!(updated.matches("[[output]]").count(), 2);
        assert!(!updated.contains("glass_opacity"));
        Ok(())
    }
}

#[cfg(test)]
mod swap_tests {
    #[test]
    fn atomic_swap_preferences_preserve_comments_and_reject_invalid_batches()
    -> Result<(), Box<dyn std::error::Error>> {
        let path = std::env::temp_dir().join(format!("soopr-swap-{}.toml", std::process::id()));
        std::fs::write(
            &path,
            "# mine\n[swap]\nmode = 'zram' # mode\n[custom]\nflag = true\n",
        )?;
        let config = super::persist_dotted_keys_atomic(
            &path,
            &[
                ("swap.mode", "'zswap'"),
                ("swap.zram_size_mb", "2048"),
                ("swap.zswap_max_pool_percent", "30"),
                ("swap.swapfile_size_mb", "16384"),
            ],
        )?;
        assert_eq!(config.config.swap.swapfile_size_mb, 16384);
        let saved = std::fs::read_to_string(&path)?;
        assert!(
            saved.contains("# mine")
                && saved.contains("# mode")
                && saved.contains("[custom]\nflag = true")
        );
        for invalid in [
            ("swap.mode", "'both'"),
            ("swap.zswap_max_pool_percent", "101"),
        ] {
            assert!(
                super::persist_dotted_keys_atomic(&path, &[("swap.zram_size_mb", "512"), invalid])
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&path)?, saved);
        }
        std::fs::remove_file(path)?;
        Ok(())
    }
}
