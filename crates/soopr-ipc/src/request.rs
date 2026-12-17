use serde::{Deserialize, Serialize};

use crate::ThemeGpuUniforms;

/// Maximum permitted length (`64 KiB`) of a single incoming NDJSON request line (`02_WM_SPEC.md` §5.1).
pub const MAX_REQUEST_LINE_BYTES: usize = 65_536;

/// Cardinal direction for directional focus and window swap IPC dispatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Output power state target for `sooprctl dispatch dpms <on|off|toggle>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DpmsAction {
    On,
    Off,
    Toggle,
}

/// Layout used by ordinary toplevels on one workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceMode {
    Tiling,
    Floating,
}

impl WorkspaceMode {
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Tiling => Self::Floating,
            Self::Floating => Self::Tiling,
        }
    }
}

/// Compositor action dispatched over `$SOOPR_SOCKET` via [`Request::Dispatch`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", content = "params", rename_all = "snake_case")]
pub enum Action {
    /// Move focus to the nearest window (or neighboring monitor) in a cardinal direction.
    Focus(IpcDirection),
    /// Focus a specific mapped window by its arena FFI identifier.
    FocusWindow {
        id: u64,
    },
    /// Swap the active tiled window with its neighbor in a cardinal direction.
    Swap(IpcDirection),
    /// Resize the active split ratio or floating window by `(dx, dy)` logical pixels.
    Resize {
        dx: f64,
        dy: f64,
    },
    /// Close the currently focused window (`xdg_toplevel.close`).
    CloseActive,
    MinimizeFocused,
    /// An omitted id restores the most recently minimized toplevel.
    RestoreMinimized {
        id: Option<u64>,
    },
    CloseMinimized {
        id: u64,
    },
    /// Close a specific mapped window by its arena FFI identifier.
    CloseWindow {
        id: u64,
    },
    /// Toggle the active window between `Tiled` and `Floating`.
    ToggleFloating,
    /// Toggle the active window into or out of `Fullscreen`.
    ToggleFullscreen,
    /// Switch the focused output to numbered workspace `1..=10`.
    Workspace {
        index: u8,
    },
    ToggleWorkspaceMode,
    /// No id targets the active workspace. No mode clears the override.
    SetWorkspaceMode {
        id: Option<u64>,
        mode: Option<WorkspaceMode>,
    },
    /// Move the focused window to numbered workspace `1..=10`.
    MoveToWorkspace {
        index: u8,
        follow: bool,
    },
    /// Toggle named scratchpad/special overlay workspace (e.g., `"scratch"`).
    ToggleSpecial {
        name: String,
    },
    /// Move the focused window to a named special workspace.
    MoveToSpecial {
        name: String,
        follow: bool,
    },
    /// Spawn an external command with `WAYLAND_DISPLAY` and `SOOPR_SOCKET` injected.
    Spawn {
        command: Vec<String>,
    },
    /// Switch the active keybind submap (`"default"` resets to the root keymap).
    Submap {
        name: String,
    },
    /// Control output DPMS power state (`on`, `off`, or `toggle`).
    Dpms {
        state: DpmsAction,
    },
    /// Gracefully stop the `sooprwm` event loop.
    Exit,
}

/// Top-level client-to-compositor NDJSON request (`02_WM_SPEC.md` §5.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", content = "args", rename_all = "snake_case")]
pub enum Request {
    Version,
    Outputs,
    Workspaces,
    WorkspaceModes,
    Windows,
    Minimized,
    ActiveWindow,
    Layers,
    Dispatch(Action),
    ReloadConfig,
    /// Mutate a single dotted key in `soopr.toml` via `toml_edit` (format-preserving).
    SetConfig {
        dotted_key: String,
        toml_value: String,
        persist: bool,
    },
    /// Sent by `sooprtheme` or `sooprctl` to replace GPU shader color uniforms (`< 0.1 ms`).
    ApplyTheme(ThemeGpuUniforms),
    /// Upgrades the connection into a one-way NDJSON event stream preceded by 4 initial snapshots.
    EventStream,
}
