pub mod decorations;
pub mod dock;
pub mod icons;
pub mod osd;

use std::sync::Arc;

use dock::preview::Command;
use dock::{Action, App, Hit};
use slotmap::Key;
use soopr_core::id::{OutputId, WindowId};
use soopr_ipc::{OsdKind, WorkspaceMode};

use crate::state::State;

impl State {
    pub fn update_dock(&mut self, key: &str, literal: &str, persist: bool) -> Result<(), String> {
        let dock = if persist {
            let validated = self.persist_settings(&[(key, literal)])?;
            validated.config.dock.clone()
        } else {
            let base = self.core.ephemeral_config_toml.clone().unwrap_or_else(|| {
                std::fs::read_to_string(&self.core.config_path).unwrap_or_default()
            });
            let updated = soopr_config::set_dotted_key_preserving_format(&base, key, literal)
                .map_err(|err| err.to_string())?;
            let validated = soopr_config::parse_and_validate_str(&updated, &self.core.config_path)
                .map_err(|err| err.to_string())?;
            self.core.ephemeral_config_toml = Some(updated);
            validated.config.dock.clone()
        };
        // A live dock edit must leave Batch 1's runtime performance and night-light overrides intact.
        if key == "dock.mode" {
            self.dock_changed(dock.active());
        }
        // Keep unrelated fields from includes and other session-only edits.
        let live = &mut Arc::make_mut(&mut self.core.config).dock;
        match key {
            "dock.mode" => {
                live.mode = dock.mode;
                live.enabled = dock.enabled;
            }
            "dock.pinned_apps" => live.pinned_apps = dock.pinned_apps,
            _ => return Err("unsupported dock setting".into()),
        }
        self.schedule_all_outputs_redraw();
        self.refresh_pointer_target();
        Ok(())
    }

    pub fn dock_changed(&mut self, active: bool) {
        if self.core.config.dock.active() != active {
            self.core.ipc.pending.minimized_dirty = true;
            if active {
                for win in self
                    .core
                    .windows
                    .values()
                    .filter(|w| w.app_id == "soopr-minimized-dock")
                {
                    win.toplevel.send_close();
                }
            }
            self.core.dock = Default::default();
            self.core.native = Default::default();
            self.core.icons = Default::default();
        }
    }

    pub fn pin_dock(&mut self, name: &str, pin: bool, persist: bool) -> Result<(), String> {
        if !dock::valid_id(name) {
            return Err("invalid application ID".into());
        }
        let mut pins = self.core.config.dock.pinned_apps.clone();
        let id = dock::key(name);
        if pin {
            if !pins.iter().any(|p| dock::key(p) == id) {
                pins.push(name.to_owned());
            }
        } else {
            pins.retain(|p| dock::key(p) != id);
        }
        let literal = serde_json::to_string(&pins).map_err(|err| err.to_string())?;
        self.update_dock("dock.pinned_apps", &literal, persist)
    }

    pub fn dismiss_menu(&mut self) -> bool {
        if self.core.dock.menu.take().is_none() {
            return false;
        }
        if let Some(frame) = self.core.dock.frame.as_mut() {
            frame.menu = None;
        }
        if let Some(output) = self.core.dock.output {
            self.schedule_output_redraw(output);
        }
        true
    }

    pub fn fade_preview(&mut self) -> bool {
        if !self.core.dock.preview.fade_out() {
            return false;
        }
        if let Some(output) = self.core.dock.output {
            self.schedule_output_redraw(output);
        }
        true
    }

    pub fn dismiss_preview(&mut self) -> bool {
        if !self.core.dock.preview.dismiss() {
            return false;
        }
        self.core.native.clear_preview();
        if let Some(output) = self.core.dock.output {
            self.schedule_output_redraw(output);
        }
        true
    }

    pub fn dock_motion(&mut self, output: OutputId, x: f64, y: f64) {
        if !self.core.config.dock.active() || self.is_session_locked() {
            return;
        }
        let old = self.core.pointer.current_location();
        if let Some(active) = self.core.dock.output
            && let Some(mon) = self.core.layout.monitors.get(&active)
        {
            let area = mon.non_exclusive_rect.unwrap_or(mon.logical_rect);
            let near = |px, py| area.contains_point(px, py) && py >= area.y + area.height - 120.;
            if self.core.dock.menu.is_some()
                || self.core.dock.preview.popup.is_some()
                || near(x, y)
                || near(old.x, old.y)
            {
                self.schedule_output_redraw(active);
            }
        }
        if let Some(mon) = self.core.layout.monitors.get(&output) {
            let area = mon.non_exclusive_rect.unwrap_or(mon.logical_rect);
            // An empty monitor has no window to focus on hover.
            if y >= area.y + area.height - 2.
                && area.contains_point(x, y)
                && self.core.layout.focused_output != Some(output)
                && !self.core.pointer.is_grabbed()
                && !self.core.keyboard.is_grabbed()
            {
                self.core.layout.focused_output = Some(output);
                self.sync_layout_and_focus();
            }
        }
    }

    pub fn dock_click(&mut self, output: OutputId, button: u32, hit: Hit) {
        if let Hit::Scroll(step) = hit {
            if button == 0x110 && self.core.dock.preview.scroll(step as f64 * 15.) {
                self.schedule_output_redraw(output);
            }
            return;
        }
        self.dismiss_preview();
        self.dismiss_menu();
        let result = match hit {
            Hit::Preview(id, command) if button == 0x110 => match command {
                Command::Activate => self.activate_workspace_window(id),
                Command::Close => {
                    self.request_window_close(id);
                    Ok(())
                }
            },
            Hit::App(app) if button == 0x111 => {
                self.core.dock.menu = Some(app.name);
                Ok(())
            }
            Hit::App(app) if button == 0x110 => self.dock_action(&app, app.click()),
            Hit::Menu(app, action) if button == 0x110 => self.dock_action(&app, action),
            Hit::Search if button == 0x110 => {
                if !self.try_spawn_command(&["soopr-spotlight".into()], true) {
                    self.spawn_command(&["soopr-launcher".into()]);
                }
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(err) = result {
            tracing::warn!(%err,"Dock action failed");
        }
        self.schedule_output_redraw(output);
    }

    pub fn dock_action(&mut self, app: &App, action: Action) -> Result<(), String> {
        match action {
            Action::Launch => {
                let argv = self
                    .core
                    .icons
                    .launch(&app.name)
                    .ok_or("invalid application ID")?;
                if argv == ["soopr-files"] {
                    self.spawn_command(&argv);
                } else if !self.try_spawn_command(&argv, false) {
                    self.show_osd(
                        OsdKind::Custom,
                        app.name.clone(),
                        Some("Unavailable".into()),
                    );
                }
                Ok(())
            }
            Action::Pin | Action::Unpin => self.pin_dock(&app.name, action == Action::Pin, true),
            _ => {
                let id = app.window.ok_or("application is not running")?.id;
                let raw = id.data().as_ffi();
                match action {
                    Action::Focus => self.activate_workspace_window(id),
                    Action::Restore => self.restore_minimized(id),
                    Action::Minimize => self.minimize_window(id),
                    Action::Sticky | Action::Top => {
                        self.toggle_window_flag_for(id, action == Action::Sticky)
                    }
                    Action::Close => {
                        self.execute_ipc_dispatch(soopr_ipc::Action::CloseWindow { id: raw })
                    }
                    _ => Err("invalid window action".into()),
                }
            }
        }
    }

    pub(crate) fn activate_workspace_window(&mut self, id: WindowId) -> Result<(), String> {
        use soopr_core::layout::{LayoutOp, TargetMode};
        let workspace = if let Some(saved) = self.core.minimized.get(&id) {
            // Normal icon restore follows the user. A card explicitly selects
            // the workspace shown by its badge, even for a detached tile.
            let origin = saved.origin;
            self.expose_workspace(origin);
            Some(origin)
        } else {
            self.core.layout.window_workspace(&id)
        };
        if let Some(owner) = workspace
            .and_then(|ws| self.core.layout.workspaces.get(ws))
            .and_then(|ws| ws.fullscreen.as_ref())
            .map(|fs| fs.window)
            .filter(|owner| *owner != id)
        {
            self.core.layout.apply(LayoutOp::SetMode {
                window: owner,
                mode: TargetMode::ToggleFullscreen,
            });
        }
        self.execute_ipc_dispatch(soopr_ipc::Action::FocusWindow {
            id: id.data().as_ffi(),
        })
    }

    pub fn active_mode(&self) -> Option<WorkspaceMode> {
        self.core
            .active_workspace_id()
            .map(|id| self.core.workspace_mode(id))
    }

    pub fn sync_mode_osd(&mut self) {
        if let Some(current) = self.active_mode()
            && self
                .core
                .workspace_modes
                .last_mode
                .replace(current)
                .is_some_and(|old| old != current)
        {
            let value = match current {
                WorkspaceMode::Tiling => "Tiling",
                WorkspaceMode::Floating => "Floating",
            };
            self.show_osd(OsdKind::Mode, value.into(), None);
        }
    }
}
