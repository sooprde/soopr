use std::fmt;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Background blur mode requested by configuration or declarative window/layer rules (`02_WM_SPEC.md` §3.3 & §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlurMode {
    #[default]
    None,
    Xray,
    Live,
}

/// Active and inactive window opacity multipliers in `[0.05, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OpacityPair {
    pub active: f32,
    pub inactive: f32,
}

impl OpacityPair {
    #[must_use]
    pub fn sanitized(self) -> Self {
        let clamp_alpha = |v: f32| {
            if v.is_finite() {
                v.clamp(0.05, 1.0)
            } else {
                1.0
            }
        };
        Self {
            active: clamp_alpha(self.active),
            inactive: clamp_alpha(self.inactive),
        }
    }
}

impl Default for OpacityPair {
    fn default() -> Self {
        Self {
            active: 1.0,
            inactive: 1.0,
        }
    }
}

/// Declarative workspace destination in `WindowRule` or dispatch commands.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkspaceTargetSpec {
    /// Numbered workspace in `1..=10`.
    Number(u8),
    /// Named scratchpad/special overlay workspace (e.g., `"scratch"`).
    Special(String),
}

/// Initial window mode selected by static rule evaluation on first surface commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialRuleMode {
    Tiled,
    Floating,
    Fullscreen,
}

/// Pure Wayland-free declarative specification of a `[[window_rule]]` entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowRuleSpec {
    pub match_app_id: Option<String>,
    pub match_title: Option<String>,
    // --- Static rules (evaluated once on initial commit) ---
    pub float: Option<bool>,
    pub tile: Option<bool>,
    pub fullscreen: Option<bool>,
    pub workspace: Option<WorkspaceTargetSpec>,
    pub size: Option<(f64, f64)>,
    pub center: Option<bool>,
    pub monitor: Option<String>,
    // --- Dynamic rules (re-evaluated on app_id/title change or hot-reload) ---
    pub opacity: Option<OpacityPair>,
    pub blur: Option<BlurMode>,
    pub rounding: Option<f64>,
    pub no_shadow: Option<bool>,
    pub border_color: Option<[f32; 4]>,
    pub vrr: Option<bool>,
}

/// Pure Wayland-free declarative specification of a `[[layer_rule]]` entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LayerRuleSpec {
    pub match_namespace: Option<String>,
    pub blur: Option<BlurMode>,
    pub ignore_alpha: Option<f32>,
    pub geometry_corner_radius: Option<f64>,
}

/// Resolved placement hints produced once prior to initial `xdg_toplevel.configure`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StaticRuleOutcome {
    pub initial_mode: Option<InitialRuleMode>,
    pub workspace: Option<WorkspaceTargetSpec>,
    pub size: Option<(f64, f64)>,
    pub center: bool,
    pub monitor: Option<String>,
}

/// Resolved visual/behavioral overrides updated dynamically across window metadata changes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DynamicRuleOverrides {
    pub opacity: Option<OpacityPair>,
    pub blur: Option<BlurMode>,
    pub rounding: Option<f64>,
    pub no_shadow: bool,
    pub border_color: Option<[f32; 4]>,
    pub vrr: Option<bool>,
}

/// Resolved layer-shell overrides.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LayerRuleOverrides {
    pub blur: Option<BlurMode>,
    pub ignore_alpha: Option<f32>,
    pub geometry_corner_radius: Option<f64>,
}

/// Error emitted when compiling a regex inside `[[window_rule]]` or `[[layer_rule]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleCompileError {
    pub rule_index: usize,
    pub pattern: String,
    pub message: String,
}

impl fmt::Display for RuleCompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid regex `{}` in rule #{}: {}",
            self.pattern, self.rule_index, self.message
        )
    }
}

impl std::error::Error for RuleCompileError {}

#[derive(Debug, Clone)]
struct CompiledWindowRule {
    app_id_regex: Option<Regex>,
    title_regex: Option<Regex>,
    spec: WindowRuleSpec,
}

impl CompiledWindowRule {
    fn matches(&self, app_id: &str, title: &str) -> bool {
        if let Some(ref re) = self.app_id_regex
            && !re.is_match(app_id)
        {
            return false;
        }
        if let Some(ref re) = self.title_regex
            && !re.is_match(title)
        {
            return false;
        }
        self.app_id_regex.is_some() || self.title_regex.is_some()
    }
}

#[derive(Debug, Clone)]
struct CompiledLayerRule {
    namespace_regex: Option<Regex>,
    spec: LayerRuleSpec,
}

impl CompiledLayerRule {
    fn matches(&self, namespace: &str) -> bool {
        match self.namespace_regex {
            Some(ref re) => re.is_match(namespace),
            None => false,
        }
    }
}

/// Pre-compiled linear-time (`O(n)`, ReDoS-immune) declarative rule evaluator (`02_WM_SPEC.md` §3.3).
#[derive(Debug, Clone, Default)]
pub struct RuleEngine {
    window_rules: Vec<CompiledWindowRule>,
    layer_rules: Vec<CompiledLayerRule>,
}

impl RuleEngine {
    /// Compiles all window and layer regex patterns once up-front outside the render/event hot-path.
    pub fn compile(
        window_specs: &[WindowRuleSpec],
        layer_specs: &[LayerRuleSpec],
    ) -> Result<Self, RuleCompileError> {
        let mut window_rules = Vec::with_capacity(window_specs.len());
        for (idx, spec) in window_specs.iter().enumerate() {
            let app_id_regex = match spec.match_app_id {
                Some(ref pat) => {
                    Some(Regex::new(pat).map_err(|err| RuleCompileError {
                        rule_index: idx,
                        pattern: pat.clone(),
                        message: err.to_string(),
                    })?)
                }
                None => None,
            };
            let title_regex = match spec.match_title {
                Some(ref pat) => {
                    Some(Regex::new(pat).map_err(|err| RuleCompileError {
                        rule_index: idx,
                        pattern: pat.clone(),
                        message: err.to_string(),
                    })?)
                }
                None => None,
            };
            window_rules.push(CompiledWindowRule {
                app_id_regex,
                title_regex,
                spec: spec.clone(),
            });
        }

        let mut layer_rules = Vec::with_capacity(layer_specs.len());
        for (idx, spec) in layer_specs.iter().enumerate() {
            let namespace_regex = match spec.match_namespace {
                Some(ref pat) => {
                    Some(Regex::new(pat).map_err(|err| RuleCompileError {
                        rule_index: idx,
                        pattern: pat.clone(),
                        message: err.to_string(),
                    })?)
                }
                None => None,
            };
            layer_rules.push(CompiledLayerRule {
                namespace_regex,
                spec: spec.clone(),
            });
        }

        Ok(Self {
            window_rules,
            layer_rules,
        })
    }

    #[inline]
    #[must_use]
    pub fn window_rule_count(&self) -> usize {
        self.window_rules.len()
    }

    /// Evaluates static placement rules once during `initial_commit`. Later matching rules override
    /// earlier matching rules for overlapping properties.
    #[must_use]
    pub fn evaluate_static(&self, app_id: &str, title: &str) -> StaticRuleOutcome {
        let mut out = StaticRuleOutcome::default();

        for rule in &self.window_rules {
            if !rule.matches(app_id, title) {
                continue;
            }
            if rule.spec.tile == Some(true) || rule.spec.float == Some(false) {
                out.initial_mode = Some(InitialRuleMode::Tiled);
            }
            if rule.spec.float == Some(true) {
                out.initial_mode = Some(InitialRuleMode::Floating);
            }
            if rule.spec.fullscreen == Some(true) {
                out.initial_mode = Some(InitialRuleMode::Fullscreen);
            }
            if let Some(ref ws) = rule.spec.workspace {
                out.workspace = Some(ws.clone());
            }
            if let Some((w, h)) = rule.spec.size
                && w.is_finite()
                && h.is_finite()
                && w > 0.0
                && h > 0.0
            {
                out.size = Some((w, h));
            }
            if let Some(center) = rule.spec.center {
                out.center = center;
            }
            if let Some(ref mon) = rule.spec.monitor {
                out.monitor = Some(mon.clone());
            }
        }

        out
    }

    /// Evaluates dynamic appearance/behavior rules on metadata changes or config hot-reload.
    #[must_use]
    pub fn evaluate_dynamic(&self, app_id: &str, title: &str) -> DynamicRuleOverrides {
        let mut out = DynamicRuleOverrides::default();

        for rule in &self.window_rules {
            if !rule.matches(app_id, title) {
                continue;
            }
            if let Some(opacity) = rule.spec.opacity {
                out.opacity = Some(opacity.sanitized());
            }
            if let Some(blur) = rule.spec.blur {
                out.blur = Some(blur);
            }
            if let Some(rounding) = rule.spec.rounding
                && rounding.is_finite()
                && rounding >= 0.0
            {
                out.rounding = Some(rounding);
            }
            if let Some(no_shadow) = rule.spec.no_shadow {
                out.no_shadow = no_shadow;
            }
            if let Some(border_color) = rule.spec.border_color {
                out.border_color = Some(border_color);
            }
            if let Some(vrr) = rule.spec.vrr {
                out.vrr = Some(vrr);
            }
        }

        out
    }

    /// Evaluates layer-shell rules for `namespace`.
    #[must_use]
    pub fn evaluate_layer(&self, namespace: &str) -> LayerRuleOverrides {
        let mut out = LayerRuleOverrides::default();

        for rule in &self.layer_rules {
            if !rule.matches(namespace) {
                continue;
            }
            if let Some(blur) = rule.spec.blur {
                out.blur = Some(blur);
            }
            if let Some(ignore_alpha) = rule.spec.ignore_alpha
                && ignore_alpha.is_finite()
            {
                out.ignore_alpha = Some(ignore_alpha.clamp(0.0, 1.0));
            }
            if let Some(radius) = rule.spec.geometry_corner_radius
                && radius.is_finite()
                && radius >= 0.0
            {
                out.geometry_corner_radius = Some(radius);
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BlurMode, InitialRuleMode, LayerRuleSpec, OpacityPair, RuleEngine, WindowRuleSpec,
        WorkspaceTargetSpec,
    };

    #[test]
    fn static_and_dynamic_window_rules_match_accurately() {
        let specs = vec![
            WindowRuleSpec {
                match_app_id: Some(String::from(
                    "^(org\\.pulseaudio\\.pavucontrol|nm-connection-editor)$",
                )),
                float: Some(true),
                center: Some(true),
                size: Some((820.0, 560.0)),
                blur: Some(BlurMode::Live),
                ..WindowRuleSpec::default()
            },
            WindowRuleSpec {
                match_app_id: Some(String::from("^(kitty|foot)$")),
                opacity: Some(OpacityPair {
                    active: 0.92,
                    inactive: 0.86,
                }),
                blur: Some(BlurMode::Xray),
                workspace: Some(WorkspaceTargetSpec::Number(2)),
                ..WindowRuleSpec::default()
            },
        ];

        let layer_specs = vec![LayerRuleSpec {
            match_namespace: Some(String::from("^(waybar|fuzzel)$")),
            blur: Some(BlurMode::Live),
            ignore_alpha: Some(0.20),
            geometry_corner_radius: Some(10.0),
        }];

        let Ok(engine) = RuleEngine::compile(&specs, &layer_specs) else {
            panic!("valid regex specs must compile");
        };

        let pavu_static = engine.evaluate_static("org.pulseaudio.pavucontrol", "Volume Control");
        assert_eq!(pavu_static.initial_mode, Some(InitialRuleMode::Floating));
        assert!(pavu_static.center);
        assert_eq!(pavu_static.size, Some((820.0, 560.0)));

        let foot_static = engine.evaluate_static("foot", "shell");
        assert_eq!(foot_static.initial_mode, None);
        assert_eq!(foot_static.workspace, Some(WorkspaceTargetSpec::Number(2)));

        let foot_dyn = engine.evaluate_dynamic("foot", "shell");
        assert_eq!(foot_dyn.blur, Some(BlurMode::Xray));
        assert_eq!(
            foot_dyn.opacity,
            Some(OpacityPair {
                active: 0.92,
                inactive: 0.86,
            })
        );

        let waybar_layer = engine.evaluate_layer("waybar");
        assert_eq!(waybar_layer.blur, Some(BlurMode::Live));
        assert_eq!(waybar_layer.ignore_alpha, Some(0.20));
    }

    #[test]
    fn invalid_regex_returns_structured_compile_error() {
        let bad = vec![WindowRuleSpec {
            match_app_id: Some(String::from("([unclosed")),
            ..WindowRuleSpec::default()
        }];
        let err = RuleEngine::compile(&bad, &[]).err();
        assert!(err.is_some());
        if let Some(e) = err {
            assert_eq!(e.rule_index, 0);
        }
    }
}
