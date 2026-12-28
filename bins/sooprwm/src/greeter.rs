//! Login runs on a private Wayland seat. No user configuration or desktop IPC.
use std::{
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
};

use rustix::process::{Pid, PidfdFlags, pidfd_open};
use smithay::reexports::calloop::{Interest, Mode, PostAction, generic::Generic};
use soopr_config::{ValidatedConfig, load_and_validate_config, parse_and_validate_str};

use crate::{backend::RedrawState, state::State};
use smithay::utils::IsAlive;
use soopr_core::id::OutputId;

pub fn config() -> Result<(PathBuf, ValidatedConfig), String> {
    load_config([
        "/etc/soopr/greeter.toml",
        "/usr/local/share/soopr/defaults/soopr.toml",
    ])
}

fn load_config(paths: [&str; 2]) -> Result<(PathBuf, ValidatedConfig), String> {
    let (path, mut validated) = paths
        .into_iter()
        .map(PathBuf::from)
        // The normal user loader treats a missing file as a successful empty config.
        .filter(|path| path.is_file())
        .find_map(|path| match load_and_validate_config(&path) {
            Ok(config) => Some((path, config)),
            Err(error) => {
                tracing::warn!(?path, %error, "Skipping unavailable greeter config");
                None
            }
        })
        .unwrap_or_else(|| {
            (
                PathBuf::from("/etc/soopr/greeter.toml"),
                ValidatedConfig::default(),
            )
        });
    restrict(&mut validated)?;
    Ok((path, validated))
}

fn restrict(validated: &mut ValidatedConfig) -> Result<(), String> {
    let cfg = Arc::make_mut(&mut validated.config);
    cfg.dock.enabled = false;
    cfg.autostart.commands.clear();
    cfg.decoration.blur.enabled = true;
    validated.keymap = Default::default();
    validated.placement_rules.clear();
    validated.rules = parse_and_validate_str(
        r#"[[layer_rule]]
match_namespace = "^soopr-greeter$"
blur = "live"
ignore_alpha = 0.01
"#,
        std::path::Path::new("/etc/soopr/greeter.toml"),
    )
    .map_err(|err| err.to_string())?
    .rules;
    Ok(())
}

pub struct Greeter {
    child: Child,
    painted: ahash::AHashSet<OutputId>,
}

// GTK destroys its layers before the child pidfd becomes readable. A redraw
// for the last destruction would replace the wallpaper with the clear color.
// Never inhibit the initial secure clear, or a new/remapped login surface.
pub fn hold_last_frame(state: &mut State, id: OutputId) -> bool {
    let core = &mut state.core;
    let (Some(login), Some(output)) = (&mut core.greeter, core.outputs.get_mut(id)) else {
        return false;
    };
    let mapped = core.tracked_layers.values().any(|layer| {
        layer.output == output.output && layer.is_mapped && layer.desktop_layer.alive()
    });
    if !login.empty_after_map(id, mapped) {
        return false;
    }
    if matches!(output.redraw_state, RedrawState::Queued) {
        output.redraw_state = RedrawState::Idle;
    }
    tracing::debug!(
        ?id,
        mono_us = crate::monotonic_us(),
        "Holding last greeter frame"
    );
    true
}

impl Greeter {
    fn empty_after_map(&mut self, id: OutputId, mapped: bool) -> bool {
        if mapped {
            self.painted.insert(id);
            false
        } else {
            self.painted.contains(&id)
        }
    }

    pub fn pid(&self) -> Pid {
        Pid::from_child(&self.child)
    }

    pub fn start(state: &mut State, program: PathBuf) -> Result<Self, String> {
        let mut cmd = Command::new(program);
        cmd.env("WAYLAND_DISPLAY", &state.core.wayland_socket_name)
            .env("GDK_BACKEND", "wayland")
            .env(
                "XCURSOR_SIZE",
                crate::render::cursor_size(state.core.config.theme.cursor_size).to_string(),
            )
            .env("SOOPR_GREETER_CONFIG", &state.core.config_path)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .stdin(std::process::Stdio::null());
        // Keep GTK away from the user's PipeWire activation socket. Hardware
        // keys handled by the compositor can still explicitly request audio.
        if let Some(home) = std::env::var_os("HOME") {
            cmd.env("PIPEWIRE_RUNTIME_DIR", home);
        }
        crate::xwayland::reset_child_signal_mask(&mut cmd);
        let child = Self {
            child: cmd
                .spawn()
                .map_err(|e| format!("Cannot launch greeter: {e}"))?,
            painted: Default::default(),
        };
        // Unlike SIGCHLD, this cannot race another worker thread or an unrelated child.
        let fd = pidfd_open(child.pid(), PidfdFlags::empty()).map_err(|e| e.to_string())?;
        state
            .core
            .loop_handle
            .insert_source(
                Generic::new(fd, Interest::READ, Mode::Level),
                |_, _, state| {
                    state.core.loop_signal.stop();
                    Ok(PostAction::Remove)
                },
            )
            .map_err(|e| e.to_string())?;
        Ok(child)
    }

    pub fn finish(&mut self) -> Result<(), String> {
        match self.child.try_wait().map_err(|e| e.to_string())? {
            Some(status) if status.success() => Ok(()),
            Some(status) => Err(format!("Greeter exited with {status}")),
            None => Err("Greeter interrupted before handoff".into()),
        }
    }
}

impl Drop for Greeter {
    fn drop(&mut self) {
        // Also reap on SIGTERM, backend failure or event source registration errors.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_system_config_uses_installed_defaults() -> Result<(), String> {
        let defaults = concat!(env!("CARGO_MANIFEST_DIR"), "/../../defaults/soopr.toml");
        let (path, cfg) = load_config(["/nonexistent/greeter.toml", defaults])?;
        assert_eq!(path, PathBuf::from(defaults));
        assert!(!cfg.config.dock.active());
        assert!(cfg.config.autostart.commands.is_empty());
        Ok(())
    }

    #[test]
    fn installed_login_config_preserves_theme_and_opacity() -> Result<(), String> {
        let mut cfg = parse_and_validate_str(
            r#"wallpaper = "/usr/local/share/soopr/wallpapers/abstract_blured.jpg"
[theme]
preset = "catppuccin-latte"
surface_opacity = "55%"
"#,
            std::path::Path::new("/etc/soopr/greeter.toml"),
        )
        .map_err(|e| e.to_string())?;
        restrict(&mut cfg)?;
        assert_eq!(cfg.config.theme.preset, "catppuccin-latte");
        assert_eq!(cfg.config.theme.glass_opacity, Some(0.55));
        Ok(())
    }

    #[test]
    fn greeter_replaces_desktop_policy() -> Result<(), String> {
        let mut cfg = parse_and_validate_str(
            include_str!("../../../defaults/soopr.toml"),
            std::path::Path::new("/etc/soopr/greeter.toml"),
        )
        .map_err(|e| e.to_string())?;
        assert!(!cfg.config.autostart.commands.is_empty());
        restrict(&mut cfg)?;
        assert!(!cfg.config.dock.active());
        assert!(cfg.config.autostart.commands.is_empty());
        assert!(cfg.rules.evaluate_layer("soopr-greeter").blur.is_some());
        Ok(())
    }

    #[test]
    fn never_hold_initial_clear_or_a_new_login_surface() -> Result<(), String> {
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let mut login = Greeter::start(&mut state, "/usr/bin/true".into())?;
        let mut outputs = slotmap::SlotMap::<OutputId, ()>::with_key();
        let a = outputs.insert(());
        let b = outputs.insert(());
        assert!(!login.empty_after_map(a, false));
        assert!(!login.empty_after_map(a, true));
        assert!(login.empty_after_map(a, false));
        assert!(!login.empty_after_map(b, false));
        assert!(!login.empty_after_map(a, true));
        Ok(())
    }

    #[test]
    fn pidfd_stops_loop_and_reports_handoff_or_failure() -> Result<(), String> {
        for (program, success) in [("/usr/bin/true", true), ("/usr/bin/false", false)] {
            let (mut events, _display, mut state) = State::new_headless_for_test()?;
            let mut child = Greeter::start(&mut state, program.into())?;
            let mut ticks = 0;
            events
                .run(Some(std::time::Duration::from_secs(2)), &mut state, |_| {
                    ticks += 1;
                    assert!(ticks < 3, "greeter did not signal stop");
                })
                .map_err(|e| e.to_string())?;
            assert_eq!(child.finish().is_ok(), success);
        }
        Ok(())
    }
}
