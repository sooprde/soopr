#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

pub mod event;
pub mod request;
pub mod response;

use serde::{Deserialize, Serialize};

pub use event::Event;
pub use request::{
    Action, DpmsAction, IpcDirection, MAX_REQUEST_LINE_BYTES, NightLightAction, OsdKind, Request,
    SnapTarget, VolumeAction, WorkspaceMode,
};
pub use response::{
    LayerInfo, LayerInteractivityInfo, LayerLevelInfo, MinimizedWindow, NightLightStatus,
    OutputInfo, PerformanceStatus, RectInfo, Reply, Response, SysmonSample, WindowInfo,
    WindowModeInfo, WorkspaceInfo, WorkspaceModeInfo, WorkspaceModes,
};

/// Environment variable pointing to `sooprwm`'s active Unix domain control socket.
pub const SOOPR_SOCKET_ENV: &str = "SOOPR_SOCKET";

/// Shared by the native renderer and the theme template producer. The
/// configured alpha applies to the tint once, independently of blur strength.
#[must_use]
pub fn surface_opacity(style: &str, dark: bool, opacity: Option<f32>) -> f32 {
    opacity.filter(|v| v.is_finite()).map_or_else(
        || match (style, dark) {
            ("solid", _) => 1.,
            ("frosted", true) => 0.74,
            ("frosted", false) => 0.80,
            (_, true) => 0.48,
            (_, false) => 0.62,
        },
        |v| v.clamp(0.25, 1.),
    )
}

/// Pre-validated sRGB uniform colors pushed from `sooprtheme` to `sooprwm` GPU shaders.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThemeGpuUniforms {
    pub theme_name: String,
    pub is_dark: bool,
    /// Same resolved bar colors as the Waybar template, including polarity overrides.
    #[serde(default)]
    pub bar_colors: Option<[[u8; 3]; 2]>,
    /// Resolved CSS alpha, absent on older theme daemons.
    #[serde(default)]
    pub bar_alpha: Option<f64>,
    pub active_border_start_srgb: [f32; 4],
    pub active_border_end_srgb: [f32; 4],
    pub inactive_border_srgb: [f32; 4],
    pub urgent_border_srgb: [f32; 4],
    pub shadow_color_srgb: [f32; 4],
    pub backdrop_srgb: [f32; 4],
}

impl Default for ThemeGpuUniforms {
    fn default() -> Self {
        Self {
            theme_name: String::from("soopr-default-dark"),
            is_dark: true,
            bar_colors: None,
            bar_alpha: None,
            active_border_start_srgb: [0.48, 0.64, 0.97, 1.0],
            active_border_end_srgb: [0.73, 0.60, 0.97, 1.0],
            inactive_border_srgb: [0.23, 0.25, 0.32, 1.0],
            urgent_border_srgb: [0.97, 0.46, 0.56, 1.0],
            shadow_color_srgb: [0.04, 0.04, 0.06, 0.45],
            backdrop_srgb: [0.09, 0.09, 0.12, 1.0],
        }
    }
}

/// Serializes any IPC message (`Request`, `Reply`, or `Event`) as a compact single-line NDJSON frame
/// terminated by `\n` (`0x0A`) with zero internal newlines (`02_WM_SPEC.md` §5.1).
pub fn encode_ndjson_line<T: Serialize>(msg: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut bytes = serde_json::to_vec(msg)?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::{
        Action, DpmsAction, Event, IpcDirection, Reply, Request, Response, ThemeGpuUniforms,
        encode_ndjson_line,
    };

    #[test]
    fn theme_uniforms_roundtrip_ndjson() -> Result<(), serde_json::Error> {
        let orig = ThemeGpuUniforms::default();
        let line = serde_json::to_string(&orig)?;
        assert!(!line.contains('\n'));
        let decoded: ThemeGpuUniforms = serde_json::from_str(&line)?;
        assert_eq!(orig, decoded);
        Ok(())
    }

    #[test]
    fn wire_format_matches_spec_exact_json_tags() -> Result<(), serde_json::Error> {
        // Verify exact wire strings mandated in `02_WM_SPEC.md` §5.3 and `04_IMPLEMENTATION_PLAN.md` M3a!
        let evt_req_json = serde_json::to_string(&Request::EventStream)?;
        assert_eq!(evt_req_json, r#"{"cmd":"event_stream"}"#);

        let handled_reply: Reply = Ok(Response::Handled);
        let reply_json = serde_json::to_string(&handled_reply)?;
        assert_eq!(reply_json, r#"{"Ok":{"type":"handled"}}"#);

        let snap_outputs = Event::OutputsChanged {
            outputs: Vec::new(),
        };
        assert_eq!(
            serde_json::to_string(&snap_outputs)?,
            r#"{"event":"outputs_changed","payload":{"outputs":[]}}"#
        );

        let snap_ws = Event::WorkspacesChanged {
            workspaces: Vec::new(),
        };
        assert_eq!(
            serde_json::to_string(&snap_ws)?,
            r#"{"event":"workspaces_changed","payload":{"workspaces":[]}}"#
        );

        let snap_wins = Event::WindowsChanged {
            windows: Vec::new(),
        };
        assert_eq!(
            serde_json::to_string(&snap_wins)?,
            r#"{"event":"windows_changed","payload":{"windows":[]}}"#
        );

        Ok(())
    }

    #[test]
    fn all_requests_and_events_roundtrip_ndjson() -> Result<(), serde_json::Error> {
        let requests = [
            Request::SysmonHistory,
            Request::SysmonLatest,
            Request::Version,
            Request::Outputs,
            Request::Workspaces,
            Request::WorkspaceModes,
            Request::Dispatch(Action::ToggleWorkspaceMode),
            Request::Dispatch(Action::SetWorkspaceMode {
                id: Some(3),
                mode: Some(super::WorkspaceMode::Floating),
            }),
            Request::Dispatch(Action::SetWorkspaceMode {
                id: None,
                mode: None,
            }),
            Request::Windows,
            Request::ActiveWindow,
            Request::Layers,
            Request::Dispatch(Action::Focus(IpcDirection::Left)),
            Request::Dispatch(Action::Workspace { index: 3 }),
            Request::Dispatch(Action::ToggleSpecial {
                name: String::from("scratch"),
            }),
            Request::Dispatch(Action::Dpms {
                state: DpmsAction::Off,
            }),
            Request::DockStatus,
            Request::DockSetMode {
                mode: "intellihide".into(),
                persist: false,
            },
            Request::DockPin {
                app_id: "kitty".into(),
                persist: true,
            },
            Request::DockUnpin {
                app_id: "org.test.App".into(),
                persist: false,
            },
            Request::OsdShow {
                kind: super::OsdKind::Custom,
                value: "Hello".into(),
                label: Some("Example".into()),
            },
            Request::CaffeineStatus,
            Request::CaffeineToggle,
            Request::ReloadConfig,
            Request::SetConfig {
                dotted_key: String::from("general.gaps_in"),
                toml_value: String::from("12.0"),
                persist: true,
            },
            Request::ApplyTheme(ThemeGpuUniforms::default()),
            Request::EventStream,
        ];

        for req in requests {
            let framed = encode_ndjson_line(&req)?;
            assert_eq!(framed.last().copied(), Some(b'\n'));
            assert_eq!(framed.iter().filter(|&&b| b == b'\n').count(), 1);
            let parsed: Request = serde_json::from_slice(&framed)?;
            assert_eq!(req, parsed);
        }

        let events = [
            Event::WorkspaceActivated {
                id: 7,
                name: String::from("3"),
                output: String::from("winit"),
                focused: true,
            },
            Event::WindowClosed { id: 42 },
            Event::WindowFocusChanged { id: Some(42) },
            Event::WindowUrgencyChanged {
                id: 42,
                urgent: true,
            },
            Event::KeyboardLayoutChanged {
                layout_name: String::from("English (US)"),
                index: 0,
            },
            Event::SubmapChanged {
                name: String::from("resize"),
            },
            Event::ConfigReloaded,
            Event::ConfigReloadFailed {
                error: String::from("syntax error at line 3"),
            },
        ];

        for evt in events {
            let framed = encode_ndjson_line(&evt)?;
            assert_eq!(framed.iter().filter(|&&b| b == b'\n').count(), 1);
            let parsed: Event = serde_json::from_slice(&framed)?;
            assert_eq!(evt, parsed);
        }

        Ok(())
    }
}
