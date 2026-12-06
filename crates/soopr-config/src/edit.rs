use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

use toml_edit::{DocumentMut, Item, Table, Value};

use crate::schema::{
    ConfigError, ValidatedConfig, load_and_validate_config, parse_and_validate_str,
};

/// Mutates a single dotted key (e.g., `"general.gaps_in"`) inside `source_toml` while strictly
/// preserving user comments, whitespace, and unrelated formatting (`02_WM_SPEC.md` §4.1).
pub fn set_dotted_key_preserving_format(
    source_toml: &str,
    dotted_key: &str,
    raw_toml_value: &str,
) -> Result<String, ConfigError> {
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

    let parsed_value: Value = raw_toml_value.trim().parse().map_err(|err| {
        ConfigError::EditError(format!(
            "invalid TOML literal `{raw_toml_value}` for `{dotted_key}`: {err}"
        ))
    })?;

    let mut doc: DocumentMut = source_toml.parse().map_err(|err| {
        ConfigError::EditError(format!("existing configuration has invalid TOML: {err}"))
    })?;

    let mut current_table: &mut Table = doc.as_table_mut();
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

    if let Some(existing_val) = current_table.get_mut(leaf_key).and_then(Item::as_value_mut) {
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

    let updated = doc.to_string();
    // Pre-validate schema & regexes in-memory before returning!
    let _ = parse_and_validate_str(&updated, Path::new("soopr.toml"))?;
    Ok(updated)
}

/// Atomically updates `dotted_key` inside `config_path` via `temp file + sync_data + rename` so
/// parent-directory watchers observe a complete atomic swap and user comments stay intact.
pub fn persist_dotted_key_atomic(
    config_path: &Path,
    dotted_key: &str,
    raw_toml_value: &str,
) -> Result<ValidatedConfig, ConfigError> {
    let existing = if config_path.exists() {
        fs::read_to_string(config_path).map_err(|err| ConfigError::Io {
            path: config_path.to_path_buf(),
            message: err.to_string(),
        })?
    } else {
        String::new()
    };

    let updated = set_dotted_key_preserving_format(&existing, dotted_key, raw_toml_value)?;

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
