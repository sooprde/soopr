use std::{
    collections::BTreeMap,
    fmt, fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Deserializer, Serialize};
use soopr_core::{
    layout::LayoutParams,
    rules::{
        BlurMode, LayerRuleSpec, OpacityPair, RuleCompileError, RuleEngine, WindowRuleSpec,
        WorkspaceTargetSpec,
    },
};

use crate::keybind::{
    BindAction, CompiledKeymap, KeybindConfigEntry, KeybindParseError, MouseBindConfigEntry,
    default_locked_binds, default_mouse_binds, default_repeatable_binds,
    default_repeatable_locked_binds,
};

/// Maximum permitted `include = [...]` nesting depth (`02_WM_SPEC.md` §4.3 & Hard Rule #4).
pub const MAX_INCLUDE_DEPTH: usize = 4;

/// Upper bound (px) for unbounded-but-finite geometry that survives `SooprConfig::sanitize()`:
/// `corner_radius`, `shadow.radius`, `shadow.spread`, `shadow.offset`, window-rule `size`/`rounding`
/// and layer-rule `geometry_corner_radius`. Beyond this the `as i64`/`as u32` casts in the geometry
/// path saturate to `i64::MAX` instead of producing a usable layout.
pub const MAX_GEOMETRY_PX: f64 = 4096.0;

/// Upper bound (px) for gaps and border widths.
pub const MAX_BORDER_GAP_PX: f64 = 64.0;

/// Upper bound for `output.scale`; mirrors `soopr_core::geometry::OutputScale::MIN_SCALE` on the low side.
pub const MAX_OUTPUT_SCALE: f64 = 8.0;

/// Upper bound on the number of `window_rule` entries retained by `SooprConfig::sanitize()`.
/// A client-controlled window title is matched against every rule on every title change, so the
/// rule count bounds the per-event cost of `RuleEngine::evaluate_dynamic`.
pub const MAX_WINDOW_RULES: usize = 256;

/// Byte bound on a client-supplied `app_id` / layer `namespace` kept for window-rule matching.
/// Titles are exempt: they are rendered verbatim by the decoration/IPC path and are only truncated
/// on the way into the matcher.
pub const MAX_MATCH_SUBJECT_BYTES: usize = 4 * 1024;

/// Byte bound on a client-supplied window title kept for window-rule matching.
pub const MAX_MATCH_TITLE_BYTES: usize = 4 * 1024;

/// Truncates `raw` to at most `limit` bytes on a UTF-8 char boundary.
/// Returns `raw` unchanged (no allocation) when it already fits.
pub fn truncate_subject_to(raw: &str, limit: usize) -> &str {
    if raw.len() <= limit {
        return raw;
    }
    let mut end = limit;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw.get(..end).unwrap_or(raw)
}

/// Truncates `raw` to at most [`MAX_MATCH_SUBJECT_BYTES`] bytes on a UTF-8 char boundary.
pub fn truncate_match_subject(raw: &str) -> &str {
    truncate_subject_to(raw, MAX_MATCH_SUBJECT_BYTES)
}

/// Truncates a window title to at most [`MAX_MATCH_TITLE_BYTES`] bytes.
pub fn truncate_match_title(raw: &str) -> &str {
    truncate_subject_to(raw, MAX_MATCH_TITLE_BYTES)
}

/// Structured configuration error preserving file path and 1-indexed `(line, column)` diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Io {
        path: PathBuf,
        message: String,
    },
    TomlSyntax {
        path: PathBuf,
        line: usize,
        column: usize,
        message: String,
    },
    TomlSchema {
        path: PathBuf,
        message: String,
    },
    IncludeDepthExceeded {
        path: PathBuf,
        max_depth: usize,
    },
    IncludeCycle {
        path: PathBuf,
    },
    InvalidRule(RuleCompileError),
    InvalidKeybind(KeybindParseError),
    EditError(String),
}

impl ConfigError {
    #[must_use]
    pub const fn line(&self) -> Option<usize> {
        match self {
            Self::TomlSyntax { line, .. } => Some(*line),
            _ => None,
        }
    }

    #[must_use]
    pub const fn column(&self) -> Option<usize> {
        match self {
            Self::TomlSyntax { column, .. } => Some(*column),
            _ => None,
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => {
                write!(f, "failed to read `{}`: {message}", path.display())
            }
            Self::TomlSyntax {
                path,
                line,
                column,
                message,
            } => {
                write!(
                    f,
                    "TOML syntax error in `{}` at line {line}, column {column}: {message}",
                    path.display()
                )
            }
            Self::TomlSchema { path, message } => {
                write!(
                    f,
                    "invalid configuration in `{}`: {message}",
                    path.display()
                )
            }
            Self::IncludeDepthExceeded { path, max_depth } => {
                write!(
                    f,
                    "`include` nesting exceeded maximum depth of {max_depth} while loading `{}`",
                    path.display()
                )
            }
            Self::IncludeCycle { path } => {
                write!(
                    f,
                    "circular `include` cycle detected at `{}`",
                    path.display()
                )
            }
            Self::InvalidRule(err) => write!(f, "{err}"),
            Self::InvalidKeybind(err) => write!(f, "invalid keybind: {err}"),
            Self::EditError(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Variable refresh rate policy (`02_WM_SPEC.md` §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VrrPolicy {
    Off,
    On,
    #[default]
    OnDemand,
}

/// Pointer focus tracking mode (`02_WM_SPEC.md` §3.2 & §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FollowMouseMode {
    Click,
    #[default]
    Hover,
    Sloppy,
}

/// Global fallback. Workspace overrides live only for the lifetime of a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    pub default_mode: String,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            default_mode: "floating".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowTier {
    /// A workspace-local application, including ones that initially float.
    Workspace,
    /// A dialog or shell surface. Standalone shell popups follow the output.
    Popup,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    /// Executable name or argv for spawn_terminal and Terminal=true desktop entries.
    #[serde(deserialize_with = "terminal_command")]
    pub terminal: Vec<String>,
    pub layout: String,
    pub gaps_in: f64,
    pub gaps_out: f64,
    pub border_width: f64,
    pub border_angle_deg: f64,
    pub vrr: VrrPolicy,
    pub workspace_auto_back_and_forth: bool,
    pub render_drm_device: Option<String>,
}

fn terminal_command<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<String>, D::Error> {
    let args = match toml::Value::deserialize(de)? {
        toml::Value::String(program) => vec![program],
        toml::Value::Array(values) => values
            .iter()
            .map(|v| v.as_str().map(String::from))
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    if args.first().is_some_and(|s| !s.trim().is_empty()) && !args.iter().any(|s| s.contains('\0'))
    {
        Ok(args)
    } else {
        Ok(GeneralConfig::default().terminal)
    }
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            terminal: vec![String::from("kitty")],
            layout: String::from("dwindle"),
            gaps_in: 5.0,
            gaps_out: 10.0,
            border_width: 2.0,
            border_angle_deg: 45.0,
            vrr: VrrPolicy::OnDemand,
            workspace_auto_back_and_forth: false,
            render_drm_device: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DwindleConfig {
    pub smart_split: bool,
    pub preserve_split: bool,
    pub default_split_ratio: f64,
}

impl Default for DwindleConfig {
    fn default() -> Self {
        Self {
            smart_split: true,
            preserve_split: true,
            default_split_ratio: 0.50,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShadowConfig {
    pub enabled: bool,
    pub radius: f64,
    pub spread: f64,
    pub offset: [f64; 2],
    pub opacity_active: f32,
    pub opacity_inactive: f32,
}

impl Default for ShadowConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            radius: 18.0,
            spread: 2.0,
            offset: [0.0, 4.0],
            opacity_active: 0.45,
            opacity_inactive: 0.22,
        }
    }
}

fn deserialize_clamped_blur_passes<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = i64::deserialize(deserializer)?;
    Ok(raw.clamp(1, 8) as u8)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BlurConfig {
    pub enabled: bool,
    pub default_window_mode: BlurMode,
    #[serde(deserialize_with = "deserialize_clamped_blur_passes")]
    pub passes: u8,
    pub offset: f64,
    pub noise: f32,
    pub saturation: f32,
    pub xray_animated_policy: String,
}

impl Default for BlurConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            default_window_mode: BlurMode::Xray,
            passes: 5,
            offset: 3.0,
            noise: 0.02,
            saturation: 1.35,
            xray_animated_policy: String::from("throttle-30fps"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DecorationConfig {
    pub corner_radius: f64,
    pub dim_special: f32,
    /// Optional override alias for `general.border_width` (`sooprctl config set decoration.border_width ...`).
    pub border_width: Option<f64>,
    /// Optional override alias for `general.border_angle_deg`.
    pub border_angle_deg: Option<f64>,
    pub shadow: ShadowConfig,
    pub blur: BlurConfig,
}

impl Default for DecorationConfig {
    fn default() -> Self {
        Self {
            corner_radius: 10.0,
            dim_special: 0.25,
            border_width: None,
            border_angle_deg: None,
            shadow: ShadowConfig::default(),
            blur: BlurConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimationTrackConfig {
    pub curve: String,
    pub duration_ms: u32,
    pub style: Option<String>,
}

impl Default for AnimationTrackConfig {
    fn default() -> Self {
        Self {
            curve: String::from("snappy"),
            duration_ms: 200,
            style: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimationsConfig {
    pub duration_scale: f64,
    pub enabled: bool,
    pub curves: BTreeMap<String, [f64; 4]>,
    pub window_open: AnimationTrackConfig,
    pub window_close: AnimationTrackConfig,
    pub window_move: AnimationTrackConfig,
    pub workspace: AnimationTrackConfig,
    pub fade: AnimationTrackConfig,
}

impl Default for AnimationsConfig {
    fn default() -> Self {
        let mut curves = BTreeMap::new();
        curves.insert(String::from("snappy"), [0.05, 0.90, 0.10, 1.00]);
        curves.insert(String::from("workspace-slide"), [0.25, 0.9, 0.30, 1.]);
        curves.insert(String::from("smooth"), [0.25, 1.00, 0.50, 1.00]);
        curves.insert(String::from("overshoot"), [0.05, 0.90, 0.10, 1.08]);

        Self {
            enabled: true,
            curves,
            duration_scale: 1.,
            window_open: AnimationTrackConfig {
                curve: String::from("overshoot"),
                duration_ms: 220,
                style: Some(String::from("popin-85")),
            },
            window_close: AnimationTrackConfig {
                curve: String::from("snappy"),
                duration_ms: 160,
                style: Some(String::from("popin-90")),
            },
            window_move: AnimationTrackConfig {
                curve: String::from("snappy"),
                duration_ms: 200,
                style: None,
            },
            workspace: AnimationTrackConfig {
                curve: String::from("workspace-slide"),
                duration_ms: 360,
                style: Some(String::from("slide")),
            },
            fade: AnimationTrackConfig {
                curve: String::from("smooth"),
                duration_ms: 150,
                style: None,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    pub shake_cursor: bool,
    #[serde(deserialize_with = "deserialize_shake_size")]
    pub shake_cursor_max_size: u32,
    pub numlock_by_default: bool,
    pub kb_layout: String,
    pub kb_variant: String,
    pub kb_model: String,
    pub kb_options: String,
    pub repeat_delay_ms: i32,
    pub repeat_rate_hz: i32,
    pub follow_mouse: FollowMouseMode,
    pub accel_speed: f64,
    pub scroll_factor: f64,
    pub natural_scroll: bool,
    pub accel_speed_touchpad: f64,
    pub scroll_factor_touchpad: f64,
    /// Old configurations used the same acceleration profile for both devices.
    pub accel_profile_touchpad: Option<String>,
    pub natural_scroll_touchpad: bool,
    pub tap_to_click: bool,
    pub accel_profile: String,
}

pub const DEFAULT_CURSOR_SIZE: u32 = 34;
pub const MAX_SHAKE_SIZE: u32 = 1000;

fn deserialize_shake_size<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    Ok(i64::deserialize(d)?.clamp(96, i64::from(MAX_SHAKE_SIZE)) as u32)
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            shake_cursor: true,
            shake_cursor_max_size: 450,
            numlock_by_default: true,
            kb_layout: String::from("us"),
            kb_variant: String::new(),
            kb_model: String::new(),
            kb_options: String::new(),
            repeat_delay_ms: 220,
            repeat_rate_hz: 35,
            follow_mouse: FollowMouseMode::Hover,
            accel_speed: 0.,
            scroll_factor: 1.,
            natural_scroll: false,
            accel_speed_touchpad: 0.,
            scroll_factor_touchpad: 1.,
            accel_profile_touchpad: None,
            natural_scroll_touchpad: true,
            tap_to_click: true,
            accel_profile: String::from("adaptive"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutostartConfig {
    pub commands: Vec<Vec<String>>,
    /// Override the hypridle login entry without rewriting other autostart commands.
    pub idle_enabled: Option<bool>,
}

/// Top-bar polarity selection policy (`"theme"` follows active theme polarity; `"dark"` forces a dark scrim).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BarPolarityPolicy {
    #[default]
    Theme,
    Dark,
}

impl BarPolarityPolicy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Theme => "theme",
            Self::Dark => "dark",
        }
    }
}

/// Local time display preferences shared by Settings and Waybar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClockConfig {
    pub use_24h: bool,
    pub show_seconds: bool,
}

/// Sampling policy for moving wallpapers. Static media never needs a frame loop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WallpaperColors {
    #[default]
    Static,
    Adaptive,
    Live,
}

/// Curated theme cycle list & adaptive top-bar polarity configuration (`[theme]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    pub wallpaper_colors: WallpaperColors,
    pub wallpaper_speed: f64,
    pub signin_wallpaper: bool,
    /// Initial selection when the theme engine has no saved state.
    #[serde(deserialize_with = "deserialize_preset")]
    pub preset: String,
    #[serde(deserialize_with = "deserialize_cycle")]
    pub presets: Vec<String>,
    pub bar_polarity: BarPolarityPolicy,
    pub surface_style: String,
    #[serde(alias = "surface_opacity", deserialize_with = "deserialize_opacity")]
    pub glass_opacity: Option<f32>,
    pub cursor_size: Option<u32>,
}

fn deserialize_opacity<'de, D: Deserializer<'de>>(de: D) -> Result<Option<f32>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Opacity {
        Fraction(f32),
        Percent(String),
    }
    match Opacity::deserialize(de)? {
        Opacity::Fraction(v) => Ok(Some(v)),
        Opacity::Percent(text) => text
            .trim()
            .strip_suffix('%')
            .and_then(|s| s.trim().parse::<f32>().ok())
            .map(|v| Some(v / 100.))
            .ok_or_else(|| serde::de::Error::custom("expected a decimal or percentage opacity")),
    }
}

fn canonical_preset(name: &str) -> &str {
    match name.trim() {
        "adaptive" | "rose-pine" => "dark",
        name => name,
    }
}

fn deserialize_preset<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    Ok(canonical_preset(&String::deserialize(de)?).to_owned())
}

fn deserialize_cycle<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<String>, D::Error> {
    let presets = Vec::<String>::deserialize(de)?;
    // Upgrade the previous shipped cycle as a unit so Light stays reachable.
    if presets
        == [
            "adaptive",
            "rose-pine",
            "catppuccin-mocha",
            "catppuccin-latte",
        ]
    {
        return Ok(ThemeConfig::default().presets);
    }
    let mut cycle = Vec::new();
    for preset in presets {
        let name = canonical_preset(&preset);
        if !name.is_empty() && !cycle.iter().any(|existing| existing == name) {
            cycle.push(name.to_owned());
        }
    }
    Ok(cycle)
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            preset: String::from("dark"),
            presets: vec![
                String::from("dark"),
                String::from("light"),
                String::from("catppuccin-mocha"),
                String::from("catppuccin-latte"),
            ],
            bar_polarity: BarPolarityPolicy::Theme,
            surface_style: String::from("glass"),
            glass_opacity: None,
            wallpaper_colors: WallpaperColors::Static,
            wallpaper_speed: 1.,
            signin_wallpaper: false,
            cursor_size: Some(DEFAULT_CURSOR_SIZE),
        }
    }
}

/// Declarative output rotation/reflection transform (`[[output]].transform`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OutputTransformSpec {
    #[default]
    #[serde(rename = "normal", alias = "0")]
    Normal,
    #[serde(rename = "90")]
    Rotate90,
    #[serde(rename = "180")]
    Rotate180,
    #[serde(rename = "270")]
    Rotate270,
    #[serde(rename = "flipped")]
    Flipped,
    #[serde(rename = "flipped-90", alias = "flipped_90")]
    Flipped90,
    #[serde(rename = "flipped-180", alias = "flipped_180")]
    Flipped180,
    #[serde(rename = "flipped-270", alias = "flipped_270")]
    Flipped270,
}

impl OutputTransformSpec {
    /// Parses a transform string (`"normal"`, `"90"`, `"180"`, `"270"`, `"flipped"`, `"flipped-90"`, ...).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "normal" | "0" => Ok(Self::Normal),
            "90" | "rotate-90" => Ok(Self::Rotate90),
            "180" | "rotate-180" => Ok(Self::Rotate180),
            "270" | "rotate-270" => Ok(Self::Rotate270),
            "flipped" => Ok(Self::Flipped),
            "flipped-90" | "flipped_90" => Ok(Self::Flipped90),
            "flipped-180" | "flipped_180" => Ok(Self::Flipped180),
            "flipped-270" | "flipped_270" => Ok(Self::Flipped270),
            other => Err(format!(
                "invalid output transform `{other}` (expected normal, 90, 180, 270, flipped, flipped-90, flipped-180, or flipped-270)"
            )),
        }
    }
}

/// Parsed `[[output]].mode` selector (`"preferred"`, `"1920x1080"`, or `"2560x1440@240"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputModeSelector {
    Preferred,
    Resolution {
        width: u16,
        height: u16,
    },
    ResolutionRefresh {
        width: u16,
        height: u16,
        refresh_mhz: u32,
    },
}

impl OutputModeSelector {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("preferred")
            || trimmed.eq_ignore_ascii_case("auto")
        {
            return Ok(Self::Preferred);
        }

        let (res_part, refresh_part) = match trimmed.split_once('@') {
            Some((res, hz)) => (res.trim(), Some(hz.trim())),
            None => (trimmed, None),
        };

        let Some((w_str, h_str)) = res_part
            .split_once('x')
            .or_else(|| res_part.split_once('X'))
        else {
            return Err(format!(
                "invalid output mode `{trimmed}` (expected `preferred`, `WxH`, or `WxH@Hz`)"
            ));
        };

        let width = w_str
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|&w| w > 0)
            .ok_or_else(|| format!("invalid output mode width in `{trimmed}`"))?;
        let height = h_str
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|&h| h > 0)
            .ok_or_else(|| format!("invalid output mode height in `{trimmed}`"))?;

        if let Some(hz_raw) = refresh_part {
            let numeric = hz_raw
                .strip_suffix("Hz")
                .or_else(|| hz_raw.strip_suffix("hz"))
                .or_else(|| hz_raw.strip_suffix("HZ"))
                .unwrap_or(hz_raw)
                .trim();
            let hz = numeric
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 1.0 && *v <= 1_000.0)
                .ok_or_else(|| format!("invalid output refresh rate in `{trimmed}`"))?;
            let refresh_mhz = (hz * 1_000.0).round() as u32;
            Ok(Self::ResolutionRefresh {
                width,
                height,
                refresh_mhz,
            })
        } else {
            Ok(Self::Resolution { width, height })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputConfigEntry {
    pub match_name: String,
    #[serde(default = "default_output_mode")]
    pub mode: String,
    #[serde(default = "default_output_scale")]
    pub scale: f64,
    #[serde(default)]
    pub position: Option<[i32; 2]>,
    #[serde(default = "default_output_transform")]
    pub transform: String,
}

impl OutputConfigEntry {
    pub fn parsed_mode(&self) -> Result<OutputModeSelector, String> {
        OutputModeSelector::parse(&self.mode)
    }

    pub fn parsed_transform(&self) -> Result<OutputTransformSpec, String> {
        OutputTransformSpec::parse(&self.transform)
    }
}

fn default_output_mode() -> String {
    String::from("preferred")
}

const fn default_output_scale() -> f64 {
    1.0
}

fn default_output_transform() -> String {
    String::from("normal")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum RawWorkspaceTarget {
    Number(u8),
    Named(String),
}

fn deserialize_optional_workspace_target<'de, D>(
    deserializer: D,
) -> Result<Option<WorkspaceTargetSpec>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<RawWorkspaceTarget>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(RawWorkspaceTarget::Number(n)) => {
            if (1..=10).contains(&n) {
                Ok(Some(WorkspaceTargetSpec::Number(n)))
            } else {
                Err(serde::de::Error::custom(format!(
                    "workspace number `{n}` out of range 1..=10"
                )))
            }
        }
        Some(RawWorkspaceTarget::Named(s)) => {
            let trimmed = s.trim();
            if let Some(spec) = trimmed.strip_prefix("special:") {
                Ok(Some(WorkspaceTargetSpec::Special(String::from(
                    spec.trim(),
                ))))
            } else if let Ok(n) = trimmed.parse::<u8>()
                && (1..=10).contains(&n)
            {
                Ok(Some(WorkspaceTargetSpec::Number(n)))
            } else {
                Ok(Some(WorkspaceTargetSpec::Special(String::from(trimmed))))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum RawOpacityConfig {
    Uniform(f32),
    Pair(OpacityPair),
}

fn deserialize_optional_opacity<'de, D>(deserializer: D) -> Result<Option<OpacityPair>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<RawOpacityConfig>::deserialize(deserializer)?;
    Ok(opt.map(|raw| match raw {
        RawOpacityConfig::Uniform(v) => OpacityPair {
            active: v,
            inactive: v,
        }
        .sanitized(),
        RawOpacityConfig::Pair(pair) => pair.sanitized(),
    }))
}

/// Accept the convenience switch while preserving explicit live/xray modes.
fn deserialize_rule_blur<'de, D: Deserializer<'de>>(de: D) -> Result<Option<BlurMode>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RuleBlur {
        Enabled(bool),
        Mode(BlurMode),
    }
    Ok(Some(match RuleBlur::deserialize(de)? {
        RuleBlur::Enabled(true) => BlurMode::Live,
        RuleBlur::Enabled(false) => BlurMode::None,
        RuleBlur::Mode(mode) => mode,
    }))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowRuleConfigEntry {
    pub decoration: Option<DecorationRule>,
    pub match_app_id: Option<String>,
    pub match_title: Option<String>,
    #[serde(default)]
    pub tier: Option<WindowTier>,
    pub float: Option<bool>,
    pub tile: Option<bool>,
    pub fullscreen: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_workspace_target")]
    pub workspace: Option<WorkspaceTargetSpec>,
    pub size: Option<[f64; 2]>,
    pub center: Option<bool>,
    pub anchor: Option<WindowAnchor>,
    pub monitor: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_opacity")]
    pub opacity: Option<OpacityPair>,
    #[serde(default, deserialize_with = "deserialize_rule_blur")]
    pub blur: Option<BlurMode>,
    pub rounding: Option<f64>,
    pub no_shadow: Option<bool>,
    pub border_color: Option<[f32; 4]>,
    pub vrr: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowAnchor {
    TopLeft,
    TopRight,
    TopCursor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecorationRule {
    Ssd,
    Csd,
}

/// Precompiled compositor-only fields, evaluated alongside the core placement rules.
#[derive(Debug, Clone)]
pub struct PlacementRule {
    pub decoration: Option<DecorationRule>,
    app: Option<regex::Regex>,
    title: Option<regex::Regex>,
    pub tier: Option<WindowTier>,
    pub anchor: Option<WindowAnchor>,
}

impl PlacementRule {
    fn compile(rule: &WindowRuleConfigEntry) -> Result<Self, regex::Error> {
        Ok(Self {
            app: rule
                .match_app_id
                .as_deref()
                .map(regex::Regex::new)
                .transpose()?,
            title: rule
                .match_title
                .as_deref()
                .map(regex::Regex::new)
                .transpose()?,
            decoration: rule.decoration,
            tier: rule.tier,
            anchor: rule.anchor,
        })
    }

    #[must_use]
    pub fn matches(&self, app_id: &str, title: &str) -> bool {
        self.app
            .as_ref()
            .is_none_or(|re| re.is_match(truncate_match_subject(app_id)))
            && self
                .title
                .as_ref()
                .is_none_or(|re| re.is_match(truncate_match_title(title)))
    }
}

impl WindowRuleConfigEntry {
    #[must_use]
    pub fn anchors_top_right(&self, app_id: &str, title: &str) -> bool {
        self.anchor == Some(WindowAnchor::TopRight)
            && PlacementRule::compile(self).is_ok_and(|rule| rule.matches(app_id, title))
    }

    #[must_use]
    pub fn to_core_spec(&self) -> WindowRuleSpec {
        WindowRuleSpec {
            match_app_id: self.match_app_id.clone(),
            match_title: self.match_title.clone(),
            float: self.float,
            tile: self.tile,
            fullscreen: self.fullscreen,
            workspace: self.workspace.clone(),
            size: self.size.map(|[w, h]| (w, h)),
            center: self.center,
            monitor: self.monitor.clone(),
            opacity: self.opacity,
            blur: self.blur,
            rounding: self.rounding,
            no_shadow: self.no_shadow,
            border_color: self.border_color,
            vrr: self.vrr,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerRuleConfigEntry {
    pub match_namespace: Option<String>,
    #[serde(default, deserialize_with = "deserialize_rule_blur")]
    pub blur: Option<BlurMode>,
    pub ignore_alpha: Option<f32>,
    #[serde(default)]
    pub rounding: Option<f32>,
    pub geometry_corner_radius: Option<f64>,
}

impl LayerRuleConfigEntry {
    #[must_use]
    pub fn to_core_spec(&self) -> LayerRuleSpec {
        LayerRuleSpec {
            match_namespace: self.match_namespace.clone(),
            blur: self.blur,
            ignore_alpha: self.ignore_alpha,
            geometry_corner_radius: self.rounding.map(f64::from).or(self.geometry_corner_radius),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdleConfig {
    /// Zero disables automatic locking and idle DPMS.
    pub lock_timeout_secs: u64,
}

impl Default for IdleConfig {
    fn default() -> Self {
        Self {
            lock_timeout_secs: 300,
        }
    }
}

pub const MAX_IDLE_SECS: u64 = 12 * 3600;

fn default_profile() -> String {
    "auto".into()
}

fn default_tier() -> String {
    "balanced".into()
}

const fn default_enabled() -> bool {
    true
}

const fn default_resize_zone() -> u16 {
    8
}

const fn default_resize_hz() -> u16 {
    60
}

const fn default_snap_threshold() -> u16 {
    12
}

const fn default_temperature() -> u16 {
    4500
}

/// An omitted factor follows the tier. An explicit factor overrides its scale.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerformanceConfig {
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default = "default_tier")]
    pub detected_tier: String,
    #[serde(default)]
    pub blur_downsample_factor: Option<u8>,
    #[serde(default = "default_enabled")]
    pub blur_cache_enabled: bool,
    #[serde(default = "default_enabled")]
    pub strict_damage_tracking: bool,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self {
            profile: default_profile(),
            detected_tier: default_tier(),
            blur_downsample_factor: None,
            blur_cache_enabled: default_enabled(),
            strict_damage_tracking: default_enabled(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FloatingConfig {
    #[serde(default = "default_resize_zone")]
    pub edge_resize_zone_px: u16,
    #[serde(default = "default_resize_hz")]
    pub resize_configure_throttle_hz: u16,
    #[serde(default = "default_enabled")]
    pub snapping_enabled: bool,
    #[serde(default = "default_snap_threshold")]
    pub snap_edge_threshold_px: u16,
    #[serde(default = "default_enabled")]
    pub snap_corner_quadrants: bool,
    #[serde(default = "default_enabled")]
    pub smart_unsnap: bool,
}

impl Default for FloatingConfig {
    fn default() -> Self {
        Self {
            edge_resize_zone_px: default_resize_zone(),
            resize_configure_throttle_hz: default_resize_hz(),
            snapping_enabled: default_enabled(),
            snap_edge_threshold_px: default_snap_threshold(),
            snap_corner_quadrants: default_enabled(),
            smart_unsnap: default_enabled(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NightLightConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_temperature")]
    pub temperature_k: u16,
}

impl NightLightConfig {
    #[must_use]
    pub fn active(self) -> bool {
        self.enabled && self.temperature_k < 6500
    }
}

impl Default for NightLightConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            temperature_k: default_temperature(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockMode {
    Off,
    #[default]
    Intellihide,
    AlwaysVisible,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiquidLevel {
    Off,
    Subtle,
    #[default]
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockConfig {
    pub enabled: bool,
    pub mode: DockMode,
    pub auto_hide_in_tiling: bool,
    pub search_pill: bool,
    pub liquid_fluid_level: LiquidLevel,
    pub pinned_apps: Vec<String>,
}

impl Default for DockConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: DockMode::Intellihide,
            auto_hide_in_tiling: true,
            search_pill: true,
            liquid_fluid_level: LiquidLevel::Full,
            pinned_apps: ["kitty", "firefox", "soopr-files", "soopr-settings", "soopy"]
                .map(String::from)
                .into(),
        }
    }
}

impl DockConfig {
    #[must_use]
    pub fn active(&self) -> bool {
        self.enabled && self.mode != DockMode::Off
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OsdConfig {
    pub enabled: bool,
    pub duration_ms: u32,
}

impl Default for OsdConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            duration_ms: 1500,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SwapMode {
    Zram,
    Zswap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SwapConfig {
    pub mode: SwapMode,
    pub zram_size_mb: u32,
    pub zswap_max_pool_percent: u32,
    pub swapfile_size_mb: u32,
}

impl Default for SwapConfig {
    fn default() -> Self {
        Self {
            mode: SwapMode::Zram,
            zram_size_mb: 4096,
            zswap_max_pool_percent: 20,
            swapfile_size_mb: 8192,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    pub bar_position: BarPosition,
    pub activate_linux_watermark: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DefaultApps {
    pub file_manager: String,
    pub file_picker: String,
}

impl Default for DefaultApps {
    fn default() -> Self {
        Self {
            file_manager: "soopr-files".into(),
            file_picker: "soopr-files".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BarPosition {
    #[default]
    Top,
    Left,
}

/// Root compositor configuration (`~/.config/soopr/soopr.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SooprConfig {
    pub include: Vec<String>,
    /// Solid background fallback color in `[r, g, b, a]` linear/sRGB `[0.0, 1.0]`.
    pub background_color: [f32; 4],
    #[serde(default)]
    pub performance: PerformanceConfig,
    pub appearance: AppearanceConfig,
    pub default_apps: DefaultApps,
    #[serde(default)]
    pub floating: FloatingConfig,
    #[serde(default)]
    pub night_light: NightLightConfig,
    #[serde(default)]
    pub dock: DockConfig,
    #[serde(default)]
    pub osd: OsdConfig,
    #[serde(default)]
    pub swap: SwapConfig,
    pub general: GeneralConfig,
    #[serde(default)]
    pub workspace: WorkspaceConfig,
    pub dwindle: DwindleConfig,
    pub decoration: DecorationConfig,
    pub animations: AnimationsConfig,
    pub input: InputConfig,
    pub theme: ThemeConfig,
    pub clock: ClockConfig,
    pub idle: IdleConfig,
    pub autostart: AutostartConfig,
    pub output: Vec<OutputConfigEntry>,
    pub window_rule: Vec<WindowRuleConfigEntry>,
    pub layer_rule: Vec<LayerRuleConfigEntry>,
    pub bind: Vec<KeybindConfigEntry>,
    pub binde: Vec<KeybindConfigEntry>,
    pub bindl: Vec<KeybindConfigEntry>,
    pub bindel: Vec<KeybindConfigEntry>,
    pub bindr: Vec<KeybindConfigEntry>,
    pub bindm: Vec<MouseBindConfigEntry>,
}

fn default_keybinds() -> Vec<KeybindConfigEntry> {
    let mut binds = crate::keybind::default_keybinds();
    binds.push(KeybindConfigEntry {
        submap: Default::default(),
        mods: vec![String::from("SUPER")],
        key: String::from("Space"),
        action: BindAction::Spawn(vec![String::from("soopr-launcher")]),
    });
    binds.push(KeybindConfigEntry {
        submap: Default::default(),
        mods: vec![String::from("SUPER")],
        key: String::from("e"),
        action: BindAction::Spawn(vec![String::from("soopr-files")]),
    });
    binds.push(KeybindConfigEntry {
        submap: Default::default(),
        mods: vec![String::from("SUPER")],
        key: String::from("v"),
        action: BindAction::Spawn(vec![String::from("soopr-clipboard")]),
    });
    binds.push(KeybindConfigEntry {
        submap: Default::default(),
        mods: vec!["SHIFT".into()],
        key: "Print".into(),
        action: BindAction::Spawn(vec!["soopr-record".into(), "toggle".into()]),
    });
    for (mods, key, mode) in [
        (vec![], "Print", "full"),
        (vec!["SUPER", "SHIFT"], "s", "region"),
        (vec!["ALT"], "Print", "window"),
        (vec!["SUPER"], "p", "region"),
    ] {
        binds.push(KeybindConfigEntry {
            submap: Default::default(),
            mods: mods.into_iter().map(String::from).collect(),
            key: key.into(),
            action: BindAction::Spawn(vec!["soopr-screenshot".into(), mode.into()]),
        });
    }
    binds
}

impl Default for SooprConfig {
    fn default() -> Self {
        Self {
            include: Vec::new(),
            background_color: [0.09, 0.09, 0.12, 1.0],
            performance: PerformanceConfig::default(),
            appearance: AppearanceConfig::default(),
            default_apps: DefaultApps::default(),
            floating: FloatingConfig::default(),
            night_light: NightLightConfig::default(),
            dock: DockConfig::default(),
            osd: OsdConfig::default(),
            swap: SwapConfig::default(),
            general: GeneralConfig::default(),
            workspace: WorkspaceConfig::default(),
            dwindle: DwindleConfig::default(),
            decoration: DecorationConfig::default(),
            animations: AnimationsConfig::default(),
            input: InputConfig::default(),
            theme: ThemeConfig::default(),
            clock: ClockConfig::default(),
            idle: IdleConfig::default(),
            autostart: AutostartConfig::default(),
            output: Vec::new(),
            window_rule: Vec::new(),
            layer_rule: Vec::new(),
            bind: default_keybinds(),
            binde: default_repeatable_binds(),
            bindl: default_locked_binds(),
            bindel: default_repeatable_locked_binds(),
            bindr: Vec::new(),
            bindm: default_mouse_binds(),
        }
    }
}

impl SooprConfig {
    fn resolve_terminal_binds(&mut self) {
        for binding in self
            .bind
            .iter_mut()
            .chain(&mut self.binde)
            .chain(&mut self.bindl)
            .chain(&mut self.bindel)
            .chain(&mut self.bindr)
        {
            if binding.action == BindAction::SpawnDefaultTerminal {
                binding.action = BindAction::Spawn(self.general.terminal.clone());
            }
        }
    }

    /// Clamps numerical fields into safe architectural bounds (`passes` in `1..=8`, non-negative gaps,
    /// valid XKB repeat rate/delay, clamped `dim_special`).
    ///
    /// Every finite-but-absurd value (`1e308`, `9.223372036854776e+18`, `4294967295.0`, …) is bounded
    /// here, because the geometry path casts these `f64` values with `as i64`/`as u32`, which saturates
    /// to `i64::MAX`/`u32::MAX` and yields garbage window placement.
    pub fn sanitize(&mut self) {
        self.performance.blur_downsample_factor = self
            .performance
            .blur_downsample_factor
            .filter(|n| matches!(n, 1 | 2 | 4));
        self.floating.edge_resize_zone_px = self.floating.edge_resize_zone_px.min(64);
        self.floating.resize_configure_throttle_hz =
            self.floating.resize_configure_throttle_hz.clamp(1, 500);
        self.floating.snap_edge_threshold_px = self.floating.snap_edge_threshold_px.min(256);
        self.night_light.temperature_k = self.night_light.temperature_k.clamp(2500, 6500);
        self.workspace.default_mode = match self.workspace.default_mode.trim() {
            "tiling" => "tiling",
            _ => "floating",
        }
        .into();
        self.theme.surface_style = match self
            .theme
            .surface_style
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "frosted" => "frosted",
            "solid" => "solid",
            _ => "glass",
        }
        .to_owned();
        self.theme.glass_opacity = self
            .theme
            .glass_opacity
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.25, 1.0));
        self.theme.cursor_size = self.theme.cursor_size.map(|size| size.clamp(16, 48));

        self.idle.lock_timeout_secs = self.idle.lock_timeout_secs.min(MAX_IDLE_SECS);
        let enabled = if self.idle.lock_timeout_secs == 0 {
            Some(false)
        } else {
            self.autostart.idle_enabled
        };
        if let Some(enabled) = enabled {
            let is_idle = |cmd: &Vec<String>| cmd.first().is_some_and(|name| name == "hypridle");
            if !enabled {
                self.autostart.commands.retain(|cmd| !is_idle(cmd));
            } else if !self.autostart.commands.iter().any(is_idle) {
                self.autostart.commands.push(vec![String::from("hypridle")]);
            }
        }

        if !self.general.gaps_in.is_finite() || self.general.gaps_in < 0.0 {
            self.general.gaps_in = 0.0;
        } else {
            self.general.gaps_in = self.general.gaps_in.clamp(0.0, MAX_BORDER_GAP_PX);
        }
        if !self.general.gaps_out.is_finite() || self.general.gaps_out < 0.0 {
            self.general.gaps_out = 0.0;
        } else {
            self.general.gaps_out = self.general.gaps_out.clamp(0.0, MAX_BORDER_GAP_PX);
        }
        if !self.general.border_width.is_finite() || self.general.border_width < 0.0 {
            self.general.border_width = 0.0;
        } else {
            self.general.border_width = self.general.border_width.clamp(0.0, MAX_BORDER_GAP_PX);
        }
        if !self.general.border_angle_deg.is_finite() {
            self.general.border_angle_deg = 45.0;
        }
        if let Some(ref mut bw) = self.decoration.border_width
            && (!bw.is_finite() || *bw < 0.0)
        {
            *bw = 0.0;
        } else if let Some(ref mut bw) = self.decoration.border_width {
            *bw = bw.clamp(0.0, MAX_BORDER_GAP_PX);
        }
        if let Some(ref mut angle) = self.decoration.border_angle_deg
            && !angle.is_finite()
        {
            *angle = 45.0;
        }
        if !self.decoration.corner_radius.is_finite() || self.decoration.corner_radius < 0.0 {
            self.decoration.corner_radius = 0.0;
        } else {
            self.decoration.corner_radius =
                self.decoration.corner_radius.clamp(0.0, MAX_GEOMETRY_PX);
        }
        if !self.decoration.shadow.radius.is_finite() || self.decoration.shadow.radius < 0.0 {
            self.decoration.shadow.radius = 0.0;
        } else {
            self.decoration.shadow.radius =
                self.decoration.shadow.radius.clamp(0.0, MAX_GEOMETRY_PX);
        }
        if !self.decoration.shadow.spread.is_finite() {
            self.decoration.shadow.spread = 0.0;
        } else {
            self.decoration.shadow.spread =
                self.decoration.shadow.spread.clamp(0.0, MAX_GEOMETRY_PX);
        }
        for v in &mut self.decoration.shadow.offset {
            if !v.is_finite() {
                *v = 0.0;
            } else {
                *v = v.clamp(-MAX_GEOMETRY_PX, MAX_GEOMETRY_PX);
            }
        }
        if !self.decoration.shadow.opacity_active.is_finite() {
            self.decoration.shadow.opacity_active = 0.45;
        } else {
            self.decoration.shadow.opacity_active =
                self.decoration.shadow.opacity_active.clamp(0.0, 1.0);
        }
        if !self.decoration.shadow.opacity_inactive.is_finite() {
            self.decoration.shadow.opacity_inactive = 0.22;
        } else {
            self.decoration.shadow.opacity_inactive =
                self.decoration.shadow.opacity_inactive.clamp(0.0, 1.0);
        }
        if !self.dwindle.default_split_ratio.is_finite() {
            self.dwindle.default_split_ratio = 0.50;
        } else {
            self.dwindle.default_split_ratio = self.dwindle.default_split_ratio.clamp(0.10, 0.90);
        }
        self.decoration.blur.passes = self.decoration.blur.passes.clamp(1, 8);
        if !self.decoration.blur.offset.is_finite() {
            self.decoration.blur.offset = 3.0;
        } else {
            self.decoration.blur.offset = self.decoration.blur.offset.clamp(0.0, 16.0);
        }
        if !self.decoration.blur.noise.is_finite() {
            self.decoration.blur.noise = 0.02;
        } else {
            self.decoration.blur.noise = self.decoration.blur.noise.clamp(0.0, 0.5);
        }
        if !self.decoration.blur.saturation.is_finite() {
            self.decoration.blur.saturation = 1.35;
        } else {
            self.decoration.blur.saturation = self.decoration.blur.saturation.clamp(0.0, 3.0);
        }
        if !self.decoration.dim_special.is_finite() {
            self.decoration.dim_special = 0.25;
        } else {
            self.decoration.dim_special = self.decoration.dim_special.clamp(0.0, 0.95);
        }
        let input = &mut self.input;
        for speed in [&mut input.accel_speed, &mut input.accel_speed_touchpad] {
            *speed = if speed.is_finite() {
                speed.clamp(-1., 1.)
            } else {
                0.
            };
        }
        for factor in [&mut input.scroll_factor, &mut input.scroll_factor_touchpad] {
            *factor = if factor.is_finite() {
                factor.clamp(0.25, 3.)
            } else {
                1.
            };
        }
        for profile in
            std::iter::once(&mut input.accel_profile).chain(&mut input.accel_profile_touchpad)
        {
            *profile = if profile.trim().eq_ignore_ascii_case("flat") {
                "flat"
            } else {
                "adaptive"
            }
            .into();
        }
        self.input.shake_cursor_max_size =
            self.input.shake_cursor_max_size.clamp(96, MAX_SHAKE_SIZE);
        self.input.repeat_delay_ms = self.input.repeat_delay_ms.clamp(50, 5_000);
        self.input.repeat_rate_hz = self.input.repeat_rate_hz.clamp(1, 200);
        for output in &mut self.output {
            if !output.scale.is_finite() {
                output.scale = 1.0;
            } else {
                output.scale = output.scale.clamp(0.25, MAX_OUTPUT_SCALE);
            }
        }
        self.window_rule.truncate(MAX_WINDOW_RULES);
        for rule in &mut self.window_rule {
            if let Some(ref mut size) = rule.size {
                for v in size {
                    if !v.is_finite() || *v < 0.0 {
                        *v = 0.0;
                    } else {
                        *v = v.clamp(0.0, MAX_GEOMETRY_PX);
                    }
                }
            }
            if let Some(ref mut rounding) = rule.rounding
                && (!rounding.is_finite() || *rounding < 0.0)
            {
                *rounding = 0.0;
            } else if let Some(ref mut rounding) = rule.rounding {
                *rounding = rounding.clamp(0.0, MAX_GEOMETRY_PX);
            }
        }
        for rule in &mut self.layer_rule {
            if let Some(radius) = &mut rule.rounding {
                *radius = if radius.is_finite() {
                    radius.clamp(0.0, MAX_GEOMETRY_PX as f32)
                } else {
                    0.0
                };
            }
            if let Some(ref mut radius) = rule.geometry_corner_radius
                && (!radius.is_finite() || *radius < 0.0)
            {
                *radius = 0.0;
            } else if let Some(ref mut radius) = rule.geometry_corner_radius {
                *radius = radius.clamp(0.0, MAX_GEOMETRY_PX);
            }
        }
    }

    /// Returns effective border width (`decoration.border_width` overrides `general.border_width`).
    #[inline]
    #[must_use]
    pub fn effective_border_width(&self) -> f64 {
        self.decoration
            .border_width
            .unwrap_or(self.general.border_width)
    }

    /// Returns effective gradient angle (`decoration.border_angle_deg` overrides `general.border_angle_deg`).
    #[inline]
    #[must_use]
    pub fn effective_border_angle_deg(&self) -> f64 {
        self.decoration
            .border_angle_deg
            .unwrap_or(self.general.border_angle_deg)
    }

    #[must_use]
    pub fn to_layout_params(&self) -> LayoutParams {
        LayoutParams {
            gaps_in: self.general.gaps_in,
            gaps_out: self.general.gaps_out,
            border_width: self.effective_border_width(),
            smart_split: self.dwindle.smart_split,
            preserve_split: self.dwindle.preserve_split,
            default_split_ratio: self.dwindle.default_split_ratio,
            workspace_auto_back_and_forth: self.general.workspace_auto_back_and_forth,
        }
    }
}

/// Fully parsed, pre-compiled, and validated configuration bundle ready for atomic swap in `sooprwm`.
#[derive(Debug, Clone)]
pub struct ValidatedConfig {
    pub config: Arc<SooprConfig>,
    pub rules: RuleEngine,
    pub placement_rules: Vec<PlacementRule>,
    pub keymap: CompiledKeymap,
    /// Canonicalized parent directories (`~/.config/soopr/` + any external `include` parent dirs).
    pub watched_dirs: Vec<PathBuf>,
    /// Resolved file paths participating in this configuration tree.
    pub source_files: Vec<PathBuf>,
}

// Older user configurations predate the bundled dialog rules. Compile the
// missing defaults first, so explicit user overrides still win.
fn dialog_rules() -> [WindowRuleConfigEntry; 3] {
    let base = WindowRuleConfigEntry {
        tier: Some(WindowTier::Popup),
        float: Some(true),
        center: Some(true),
        blur: Some(BlurMode::Live),
        rounding: Some(18.),
        ..Default::default()
    };
    [
        WindowRuleConfigEntry { match_app_id: Some(r"^(polkit-gnome-authentication-agent-1|lxpolkit|xfce-polkit|hyprpolkitagent|org\.kde\.polkit-kde-authentication-agent-1)$".into()), ..base.clone() },
        WindowRuleConfigEntry {
            match_app_id: Some("^soopr-files-picker$".into()),
            tier: Some(WindowTier::Workspace),
            decoration: Some(DecorationRule::Ssd),
            size: Some([980., 640.]),
            ..base.clone()
        },
        WindowRuleConfigEntry { match_title: Some("^Authenticate$".into()), ..base },
    ]
}

impl Default for ValidatedConfig {
    fn default() -> Self {
        let mut cfg = SooprConfig::default();
        cfg.resolve_terminal_binds();
        let defaults = dialog_rules();
        let specs = defaults.each_ref().map(WindowRuleConfigEntry::to_core_spec);
        let rules = RuleEngine::compile(&specs, &[]).unwrap_or_default();
        let keymap = CompiledKeymap::compile(
            &cfg.bind,
            &cfg.binde,
            &cfg.bindl,
            &cfg.bindel,
            &cfg.bindr,
            &cfg.bindm,
        )
        .unwrap_or_default();
        Self {
            config: Arc::new(cfg),
            rules,
            placement_rules: defaults
                .iter()
                .filter_map(|r| PlacementRule::compile(r).ok())
                .collect(),
            keymap,
            watched_dirs: Vec::new(),
            source_files: Vec::new(),
        }
    }
}

/// Resolves the canonical user configuration path (`$XDG_CONFIG_HOME/soopr/soopr.toml` or
/// `$HOME/.config/soopr/soopr.toml`).
#[must_use]
pub fn default_config_path() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("soopr").join("soopr.toml");
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join(".config")
            .join("soopr")
            .join("soopr.toml");
    }
    PathBuf::from("/tmp/soopr/soopr.toml")
}

/// Loads, merges `include` files (`depth <= 4`, cycle-safe), deserializes, sanitizes, and compiles
/// regex rules + XKB keybinds. If `root_path` does not exist yet, returns [`ValidatedConfig::default`]
/// watching `root_path`'s parent directory.
pub fn load_and_validate_config(root_path: &Path) -> Result<ValidatedConfig, ConfigError> {
    let mut watched_dirs = Vec::new();
    if let Some(parent) = root_path.parent() {
        push_unique_dir(&mut watched_dirs, parent);
    }

    if !root_path.exists() {
        return Ok(ValidatedConfig {
            watched_dirs,
            ..ValidatedConfig::default()
        });
    }

    let mut ancestry = Vec::with_capacity(MAX_INCLUDE_DEPTH + 1);
    let mut source_files = Vec::new();

    let merged_table = load_toml_tree_recursive(
        root_path,
        0,
        &mut ancestry,
        &mut source_files,
        &mut watched_dirs,
    )?;

    let user_defined_bind = merged_table.contains_key("bind");
    let user_defined_binde = merged_table.contains_key("binde");
    let user_defined_bindl = merged_table.contains_key("bindl");
    let user_defined_bindel = merged_table.contains_key("bindel");
    let user_defined_bindm = merged_table.contains_key("bindm");

    let merged_value = toml::Value::Table(merged_table);
    let mut cfg: SooprConfig =
        merged_value
            .try_into()
            .map_err(|err: toml::de::Error| ConfigError::TomlSchema {
                path: root_path.to_path_buf(),
                message: err.message().to_owned(),
            })?;

    if !user_defined_bind {
        cfg.bind = default_keybinds();
    }
    if !user_defined_binde {
        cfg.binde = default_repeatable_binds();
    }
    if !user_defined_bindl && !user_defined_bindel {
        cfg.bindl = default_locked_binds();
        cfg.bindel = default_repeatable_locked_binds();
    } else {
        if !user_defined_bindl {
            cfg.bindl.clear();
        }
        if !user_defined_bindel {
            cfg.bindel.clear();
        }
    }
    if !user_defined_bindm {
        cfg.bindm = default_mouse_binds();
    }

    validate_soopr_config(cfg, watched_dirs, source_files)
}

/// Validates and compiles an in-memory TOML string (used by unit tests and `edit.rs` pre-flight check).
pub fn parse_and_validate_str(
    raw_toml: &str,
    virtual_path: &Path,
) -> Result<ValidatedConfig, ConfigError> {
    let table = parse_toml_table_with_span(raw_toml, virtual_path)?;
    let user_defined_bind = table.contains_key("bind");
    let user_defined_binde = table.contains_key("binde");
    let user_defined_bindl = table.contains_key("bindl");
    let user_defined_bindel = table.contains_key("bindel");
    let user_defined_bindm = table.contains_key("bindm");

    let mut cfg: SooprConfig =
        toml::Value::Table(table)
            .try_into()
            .map_err(|err: toml::de::Error| ConfigError::TomlSchema {
                path: virtual_path.to_path_buf(),
                message: err.message().to_owned(),
            })?;

    if !user_defined_bind {
        cfg.bind = default_keybinds();
    }
    if !user_defined_binde {
        cfg.binde = default_repeatable_binds();
    }
    if !user_defined_bindl && !user_defined_bindel {
        cfg.bindl = default_locked_binds();
        cfg.bindel = default_repeatable_locked_binds();
    } else {
        if !user_defined_bindl {
            cfg.bindl.clear();
        }
        if !user_defined_bindel {
            cfg.bindel.clear();
        }
    }
    if !user_defined_bindm {
        cfg.bindm = default_mouse_binds();
    }

    let mut watched_dirs = Vec::new();
    if let Some(parent) = virtual_path.parent() {
        push_unique_dir(&mut watched_dirs, parent);
    }

    validate_soopr_config(cfg, watched_dirs, vec![virtual_path.to_path_buf()])
}

fn validate_soopr_config(
    mut cfg: SooprConfig,
    watched_dirs: Vec<PathBuf>,
    source_files: Vec<PathBuf>,
) -> Result<ValidatedConfig, ConfigError> {
    cfg.sanitize();
    cfg.resolve_terminal_binds();

    let diag_path = source_files
        .first()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("soopr.toml"));
    if ![0.1, 0.25, 0.5, 1., 1.5, 2., 4., 8.].contains(&cfg.theme.wallpaper_speed) {
        return Err(ConfigError::TomlSchema {
            path: diag_path,
            message: "theme.wallpaper_speed must be 0.1, 0.25, 0.5, 1, 1.5, 2, 4 or 8".into(),
        });
    }
    if ![0.25, 0.5, 1., 1.5, 2., 4., 8.].contains(&cfg.animations.duration_scale) {
        return Err(ConfigError::TomlSchema {
            path: diag_path,
            message: "animations.duration_scale must be 0.25, 0.5, 1, 1.5, 2, 4 or 8".into(),
        });
    }
    if !(128..=131072).contains(&cfg.swap.zram_size_mb)
        || !(1..=90).contains(&cfg.swap.zswap_max_pool_percent)
        || !(128..=262144).contains(&cfg.swap.swapfile_size_mb)
    {
        return Err(ConfigError::TomlSchema {
            path: diag_path,
            message:
                "swap sizes must be 128–131072 MiB (ZRAM), 128–262144 MiB (disk) and pool 1–90%"
                    .into(),
        });
    }
    for out_entry in &cfg.output {
        if let Err(msg) = out_entry.parsed_mode() {
            return Err(ConfigError::TomlSchema {
                path: diag_path,
                message: msg,
            });
        }
        if let Err(msg) = out_entry.parsed_transform() {
            return Err(ConfigError::TomlSchema {
                path: diag_path,
                message: msg,
            });
        }
    }

    let defaults = dialog_rules();
    let windows = defaults
        .iter()
        .filter(|rule| !cfg.window_rule.contains(rule))
        .chain(&cfg.window_rule);
    let win_specs: Vec<WindowRuleSpec> = windows
        .clone()
        .map(WindowRuleConfigEntry::to_core_spec)
        .collect();
    let layer_specs: Vec<LayerRuleSpec> = cfg
        .layer_rule
        .iter()
        .map(LayerRuleConfigEntry::to_core_spec)
        .collect();

    let rules = RuleEngine::compile(&win_specs, &layer_specs).map_err(ConfigError::InvalidRule)?;
    let placement_rules = windows
        .filter(|rule| rule.tier.is_some() || rule.anchor.is_some() || rule.decoration.is_some())
        .map(PlacementRule::compile)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| ConfigError::TomlSchema {
            path: diag_path,
            message: error.to_string(),
        })?;
    let keymap = CompiledKeymap::compile(
        &cfg.bind,
        &cfg.binde,
        &cfg.bindl,
        &cfg.bindel,
        &cfg.bindr,
        &cfg.bindm,
    )
    .map_err(ConfigError::InvalidKeybind)?;

    Ok(ValidatedConfig {
        config: Arc::new(cfg),
        rules,
        placement_rules,
        keymap,
        watched_dirs,
        source_files,
    })
}

fn load_toml_tree_recursive(
    path: &Path,
    depth: usize,
    ancestry: &mut Vec<PathBuf>,
    source_files: &mut Vec<PathBuf>,
    watched_dirs: &mut Vec<PathBuf>,
) -> Result<toml::map::Map<String, toml::Value>, ConfigError> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err(ConfigError::IncludeDepthExceeded {
            path: path.to_path_buf(),
            max_depth: MAX_INCLUDE_DEPTH,
        });
    }

    let canonical = fs::canonicalize(path).map_err(|err| ConfigError::Io {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;

    if ancestry.contains(&canonical) {
        return Err(ConfigError::IncludeCycle { path: canonical });
    }

    if let Some(parent) = canonical.parent() {
        push_unique_dir(watched_dirs, parent);
    }
    if !source_files.contains(&canonical) {
        source_files.push(canonical.clone());
    }

    let raw = fs::read_to_string(&canonical).map_err(|err| ConfigError::Io {
        path: canonical.clone(),
        message: err.to_string(),
    })?;

    let mut current_table = parse_toml_table_with_span(&raw, &canonical)?;

    ancestry.push(canonical.clone());

    let includes = extract_include_list(&mut current_table, &canonical)?;
    let mut accumulated = toml::map::Map::new();
    let base_dir = canonical.parent().unwrap_or_else(|| Path::new("."));

    for inc_rel in includes {
        let inc_path = {
            let p = Path::new(&inc_rel);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                base_dir.join(p)
            }
        };

        let child_table =
            load_toml_tree_recursive(&inc_path, depth + 1, ancestry, source_files, watched_dirs)?;
        merge_toml_tables(&mut accumulated, child_table);
    }

    ancestry.pop();

    // Values in the including file override scalar/table settings from included files, while
    // array tables (`[[window_rule]]`, `[[bind]]`, `[[output]]`) append cleanly.
    merge_toml_tables(&mut accumulated, current_table);
    Ok(accumulated)
}

fn extract_include_list(
    table: &mut toml::map::Map<String, toml::Value>,
    path: &Path,
) -> Result<Vec<String>, ConfigError> {
    let Some(val) = table.remove("include") else {
        return Ok(Vec::new());
    };
    match val {
        toml::Value::String(single) => Ok(vec![single]),
        toml::Value::Array(items) => {
            let mut list = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    toml::Value::String(s) => list.push(s),
                    _ => {
                        return Err(ConfigError::TomlSchema {
                            path: path.to_path_buf(),
                            message: String::from("`include` entries must be file path strings"),
                        });
                    }
                }
            }
            Ok(list)
        }
        _ => Err(ConfigError::TomlSchema {
            path: path.to_path_buf(),
            message: String::from("`include` must be a string or array of strings"),
        }),
    }
}

fn merge_toml_tables(
    base: &mut toml::map::Map<String, toml::Value>,
    overlay: toml::map::Map<String, toml::Value>,
) {
    for (key, val) in overlay {
        match (base.get_mut(&key), val) {
            (Some(toml::Value::Table(base_sub)), toml::Value::Table(over_sub)) => {
                merge_toml_tables(base_sub, over_sub);
            }
            (Some(toml::Value::Array(base_arr)), toml::Value::Array(over_arr))
                if is_appendable_rule_array(&key) =>
            {
                base_arr.extend(over_arr);
            }
            (_, new_val) => {
                base.insert(key, new_val);
            }
        }
    }
}

fn is_appendable_rule_array(key: &str) -> bool {
    matches!(
        key,
        "output"
            | "window_rule"
            | "layer_rule"
            | "bind"
            | "binde"
            | "bindl"
            | "bindel"
            | "bindr"
            | "bindm"
    )
}

fn parse_toml_table_with_span(
    raw: &str,
    path: &Path,
) -> Result<toml::map::Map<String, toml::Value>, ConfigError> {
    match toml::from_str::<toml::Value>(raw) {
        Ok(toml::Value::Table(t)) => Ok(t),
        Ok(_) => Err(ConfigError::TomlSchema {
            path: path.to_path_buf(),
            message: String::from("root TOML value must be a table"),
        }),
        Err(err) => {
            let byte_offset = err.span().map_or(0, |r| r.start);
            let (line, column) = byte_offset_to_line_col(raw, byte_offset);
            Err(ConfigError::TomlSyntax {
                path: path.to_path_buf(),
                line,
                column,
                message: err.message().to_owned(),
            })
        }
    }
}

fn byte_offset_to_line_col(src: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(src.len());
    let mut line = 1usize;
    let mut col = 1usize;
    for (idx, ch) in src.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: &Path) {
    let resolved = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !dirs.contains(&resolved) {
        dirs.push(resolved);
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::{
        MAX_BORDER_GAP_PX, MAX_GEOMETRY_PX, MAX_MATCH_SUBJECT_BYTES, MAX_WINDOW_RULES, SooprConfig,
        WindowRuleConfigEntry, truncate_match_subject, truncate_match_title, truncate_subject_to,
    };

    #[test]
    fn authentication_agents_float_with_glass_even_on_existing_configs()
    -> Result<(), super::ConfigError> {
        for source in ["", include_str!("../../../defaults/soopr.toml")] {
            let validated =
                super::parse_and_validate_str(source, std::path::Path::new("soopr.toml"))?;
            for (id, title) in [
                ("polkit-gnome-authentication-agent-1", ""),
                ("lxpolkit", ""),
                ("xfce-polkit", ""),
                ("hyprpolkitagent", ""),
                ("org.kde.polkit-kde-authentication-agent-1", ""),
                ("", "Authenticate"),
            ] {
                let placement = validated.rules.evaluate_static(id, title);
                assert!(placement.center);
                assert_eq!(
                    placement.initial_mode,
                    Some(soopr_core::rules::InitialRuleMode::Floating)
                );
                let glass = validated.rules.evaluate_dynamic(id, title);
                assert_eq!(glass.blur, Some(super::BlurMode::Live));
                assert_eq!(glass.rounding, Some(18.));
                assert!(
                    validated
                        .placement_rules
                        .iter()
                        .any(|rule| rule.matches(id, title)
                            && rule.tier == Some(super::WindowTier::Popup))
                );
            }
            assert!(
                !validated
                    .rules
                    .evaluate_static("editor", "Authenticate notes")
                    .center
            );
        }
        Ok(())
    }

    #[test]
    fn idle_presets_and_layer_rounding() -> Result<(), toml::de::Error> {
        assert_eq!(SooprConfig::default().idle.lock_timeout_secs, 300);
        for secs in [
            0, 300, 600, 900, 1200, 1800, 2700, 3600, 7200, 10800, 21600, 43200, 999999,
        ] {
            let mut cfg: SooprConfig = toml::from_str(&format!(
                "[idle]\nlock_timeout_secs = {secs}\n[autostart]\ncommands = [['hypridle']]"
            ))?;
            cfg.sanitize();
            assert_eq!(cfg.idle.lock_timeout_secs, secs.min(43200));
            assert_eq!(cfg.autostart.commands.is_empty(), secs == 0);
        }
        for (value, expected) in [
            ("12.0", 12.),
            ("-1.0", 0.),
            ("nan", 0.),
            ("1e8", MAX_GEOMETRY_PX),
        ] {
            let mut cfg: SooprConfig =
                toml::from_str(&format!("[[layer_rule]]\nrounding = {value}"))?;
            cfg.sanitize();
            assert_eq!(
                cfg.layer_rule
                    .first()
                    .and_then(|r| r.to_core_spec().geometry_corner_radius),
                Some(expected)
            );
        }
        Ok(())
    }

    #[test]
    fn workspace_modes_and_tiers_are_bounded() -> Result<(), toml::de::Error> {
        for (raw, expected) in [
            ("", "floating"),
            ("grid", "floating"),
            (" floating ", "floating"),
            ("tiling", "tiling"),
        ] {
            let mut cfg: SooprConfig =
                toml::from_str(&format!("[workspace]\ndefault_mode = '{raw}'"))?;
            cfg.sanitize();
            assert_eq!(cfg.workspace.default_mode, expected);
        }
        assert_eq!(SooprConfig::default().workspace.default_mode, "floating");
        let rule: WindowRuleConfigEntry = toml::from_str("tier = 'workspace'")?;
        assert_eq!(rule.tier, Some(super::WindowTier::Workspace));
        assert_eq!(WindowRuleConfigEntry::default().tier, None);
        assert!(toml::from_str::<WindowRuleConfigEntry>("tier = 'invalid'").is_err());
        Ok(())
    }

    #[test]
    fn idle_override_preserves_other_commands() -> Result<(), toml::de::Error> {
        let mut cfg: SooprConfig = toml::from_str(
            "[autostart]\ncommands = [['waybar'], ['hypridle']]\nidle_enabled = false",
        )?;
        cfg.sanitize();
        assert_eq!(cfg.autostart.commands, vec![vec!["waybar"]]);
        cfg.autostart.idle_enabled = Some(true);
        cfg.sanitize();
        cfg.sanitize();
        assert_eq!(
            cfg.autostart.commands,
            vec![vec!["waybar"], vec!["hypridle"]]
        );
        Ok(())
    }

    #[test]
    fn pointer_defaults_and_limits() -> Result<(), super::ConfigError> {
        let parse = |s| super::parse_and_validate_str(s, std::path::Path::new("soopr.toml"));
        let cfg = parse("")?;
        let input = &cfg.config.input;
        assert_eq!((input.accel_speed, input.scroll_factor), (0., 1.));
        assert_eq!(
            (input.accel_speed_touchpad, input.scroll_factor_touchpad),
            (0., 1.)
        );
        assert!(!input.natural_scroll && input.natural_scroll_touchpad && input.tap_to_click);
        assert_eq!(input.accel_profile, "adaptive");
        let cfg = parse(
            "[input]
accel_speed=3.5
scroll_factor=-1.0
accel_speed_touchpad=-4.0
scroll_factor_touchpad=6.0
accel_profile='invalid'
accel_profile_touchpad='flat'",
        )?;
        let input = &cfg.config.input;
        assert_eq!((input.accel_speed, input.scroll_factor), (1., 0.25));
        assert_eq!(
            (input.accel_speed_touchpad, input.scroll_factor_touchpad),
            (-1., 3.)
        );
        assert_eq!(input.accel_profile, "adaptive");
        assert_eq!(input.accel_profile_touchpad.as_deref(), Some("flat"));
        let cfg = parse(
            "[input]
accel_speed=nan
scroll_factor=inf",
        )?;
        assert_eq!(
            (cfg.config.input.accel_speed, cfg.config.input.scroll_factor),
            (0., 1.)
        );
        let picker = cfg.rules.evaluate_static("soopr-files-picker", "");
        assert!(picker.center);
        assert_eq!(
            picker.initial_mode,
            Some(soopr_core::rules::InitialRuleMode::Floating)
        );
        assert_eq!(
            cfg.rules.evaluate_static("soopr-files", "").initial_mode,
            None
        );
        Ok(())
    }

    #[test]
    fn panel_position_and_shake_settings() -> Result<(), toml::de::Error> {
        use super::BarPosition;
        for source in ["", crate::bootstrap::DEFAULT_SOOPR_TOML] {
            let cfg: SooprConfig = toml::from_str(source)?;
            assert_eq!(cfg.appearance.bar_position, BarPosition::Top);
            assert!(cfg.input.shake_cursor);
            assert_eq!(cfg.input.shake_cursor_max_size, 450);
        }
        for (raw, size) in [
            (-1, 96),
            (240, 240),
            (300, 300),
            (450, 450),
            (1000, 1000),
            (1001, 1000),
        ] {
            let cfg: SooprConfig = toml::from_str(&format!(
                r#"[appearance]
bar_position = "left"
[input]
shake_cursor = false
shake_cursor_max_size = {raw}"#
            ))?;
            assert_eq!(cfg.appearance.bar_position, BarPosition::Left);
            assert!(!cfg.input.shake_cursor);
            assert_eq!(cfg.input.shake_cursor_max_size, size);
        }
        assert!(toml::from_str::<SooprConfig>("[appearance]\nbar_position = 'right'").is_err());
        Ok(())
    }

    #[test]
    fn watermark_is_opt_in() -> Result<(), toml::de::Error> {
        for text in ["", "[appearance]", crate::bootstrap::DEFAULT_SOOPR_TOML] {
            assert!(
                !toml::from_str::<SooprConfig>(text)?
                    .appearance
                    .activate_linux_watermark
            );
        }
        let enabled: SooprConfig = toml::from_str("[appearance]\nactivate_linux_watermark = true")?;
        assert!(enabled.appearance.activate_linux_watermark);
        Ok(())
    }

    #[test]
    fn numlock_defaults_on_and_accepts_opt_out() -> Result<(), toml::de::Error> {
        for text in ["", "[input]", "[input]\nnumlock_by_default = true"] {
            assert!(
                toml::from_str::<SooprConfig>(text)?
                    .input
                    .numlock_by_default
            );
        }
        assert!(
            !toml::from_str::<SooprConfig>("[input]\nnumlock_by_default = false")?
                .input
                .numlock_by_default
        );
        Ok(())
    }

    #[test]
    fn surface_defaults_and_bounds() -> Result<(), toml::de::Error> {
        let defaults: SooprConfig = toml::from_str("")?;
        assert_eq!(defaults.theme.surface_style, "glass");
        assert_eq!(defaults.decoration.blur.passes, 5);
        assert_eq!(defaults.theme.glass_opacity, None);
        for raw in ["0.48", "'48%'"] {
            let mut cfg: SooprConfig = toml::from_str(&format!(
                "[theme]\nsurface_style='Frosted'\nsurface_opacity={raw}"
            ))?;
            cfg.sanitize();
            assert_eq!(cfg.theme.glass_opacity, Some(0.48));
            assert_eq!(cfg.theme.surface_style, "frosted");
        }
        for (style, raw, expected, alpha) in [
            ("solid", "1.5", "solid", Some(1.0)),
            ("frosted", "0.1", "frosted", Some(0.25)),
            ("glass", "0.62", "glass", Some(0.62)),
            ("unknown", "nan", "glass", None),
            ("solid", "inf", "solid", None),
        ] {
            let mut cfg: SooprConfig = toml::from_str(&format!(
                "[theme]\nsurface_style = '{style}'\nglass_opacity = {raw}"
            ))?;
            cfg.sanitize();
            assert_eq!(cfg.theme.surface_style, expected);
            assert_eq!(cfg.theme.glass_opacity, alpha);
        }
        Ok(())
    }

    #[test]
    fn batch_one_tables_are_optional_and_partial() {
        let cfg = sanitized(
            "[night_light]\nenabled = true\n[floating]\nresize_configure_throttle_hz = 0",
        );
        assert_eq!(cfg.performance, super::PerformanceConfig::default());
        assert_eq!(cfg.night_light.temperature_k, 4500);
        assert_eq!(cfg.floating.edge_resize_zone_px, 8);
        assert_eq!(cfg.floating.resize_configure_throttle_hz, 1);
        assert!(cfg.floating.smart_unsnap && cfg.floating.snapping_enabled);
        let cfg = sanitized(
            "[performance]\nblur_downsample_factor = 3\n[night_light]\ntemperature_k = 10",
        );
        assert!(cfg.performance.strict_damage_tracking && cfg.performance.blur_cache_enabled);
        assert_eq!(cfg.performance.blur_downsample_factor, None);
        assert_eq!(cfg.night_light.temperature_k, 2500);
    }

    fn sanitized(toml_src: &str) -> SooprConfig {
        let parsed: Result<SooprConfig, toml::de::Error> = toml::from_str(toml_src);
        let mut cfg = parsed.unwrap_or_default();
        cfg.sanitize();
        cfg
    }

    #[test]
    fn rt05_absurd_geometry_is_clamped() {
        let cfg = sanitized(
            r#"
[general]
gaps_in = 1e308
gaps_out = 1e308
border_width = 1e18

[decoration]
border_width = 4294967295.0
corner_radius = 9.223372036854776e18

[decoration.shadow]
radius = 1e308
spread = 1e308
offset = [1e308, -1e308]
"#,
        );
        assert_eq!(cfg.general.gaps_in, MAX_BORDER_GAP_PX);
        assert_eq!(cfg.general.gaps_out, MAX_BORDER_GAP_PX);
        assert_eq!(cfg.general.border_width, MAX_BORDER_GAP_PX);
        assert_eq!(cfg.decoration.border_width, Some(MAX_BORDER_GAP_PX));
        assert_eq!(cfg.decoration.corner_radius, MAX_GEOMETRY_PX);
        assert_eq!(cfg.decoration.shadow.radius, MAX_GEOMETRY_PX);
        assert_eq!(cfg.decoration.shadow.spread, MAX_GEOMETRY_PX);
        assert_eq!(
            cfg.decoration.shadow.offset,
            [MAX_GEOMETRY_PX, -MAX_GEOMETRY_PX]
        );
    }

    #[test]
    fn rt05_downstream_i64_casts_no_longer_saturate() {
        let cfg = sanitized(
            r#"
[general]
gaps_in = 1e308
gaps_out = 1e308
border_width = 1e308
"#,
        );
        let gaps_in = cfg.general.gaps_in as i64;
        let border = cfg.general.border_width as i64;
        assert!(gaps_in < i64::MAX);
        assert_eq!(gaps_in, 64);
        assert_eq!(gaps_in * 2 + border, 192);
        assert_eq!(cfg.general.gaps_out as u32, 64);
    }

    #[test]
    fn rt05_output_scale_is_bounded() {
        let cfg = sanitized(
            r#"
[[output]]
match_name = "eDP-1"
scale = 1e308

[[output]]
match_name = "DP-1"
scale = 0.0
"#,
        );
        assert_eq!(cfg.output.len(), 2);
        assert_eq!(cfg.output.first().map(|o| o.scale), Some(8.0));
        assert_eq!(cfg.output.get(1).map(|o| o.scale), Some(0.25));
    }

    #[test]
    fn rt05_rule_geometry_is_clamped() {
        let cfg = sanitized(
            r#"
[[window_rule]]
match_app_id = "firefox"
size = [1e308, -5.0]
rounding = 1e308

[[layer_rule]]
match_namespace = "waybar"
geometry_corner_radius = 1e308
"#,
        );
        assert_eq!(cfg.window_rule.len(), 1);
        assert_eq!(
            cfg.window_rule.first().and_then(|r| r.size),
            Some([MAX_GEOMETRY_PX, 0.0])
        );
        assert_eq!(
            cfg.window_rule.first().and_then(|r| r.rounding),
            Some(MAX_GEOMETRY_PX)
        );
        assert_eq!(cfg.layer_rule.len(), 1);
        assert_eq!(
            cfg.layer_rule
                .first()
                .and_then(|r| r.geometry_corner_radius),
            Some(MAX_GEOMETRY_PX)
        );
    }

    #[test]
    fn rt05_remaining_scalars_are_bounded() {
        let cfg = sanitized(
            r#"
[general]
border_angle_deg = 1e308

[dwindle]
default_split_ratio = 1e308

[decoration]
dim_special = 1e308

[decoration.shadow]
opacity_active = 1e308
opacity_inactive = -1e308

[decoration.blur]
passes = 4294967295
offset = 1e308
noise = 1e308
saturation = 1e308

[input]
repeat_delay_ms = 4294967295.0
"#,
        );
        assert!(cfg.general.border_angle_deg.is_finite());
        assert!(cfg.general.border_angle_deg <= 360.0);
        assert!((0.10..=0.90).contains(&cfg.dwindle.default_split_ratio));
        assert!(cfg.decoration.dim_special <= 0.95);
        assert!(cfg.decoration.shadow.opacity_active <= 1.0);
        assert!(cfg.decoration.shadow.opacity_inactive >= 0.0);
        assert!((1..=8).contains(&cfg.decoration.blur.passes));
        assert!(cfg.decoration.blur.offset <= 16.0);
        assert!(cfg.decoration.blur.noise <= 0.5);
        assert!(cfg.decoration.blur.saturation <= 3.0);
        assert!((50..=5_000).contains(&cfg.input.repeat_delay_ms));
    }

    #[test]
    fn rt06_window_rule_count_is_capped() {
        let mut rules = String::new();
        for idx in 0..(MAX_WINDOW_RULES + 64) {
            rules.push_str(&format!(
                "\n[[window_rule]]\nmatch_app_id = \"app-{idx}\"\nfloat = true\n"
            ));
        }
        let cfg = sanitized(&rules);
        assert_eq!(cfg.window_rule.len(), MAX_WINDOW_RULES);
        let last = cfg
            .window_rule
            .last()
            .and_then(|rule| rule.match_app_id.as_deref())
            .map(str::to_owned);
        assert_eq!(last, Some(format!("app-{}", MAX_WINDOW_RULES - 1)));
    }

    #[test]
    fn rt06_match_subjects_are_truncated_on_char_boundary() {
        let wide = "窗".repeat(3000);
        let subject = truncate_match_subject(&wide);
        assert!(subject.len() <= MAX_MATCH_SUBJECT_BYTES);
        assert!(subject.is_char_boundary(subject.len()));

        let title = "a".repeat(5000);
        assert_eq!(truncate_match_title(&title).len(), MAX_MATCH_SUBJECT_BYTES);
        assert_eq!(truncate_subject_to("héllo", 3), "hé");
        assert_eq!(truncate_subject_to("short", 1024), "short");
    }

    #[test]
    fn rt06_short_subject_still_matches_after_truncation() {
        let mut cfg = SooprConfig::default();
        cfg.window_rule.push(WindowRuleConfigEntry {
            match_app_id: Some(String::from("firefox")),
            ..WindowRuleConfigEntry::default()
        });
        cfg.sanitize();
        let binding = String::from("firefox");
        assert_eq!(truncate_match_subject(&binding), "firefox");
    }
}
