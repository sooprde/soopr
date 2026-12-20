//! Some GTK clients (including Firefox) never create an xdg-decoration
//! object. Suppress stock decoration widgets without clipping client pixels.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const LAYOUT: &str = "/org/gnome/desktop/wm/preferences/button-layout";
const EMPTY_LAYOUT: &str = "':'";
const FRAME_CSS: &str = r"/* Managed by the active soopr session. */
window.csd:not(.dialog) > headerbar.default-decoration,
window.csd:not(.dialog) > headerbar.default-decoration * {
    min-height: 0;
    padding: 0;
    margin: 0;
    border: 0;
    font-size: 0;
    box-shadow: none;
    opacity: 0;
}
";

fn read_layout() -> Option<String> {
    let output = Command::new("dconf").args(["read", LAYOUT]).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn set_layout(value: &str) -> bool {
    let mut cmd = Command::new("dconf");
    if value.is_empty() {
        cmd.args(["reset", LAYOUT]);
    } else {
        cmd.args(["write", LAYOUT, value]);
    }
    cmd.status().is_ok_and(|s| s.success())
}

// Only change the dedicated empty import shipped with our GTK defaults.
// Preserve any replacement the user installs during the session.
fn swap_style(path: &Path, previous: &str, next: &str) -> bool {
    !path.is_symlink()
        && fs::read_to_string(path).is_ok_and(|text| text == previous)
        && fs::write(path, next).is_ok()
}

pub struct SessionFrames {
    previous: Option<String>,
    style: Option<PathBuf>,
}

impl SessionFrames {
    pub fn start() -> Self {
        let path = soopr_config::default_xdg_config_root().join("soopr/gtk-frame.css");
        let style = (swap_style(&path, "", FRAME_CSS)
            || fs::read_to_string(&path).is_ok_and(|s| s == FRAME_CSS))
        .then_some(path);
        let previous = read_layout().filter(|old| old != EMPTY_LAYOUT && set_layout(EMPTY_LAYOUT));
        Self { previous, style }
    }
}

impl Drop for SessionFrames {
    fn drop(&mut self) {
        if let Some(path) = &self.style {
            swap_style(path, FRAME_CSS, "");
        }
        if let Some(old) = &self.previous
            && read_layout().as_deref() == Some(EMPTY_LAYOUT)
            && !set_layout(old)
        {
            tracing::warn!("Could not restore the desktop button layout");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_style_is_reversible_and_respects_user_edits() -> std::io::Result<()> {
        let path = std::env::temp_dir().join(format!("soopr-frame-{}.css", std::process::id()));
        fs::write(&path, "")?;
        for edited in [false, true] {
            assert!(swap_style(&path, "", FRAME_CSS));
            let guard = SessionFrames {
                style: Some(path.clone()),
                previous: None,
            };
            if edited {
                fs::write(&path, "custom")?;
            }
            drop(guard);
            assert_eq!(
                fs::read_to_string(&path)?,
                if edited { "custom" } else { "" }
            );
        }
        fs::remove_file(path)
    }
}
