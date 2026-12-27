//! Resolve floating frame ownership separately from xdg-decoration wire state.
use std::{fs, path::Path};

use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
use soopr_core::layout::WindowPlacement;
use soopr_config::schema::{DecorationRule, PlacementRule};

/// Last matching explicit rule wins, including overrides of shipped defaults.
pub fn rule_mode(rules: &[PlacementRule], app_id: &str, title: &str) -> Option<Mode> {
    rules
        .iter()
        .rev()
        .find_map(|rule| {
            let mode = rule.decoration?;
            rule.matches(app_id, title).then_some(match mode {
                DecorationRule::Ssd => Mode::ServerSide,
                DecorationRule::Csd => Mode::ClientSide,
            })
        })
        .or(match app_id {
            // Also cover user configs created before the decoration field existed.
            "soopr-files" | "org.soopr.files" => Some(Mode::ServerSide),
            "soopr-settings" | "soopy" | "soopr-monitor" | "soopr-sysmon" => Some(Mode::ClientSide),
            _ => None,
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decoration {
    Absent,
    ClientFrame,
    Legacy(Mode),
    Automatic,
    Requested(Mode),
}

impl Decoration {
    pub fn preference(self, rule: Option<Mode>) -> Option<Mode> {
        match self {
            Self::Absent | Self::ClientFrame | Self::Legacy(_) => None,
            Self::Requested(mode) => rule.or(Some(mode)),
            Self::Automatic => rule.or(Some(Mode::ServerSide)),
        }
    }

    pub fn frame_mode(self, app_id: &str, rule: Option<Mode>) -> Mode {
        if let Some(mode) = self.preference(rule).or(rule) {
            return mode;
        }
        if let Self::Legacy(mode) = self {
            return mode;
        }
        // No protocol object. An inset client shadow or a known headerbar
        // indicates CSD. A plain set_window_geometry request alone does not.
        if self == Self::ClientFrame || known_csd(app_id) {
            Mode::ClientSide
        } else {
            Mode::ServerSide
        }
    }
}

fn firefox(app_id: &str) -> bool {
    app_id.eq_ignore_ascii_case("firefox")
        || app_id.eq_ignore_ascii_case("org.mozilla.firefox")
        || app_id
            .get(..8)
            .is_some_and(|id| id.eq_ignore_ascii_case("firefox-"))
}

fn known_csd(app_id: &str) -> bool {
    firefox(app_id)
        || [
            "chromium",
            "org.chromium.chromium",
            "google-chrome",
            "com.google.chrome",
            "antigravity",
            "electron",
            "code",
            "com.visualstudio.code",
            "com.google.antigravity",
            "code-oss",
            "nautilus",
            "gedit",
            "gtk4-demo",
            "soopr-wallpaper-picker",
            "soopr-power",
            "soopr-quick-settings",
            "soopr-clock",
            "org.soopr.clock",
            "soopr-minimized-dock",
        ]
        .iter()
        .any(|id| app_id.eq_ignore_ascii_case(id))
        || [
            "google-chrome-",
            "chromium-",
            "code-insiders",
            "org.gnome.",
            "org.gtk.",
            "org.freedesktop.portal.desktop.gtk",
        ]
        .iter()
        .any(|prefix| {
            app_id
                .get(..prefix.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
        })
}

/// No decoration object means no mode to configure. For participating
/// clients, suppress CSD when tiled but remember the preference for floats.
pub fn negotiated_decoration(request: Option<Mode>, placement: WindowPlacement) -> Option<Mode> {
    match placement {
        WindowPlacement::Floating => request,
        _ => request.map(|_| Mode::ServerSide),
    }
}

// Exact fingerprint of the former session override. Opacity hid GTK's
// titlebar without removing its allocation. Clean up after an unclean exit
// of an older compositor, leaving any user replacement intact.
const LEGACY_FRAME_CSS: &str = r"/* Managed by the active soopr session. */
window.csd.tiled:not(.dialog) > headerbar.default-decoration,
window.csd.tiled:not(.dialog) > headerbar.default-decoration * {
    min-height: 0;
    padding: 0;
    margin: 0;
    border: 0;
    font-size: 0;
    box-shadow: none;
    opacity: 0;
}
";

pub fn clear_legacy_style(path: &Path) {
    if !path.is_symlink() && fs::read_to_string(path).is_ok_and(|text| text == LEGACY_FRAME_CSS) {
        let _ = fs::write(path, "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floating_frame_priority_and_tiling_matrix() -> Result<(), Box<dyn std::error::Error>> {
        use crate::state::{HEADER_HEIGHT, header_height};
        use Mode::{ClientSide as C, ServerSide as S};
        for (app, fallback) in [
            ("soopr-files", S),
            ("org.soopr.files", S),
            ("soopr-settings", C),
            ("soopy", C),
            ("soopr-sysmon", C),
            ("soopr-monitor", C),
            ("Firefox-ESR", C),
            ("firefox", C),
            ("org.mozilla.firefox", C),
            ("Antigravity", C),
            ("electron", C),
            ("code", C),
            ("org.gnome.TextEditor", C),
            ("chromium", C),
            ("google-chrome", C),
            ("kitty", S),
            ("legacy", S),
            ("", S),
        ] {
            let rule = rule_mode(&[], app, "");
            for (request, expected) in [
                (Decoration::Absent, fallback),
                (Decoration::Automatic, S),
                (Decoration::ClientFrame, C),
                (Decoration::Requested(C), C),
                (Decoration::Requested(S), S),
            ] {
                let mode = request.frame_mode(app, rule);
                assert_eq!(mode, rule.unwrap_or(expected), "{app} {request:?}");
                assert_eq!(header_height(Some(mode), WindowPlacement::Tiled), 0);
                assert_eq!(
                    header_height(Some(mode), WindowPlacement::Floating),
                    if mode == S { HEADER_HEIGHT } else { 0 }
                );
            }
        }
        let cfg = soopr_config::parse_and_validate_str(
            "[[window_rule]]\nmatch_app_id='^soopr-files$'\ndecoration='csd'",
            Path::new("test.toml"),
        )?;
        let rule = rule_mode(&cfg.placement_rules, "soopr-files", "");
        assert_eq!(Decoration::Requested(S).preference(rule), Some(C));
        assert_eq!(Decoration::Absent.preference(rule), None);
        assert_eq!(Decoration::Absent.frame_mode("soopr-files", rule), C);
        Ok(())
    }

    #[test]
    fn firefox_fallback_does_not_override_negotiated_ssd() {
        let app = "org.mozilla.firefox";
        let rule = rule_mode(&[], app, "");
        assert_eq!(rule, None);
        assert_eq!(Decoration::Absent.frame_mode(app, rule), Mode::ClientSide);
        for mode in [Mode::ClientSide, Mode::ServerSide] {
            assert_eq!(Decoration::Requested(mode).preference(rule), Some(mode));
            assert_eq!(Decoration::Legacy(mode).frame_mode(app, rule), mode);
        }
    }

    #[test]
    fn session_style_is_reversible_and_respects_user_edits() -> std::io::Result<()> {
        let path = std::env::temp_dir().join(format!("soopr-frame-{}.css", std::process::id()));
        for edited in [false, true] {
            fs::write(&path, LEGACY_FRAME_CSS)?;
            if edited {
                fs::write(&path, "custom")?;
            }
            clear_legacy_style(&path);
            assert_eq!(
                fs::read_to_string(&path)?,
                if edited { "custom" } else { "" }
            );
        }
        fs::remove_file(path)
    }
}
