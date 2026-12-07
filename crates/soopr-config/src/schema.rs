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
    CompiledKeymap, KeybindConfigEntry, KeybindParseError, MouseBindConfigEntry, default_keybinds,
    default_mouse_binds, default_repeatable_binds,
};

/// Maximum permitted `include = [...]` nesting depth (`02_WM_SPEC.md` §4.3 & Hard Rule #4).
pub const MAX_INCLUDE_DEPTH: usize = 4;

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub layout: String,
    pub gaps_in: f64,
    pub gaps_out: f64,
    pub border_width: f64,
    pub border_angle_deg: f64,
    pub vrr: VrrPolicy,
    pub workspace_auto_back_and_forth: bool,
    pub render_drm_device: Option<String>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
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
            passes: 3,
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
        curves.insert(String::from("smooth"), [0.25, 1.00, 0.50, 1.00]);
        curves.insert(String::from("overshoot"), [0.05, 0.90, 0.10, 1.08]);

        Self {
            enabled: true,
            curves,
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
                curve: String::from("smooth"),
                duration_ms: 240,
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
    pub kb_layout: String,
    pub kb_variant: String,
    pub kb_model: String,
    pub kb_options: String,
    pub repeat_delay_ms: i32,
    pub repeat_rate_hz: i32,
    pub follow_mouse: FollowMouseMode,
    pub natural_scroll_touchpad: bool,
    pub tap_to_click: bool,
    pub accel_profile: String,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            kb_layout: String::from("us"),
            kb_variant: String::new(),
            kb_model: String::new(),
            kb_options: String::new(),
            repeat_delay_ms: 220,
            repeat_rate_hz: 35,
            follow_mouse: FollowMouseMode::Hover,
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

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowRuleConfigEntry {
    pub match_app_id: Option<String>,
    pub match_title: Option<String>,
    pub float: Option<bool>,
    pub tile: Option<bool>,
    pub fullscreen: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_workspace_target")]
    pub workspace: Option<WorkspaceTargetSpec>,
    pub size: Option<[f64; 2]>,
    pub center: Option<bool>,
    pub monitor: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_opacity")]
    pub opacity: Option<OpacityPair>,
    pub blur: Option<BlurMode>,
    pub rounding: Option<f64>,
    pub no_shadow: Option<bool>,
    pub border_color: Option<[f32; 4]>,
    pub vrr: Option<bool>,
}

impl WindowRuleConfigEntry {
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
    pub blur: Option<BlurMode>,
    pub ignore_alpha: Option<f32>,
    pub geometry_corner_radius: Option<f64>,
}

impl LayerRuleConfigEntry {
    #[must_use]
    pub fn to_core_spec(&self) -> LayerRuleSpec {
        LayerRuleSpec {
            match_namespace: self.match_namespace.clone(),
            blur: self.blur,
            ignore_alpha: self.ignore_alpha,
            geometry_corner_radius: self.geometry_corner_radius,
        }
    }
}

/// Root compositor configuration (`~/.config/soopr/soopr.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SooprConfig {
    pub include: Vec<String>,
    /// Solid background fallback color in `[r, g, b, a]` linear/sRGB `[0.0, 1.0]`.
    pub background_color: [f32; 4],
    pub general: GeneralConfig,
    pub dwindle: DwindleConfig,
    pub decoration: DecorationConfig,
    pub animations: AnimationsConfig,
    pub input: InputConfig,
    pub autostart: AutostartConfig,
    pub output: Vec<OutputConfigEntry>,
    pub window_rule: Vec<WindowRuleConfigEntry>,
    pub layer_rule: Vec<LayerRuleConfigEntry>,
    pub bind: Vec<KeybindConfigEntry>,
    pub binde: Vec<KeybindConfigEntry>,
    pub bindl: Vec<KeybindConfigEntry>,
    pub bindr: Vec<KeybindConfigEntry>,
    pub bindm: Vec<MouseBindConfigEntry>,
}

impl Default for SooprConfig {
    fn default() -> Self {
        Self {
            include: Vec::new(),
            background_color: [0.09, 0.09, 0.12, 1.0],
            general: GeneralConfig::default(),
            dwindle: DwindleConfig::default(),
            decoration: DecorationConfig::default(),
            animations: AnimationsConfig::default(),
            input: InputConfig::default(),
            autostart: AutostartConfig::default(),
            output: Vec::new(),
            window_rule: Vec::new(),
            layer_rule: Vec::new(),
            bind: default_keybinds(),
            binde: default_repeatable_binds(),
            bindl: Vec::new(),
            bindr: Vec::new(),
            bindm: default_mouse_binds(),
        }
    }
}

impl SooprConfig {
    /// Clamps numerical fields into safe architectural bounds (`passes` in `1..=8`, non-negative gaps,
    /// valid XKB repeat rate/delay, clamped `dim_special`).
    pub fn sanitize(&mut self) {
        if !self.general.gaps_in.is_finite() || self.general.gaps_in < 0.0 {
            self.general.gaps_in = 0.0;
        }
        if !self.general.gaps_out.is_finite() || self.general.gaps_out < 0.0 {
            self.general.gaps_out = 0.0;
        }
        if !self.general.border_width.is_finite() || self.general.border_width < 0.0 {
            self.general.border_width = 0.0;
        }
        if !self.general.border_angle_deg.is_finite() {
            self.general.border_angle_deg = 45.0;
        }
        if let Some(ref mut bw) = self.decoration.border_width
            && (!bw.is_finite() || *bw < 0.0)
        {
            *bw = 0.0;
        }
        if let Some(ref mut angle) = self.decoration.border_angle_deg
            && !angle.is_finite()
        {
            *angle = 45.0;
        }
        if !self.decoration.corner_radius.is_finite() || self.decoration.corner_radius < 0.0 {
            self.decoration.corner_radius = 0.0;
        }
        if !self.decoration.shadow.radius.is_finite() || self.decoration.shadow.radius < 0.0 {
            self.decoration.shadow.radius = 0.0;
        }
        if !self.decoration.shadow.spread.is_finite() {
            self.decoration.shadow.spread = 0.0;
        }
        for v in &mut self.decoration.shadow.offset {
            if !v.is_finite() {
                *v = 0.0;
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
        self.input.repeat_delay_ms = self.input.repeat_delay_ms.clamp(50, 5_000);
        self.input.repeat_rate_hz = self.input.repeat_rate_hz.clamp(1, 200);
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
    pub keymap: CompiledKeymap,
    /// Canonicalized parent directories (`~/.config/soopr/` + any external `include` parent dirs).
    pub watched_dirs: Vec<PathBuf>,
    /// Resolved file paths participating in this configuration tree.
    pub source_files: Vec<PathBuf>,
}

impl Default for ValidatedConfig {
    fn default() -> Self {
        let cfg = SooprConfig::default();
        let rules = RuleEngine::default();
        let keymap =
            CompiledKeymap::compile(&cfg.bind, &cfg.binde, &cfg.bindl, &cfg.bindr, &cfg.bindm)
                .unwrap_or_default();
        Self {
            config: Arc::new(cfg),
            rules,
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

    let diag_path = source_files
        .first()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("soopr.toml"));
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

    let win_specs: Vec<WindowRuleSpec> = cfg
        .window_rule
        .iter()
        .map(WindowRuleConfigEntry::to_core_spec)
        .collect();
    let layer_specs: Vec<LayerRuleSpec> = cfg
        .layer_rule
        .iter()
        .map(LayerRuleConfigEntry::to_core_spec)
        .collect();

    let rules = RuleEngine::compile(&win_specs, &layer_specs).map_err(ConfigError::InvalidRule)?;
    let keymap = CompiledKeymap::compile(&cfg.bind, &cfg.binde, &cfg.bindl, &cfg.bindr, &cfg.bindm)
        .map_err(ConfigError::InvalidKeybind)?;

    Ok(ValidatedConfig {
        config: Arc::new(cfg),
        rules,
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
        "output" | "window_rule" | "layer_rule" | "bind" | "binde" | "bindl" | "bindr" | "bindm"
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
