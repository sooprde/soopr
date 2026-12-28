use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use notify_debouncer_full::{
    DebounceEventResult, Debouncer, RecommendedCache, new_debouncer,
    notify::{EventKind, RecommendedWatcher, RecursiveMode},
};

use crate::schema::{ConfigError, ValidatedConfig, load_and_validate_config};

/// Debounce window (`75 ms`) matching `02_WM_SPEC.md` §4.3.
pub const WATCHER_DEBOUNCE_DURATION: Duration = Duration::from_millis(75);

/// Outcome delivered from the background debouncer thread to `sooprwm`'s `calloop` channel.
#[derive(Debug, Clone)]
pub enum ConfigWatchEvent {
    /// New configuration parsed, regex-compiled, and validated off the VBlank thread; ready for
    /// `O(1)` `Arc` swap on `CoreState`.
    Reloaded(Box<ValidatedConfig>),
    /// Syntax, cycle, depth, or schema error; active compositor configuration MUST remain untouched.
    ReloadFailed(ConfigError),
}

/// Parent-directory configuration watcher resilient to `mv` / Vim / Neovim atomic rename saves
/// (`02_WM_SPEC.md` §4.3 & Hard Rule #4).
pub struct ConfigWatcher {
    debouncer: Arc<Mutex<Option<Debouncer<RecommendedWatcher, RecommendedCache>>>>,
    watched_dirs: Arc<Mutex<Vec<PathBuf>>>,
}

impl ConfigWatcher {
    /// Starts watching the parent directory of `root_config_path` (e.g., `~/.config/soopr/`) plus
    /// any parent directories of `initial_watched_dirs` using `RecursiveMode::NonRecursive`.
    pub fn start<F>(
        root_config_path: PathBuf,
        initial_watched_dirs: &[PathBuf],
        on_event: F,
    ) -> Result<Self, ConfigError>
    where
        F: Fn(ConfigWatchEvent) + Send + Sync + 'static,
    {
        Self::start_with_companion(
            root_config_path,
            initial_watched_dirs,
            on_event,
            None,
            || {},
        )
    }

    /// Observe an atomically replaced companion on the same worker. Changes to
    /// that file do not reparse the configuration or trigger a config reload.
    pub fn start_with_companion(
        root_config_path: PathBuf,
        initial_watched_dirs: &[PathBuf],
        on_event: impl Fn(ConfigWatchEvent) + Send + Sync + 'static,
        companion: Option<PathBuf>,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, ConfigError> {
        let Some(primary_parent) = root_config_path.parent() else {
            return Err(ConfigError::Io {
                path: root_config_path,
                message: String::from("configuration path has no parent directory"),
            });
        };

        // Ensure `~/.config/soopr/` exists so inotify attaches to the parent directory immediately
        // even if the user creates `soopr.toml` after compositor startup.
        fs::create_dir_all(primary_parent).map_err(|err| ConfigError::Io {
            path: primary_parent.to_path_buf(),
            message: err.to_string(),
        })?;

        let canonical_parent =
            fs::canonicalize(primary_parent).unwrap_or_else(|_| primary_parent.to_path_buf());

        let mut dirs_to_watch = vec![canonical_parent];
        for dir in initial_watched_dirs {
            let resolved = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            if resolved.is_dir() && !dirs_to_watch.contains(&resolved) {
                dirs_to_watch.push(resolved);
            }
        }

        let watched_dirs_shared = Arc::new(Mutex::new(dirs_to_watch.clone()));
        let debouncer_shared: Arc<Mutex<Option<Debouncer<RecommendedWatcher, RecommendedCache>>>> =
            Arc::new(Mutex::new(None));

        let cb_root = root_config_path.clone();
        let cb_dirs = Arc::clone(&watched_dirs_shared);
        let cb_debouncer = Arc::clone(&debouncer_shared);

        let companion_dir = companion
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_owned);
        let mut debouncer = new_debouncer(
            WATCHER_DEBOUNCE_DURATION,
            None,
            move |res: DebounceEventResult| match res {
                Ok(events) => {
                    if let Some(path) = &companion
                        && events
                            .iter()
                            .any(|ev| is_mutating_event_kind(&ev.kind) && ev.paths.contains(path))
                    {
                        changed();
                    }
                    let touches_toml = events.iter().any(|ev| {
                        is_mutating_event_kind(&ev.kind)
                            && ev.paths.iter().any(|p| is_relevant_toml_path(p, &cb_root))
                    });
                    if !touches_toml {
                        return;
                    }

                    // Parse-Validate-Compile off the compositor VBlank thread!
                    match load_and_validate_config(&cb_root) {
                        Ok(validated) => {
                            sync_watched_directories(
                                &cb_debouncer,
                                &cb_dirs,
                                &validated.watched_dirs,
                            );
                            on_event(ConfigWatchEvent::Reloaded(Box::new(validated)));
                        }
                        Err(err) => {
                            on_event(ConfigWatchEvent::ReloadFailed(err));
                        }
                    }
                }
                Err(errors) => {
                    for err in errors {
                        tracing::warn!(error = %err, "Filesystem config watcher reported error");
                    }
                }
            },
        )
        .map_err(|err| ConfigError::Io {
            path: root_config_path.clone(),
            message: format!("failed to initialize notify-debouncer-full: {err}"),
        })?;

        for dir in &dirs_to_watch {
            debouncer
                .watch(dir, RecursiveMode::NonRecursive)
                .map_err(|err| ConfigError::Io {
                    path: dir.clone(),
                    message: format!("failed to watch config directory: {err}"),
                })?;
        }

        if let Some(dir) = companion_dir
            && !dirs_to_watch.contains(&dir)
            && let Err(err) = debouncer.watch(&dir, RecursiveMode::NonRecursive)
        {
            tracing::warn!(%err, "Could not watch companion directory");
        }
        if let Ok(mut slot) = debouncer_shared.lock() {
            *slot = Some(debouncer);
        }

        Ok(Self {
            debouncer: debouncer_shared,
            watched_dirs: watched_dirs_shared,
        })
    }

    /// Returns a snapshot of all parent directories currently monitored.
    #[must_use]
    pub fn watched_directories(&self) -> Vec<PathBuf> {
        self.watched_dirs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.debouncer.lock() {
            let _ = slot.take();
        }
    }
}

fn sync_watched_directories(
    debouncer_slot: &Mutex<Option<Debouncer<RecommendedWatcher, RecommendedCache>>>,
    current_dirs_slot: &Mutex<Vec<PathBuf>>,
    desired_dirs: &[PathBuf],
) {
    let Ok(mut current_dirs) = current_dirs_slot.lock() else {
        return;
    };
    let Ok(mut maybe_debouncer) = debouncer_slot.lock() else {
        return;
    };
    let Some(ref mut debouncer) = *maybe_debouncer else {
        return;
    };

    for dir in desired_dirs {
        if dir.is_dir() && !current_dirs.contains(dir) {
            if let Err(err) = debouncer.watch(dir, RecursiveMode::NonRecursive) {
                tracing::warn!(path = %dir.display(), error = %err, "Failed to watch included config directory");
            } else {
                current_dirs.push(dir.clone());
            }
        }
    }
}

fn is_mutating_event_kind(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) | EventKind::Any
    )
}

fn is_relevant_toml_path(path: &Path, root_config_path: &Path) -> bool {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        // Ignore temporary swap files before atomic rename completes (`.soopr.toml.tmp.*`, `.swp`, `~`).
        if name.starts_with('.') || name.ends_with('~') || name.ends_with(".swp") {
            return false;
        }
        if let Some(root_name) = root_config_path.file_name().and_then(|n| n.to_str())
            && name == root_name
        {
            return true;
        }
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
}
