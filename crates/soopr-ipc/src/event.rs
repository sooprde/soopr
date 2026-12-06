use serde::{Deserialize, Serialize};

use crate::{
    ThemeGpuUniforms,
    response::{OutputInfo, WindowInfo, WorkspaceInfo},
};

/// Asynchronous NDJSON event emitted to `Request::EventStream` subscribers (`02_WM_SPEC.md` §5.2–5.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "payload", rename_all = "snake_case")]
pub enum Event {
    // --- 4 Initial Snapshot Events (emitted in exact order immediately after `Reply::Ok(Handled)`) ---
    OutputsChanged {
        outputs: Vec<OutputInfo>,
    },
    WorkspacesChanged {
        workspaces: Vec<WorkspaceInfo>,
    },
    WindowsChanged {
        windows: Vec<WindowInfo>,
    },
    ThemeChanged {
        theme: ThemeGpuUniforms,
    },

    // --- Incremental Delta Events ---
    WorkspaceActivated {
        id: u64,
        name: String,
        output: String,
        focused: bool,
    },
    WindowOpenedOrChanged {
        window: WindowInfo,
    },
    WindowClosed {
        id: u64,
    },
    WindowFocusChanged {
        id: Option<u64>,
    },
    WindowUrgencyChanged {
        id: u64,
        urgent: bool,
    },
    KeyboardLayoutChanged {
        layout_name: String,
        index: u32,
    },
    SubmapChanged {
        name: String,
    },
    ConfigReloaded,
    ConfigReloadFailed {
        error: String,
    },
}
