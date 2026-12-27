use serde::{Deserialize, Serialize};

/// Logical coordinate rectangle exposed in IPC query and event DTOs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct RectInfo {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Snapshot of a connected output / monitor (`sooprctl monitors`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputInfo {
    pub id: u64,
    pub name: String,
    pub make: String,
    pub model: String,
    pub serial_number: String,
    pub physical_width_px: i32,
    pub physical_height_px: i32,
    pub refresh_mhz: i32,
    pub scale: f64,
    pub logical_rect: RectInfo,
    pub working_area: RectInfo,
    pub active_workspace_id: Option<u64>,
    pub active_workspace_name: Option<String>,
    pub focused: bool,
    pub dpms_on: bool,
}

/// Snapshot of a regular (`1..=10`) or special (`special:<name>`) workspace (`sooprctl workspaces`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub id: u64,
    pub name: String,
    pub index: Option<u8>,
    pub is_special: bool,
    pub output: Option<String>,
    pub is_active: bool,
    pub is_focused: bool,
    pub is_urgent: bool,
    pub window_count: usize,
    pub focused_window_id: Option<u64>,
}

/// A separate snapshot keeps the original workspaces query and event format stable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceModes {
    pub default_mode: crate::WorkspaceMode,
    pub workspaces: Vec<WorkspaceModeInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceModeInfo {
    pub id: u64,
    pub name: String,
    pub active: bool,
    pub effective_mode: crate::WorkspaceMode,
    pub mode_override: Option<crate::WorkspaceMode>,
    pub workspace_windows: usize,
    pub popup_windows: usize,
}

/// Shelf entries are independent of workspace placement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinimizedWindow {
    pub id: u64,
    pub app_id: String,
    pub title: String,
    pub tier: String,
}

/// Exclusive window placement mode reported over IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowModeInfo {
    Tiled,
    Floating,
    Fullscreen,
}

/// Snapshot of a managed client window (`sooprctl clients` / `sooprctl activewindow`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: u64,
    pub app_id: String,
    pub title: String,
    pub tag: Option<String>,
    pub description: Option<String>,
    pub icon_name: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub minimized: bool,
    #[serde(default)]
    pub sticky: bool,
    #[serde(default)]
    pub always_on_top: bool,
    pub workspace_id: Option<u64>,
    pub workspace_name: Option<String>,
    pub output: Option<String>,
    pub mode: WindowModeInfo,
    pub rect: RectInfo,
    pub is_focused: bool,
    pub is_urgent: bool,
    pub is_mapped: bool,
}

/// `wlr-layer-shell-v1` Z-depth layer level reported over IPC (`sooprctl layers`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerLevelInfo {
    Background,
    Bottom,
    Top,
    Overlay,
}

/// `wlr-layer-shell-v1` keyboard interactivity mode reported over IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerInteractivityInfo {
    None,
    Exclusive,
    OnDemand,
}

/// Snapshot of a mapped `wlr-layer-shell-v1` surface (`sooprctl layers`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerInfo {
    pub output: String,
    pub namespace: String,
    pub layer: LayerLevelInfo,
    pub keyboard_interactivity: LayerInteractivityInfo,
    pub exclusive_zone: i32,
    pub rect: RectInfo,
    pub is_focused: bool,
}

/// Wire reply envelope returned for every one-shot [`crate::Request`] (`02_WM_SPEC.md` §5.2).
pub type Reply = Result<Response, String>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformanceStatus {
    pub profile: String,
    pub effective_profile: String,
    pub detected_tier: String,
    pub gpu_renderer: String,
    pub cpu_model: String,
    pub blur_passes: u8,
    /// Downsample divisor (4 = quarter resolution).
    pub blur_scale: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NightLightStatus {
    pub enabled: bool,
    pub temperature_k: u16,
}

/// A point-in-time system sample. Rates use monotonic elapsed time.
/// Unavailable hardware sensors serialize as null.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SysmonSample {
    /// Unix epoch in milliseconds.
    pub timestamp_ms: u64,
    pub cpu_percent: u8,
    /// Logical CPU number is the array index.
    pub per_core_percent: Box<[u8]>,
    pub cpu_temp_c: Option<f32>,
    pub cpu_freq_mhz: Option<u32>,
    pub ram_used_bytes: u64,
    pub ram_cached_bytes: u64,
    pub ram_free_bytes: u64,
    pub swap_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub disk_read_bytes_per_sec: u64,
    pub disk_write_bytes_per_sec: u64,
    pub net_rx_bytes_per_sec: u64,
    pub net_tx_bytes_per_sec: u64,
    pub gpu_busy_percent: Option<u8>,
    pub gpu_vram_used_bytes: Option<u64>,
    pub gpu_vram_total_bytes: Option<u64>,
    pub gpu_temp_c: Option<f32>,
}

/// Successful compositor response payload (`02_WM_SPEC.md` §5.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Response {
    Handled,
    Version {
        version: String,
        commit: String,
        smithay_rev: String,
    },
    Outputs(Vec<OutputInfo>),
    Workspaces(Vec<WorkspaceInfo>),
    WorkspaceModes(WorkspaceModes),
    DockStatus {
        active: bool,
    },
    CaffeineStatus {
        enabled: bool,
    },
    SysmonHistory(Vec<SysmonSample>),
    PerfStatus(PerformanceStatus),
    NightLightStatus(NightLightStatus),
    Windows(Vec<WindowInfo>),
    Minimized(Vec<MinimizedWindow>),
    ActiveWindow(Option<WindowInfo>),
    Layers(Vec<LayerInfo>),
    Shortcuts(serde_json::Value),
}
