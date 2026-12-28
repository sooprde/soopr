#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

pub mod bootstrap;
pub mod edit;
pub mod keybind;
pub mod schema;
pub mod watcher;

pub use bootstrap::{
    BootstrapOptions, BootstrapReport, DEFAULT_SOOPR_TOML, bootstrap_for_config_path,
    bootstrap_user_config_dir, default_xdg_cache_root, default_xdg_config_root,
    ensure_initial_theme_cache_rendered, resolve_defaults_dir,
};

pub use edit::{persist_dotted_key_atomic, set_dotted_key_preserving_format};
pub use keybind::{
    BindAction, BindFlags, CompiledKeymap, KeyLookupQuery, KeyTrigger, KeybindConfigEntry,
    KeybindParseError, ModifiersMask, MouseBindConfigEntry, MouseButtonTrigger,
};
pub use schema::{
    AnimationsConfig, AutostartConfig, BarPolarityPolicy, BarPosition, BlurConfig, ConfigError,
    DecorationConfig, DwindleConfig, FollowMouseMode, GeneralConfig, InputConfig,
    LayerRuleConfigEntry, MAX_INCLUDE_DEPTH, MAX_MATCH_SUBJECT_BYTES, MAX_MATCH_TITLE_BYTES,
    MAX_OUTPUT_SCALE, MAX_WINDOW_RULES, OutputConfigEntry, OutputModeSelector, OutputTransformSpec,
    ShadowConfig, SooprConfig, ThemeConfig, ValidatedConfig, VrrPolicy, WallpaperColors,
    WindowRuleConfigEntry, default_config_path, load_and_validate_config, parse_and_validate_str,
    truncate_match_subject, truncate_match_title, truncate_subject_to,
};
pub use watcher::{ConfigWatchEvent, ConfigWatcher, WATCHER_DEBOUNCE_DURATION};

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::mpsc,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use super::{
        ConfigError, ConfigWatchEvent, ConfigWatcher, MAX_INCLUDE_DEPTH, load_and_validate_config,
        parse_and_validate_str, set_dotted_key_preserving_format,
    };

    #[test]
    fn preset_defaults_and_legacy_aliases() -> Result<(), toml::de::Error> {
        let defaults = super::ThemeConfig::default();
        assert_eq!(defaults.preset, "dark");
        assert_eq!(
            defaults.presets,
            ["dark", "light", "catppuccin-mocha", "catppuccin-latte"]
        );
        for alias in ["adaptive", "rose-pine"] {
            let config: super::SooprConfig = toml::from_str(&format!(
                "[theme]\npreset = '{alias}'\npresets = ['adaptive', 'rose-pine', 'catppuccin-mocha', 'catppuccin-latte']"
            ))?;
            assert_eq!(config.theme, defaults);
        }
        let custom: super::ThemeConfig =
            toml::from_str("preset = 'light'\npresets = ['custom', 'rose-pine', 'adaptive']")?;
        assert_eq!(custom.preset, "light");
        assert_eq!(custom.presets, ["custom", "dark"]);
        Ok(())
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "soopr-config-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn full_spec_example_soopr_toml_parses_cleanly() {
        let dir = unique_temp_dir("spec-example");
        let mon_path = dir.join("local-monitors.toml");
        let root_path = dir.join("soopr.toml");

        assert!(
            fs::write(
                &mon_path,
                r#"
[[output]]
match_name = "HDMI-A-1"
mode = "preferred"
scale = 1.25
position = [1920, 0]
"#,
            )
            .is_ok()
        );

        let sample = r#"
include = ["local-monitors.toml"]

[general]
layout = "dwindle"
gaps_in = 5.0
gaps_out = 10.0
border_width = 2.0
border_angle_deg = 45.0
vrr = "on-demand"

[dwindle]
smart_split = true
preserve_split = true
default_split_ratio = 0.50

[decoration]
corner_radius = 10.0
dim_special = 0.25

[decoration.shadow]
enabled = true
radius = 18.0
spread = 2.0
offset = [0.0, 4.0]
opacity_active = 0.45
opacity_inactive = 0.22

[decoration.blur]
enabled = true
default_window_mode = "xray"
passes = 99
offset = 3.0
noise = 0.02
saturation = 1.35
xray_animated_policy = "throttle-30fps"

[input]
kb_layout = "us"
kb_options = "caps:escape"
repeat_delay_ms = 220
repeat_rate_hz = 35
follow_mouse = "hover"

[[output]]
match_name = "eDP-1"
mode = "preferred"
scale = 1.5
position = [0, 0]

[[window_rule]]
match_app_id = "^(org\\.pulseaudio\\.pavucontrol|nm-connection-editor)$"
float = true
center = true
size = [820, 560]
blur = "live"

[[window_rule]]
match_app_id = "^kitty$"
opacity = { active = 0.92, inactive = 0.86 }
blur = "xray"

[[layer_rule]]
match_namespace = "^(waybar|fuzzel)$"
blur = "live"
ignore_alpha = 0.20
geometry_corner_radius = 10.0

[[bind]]
mods = ["SUPER"]
key = "Return"
action = { spawn = ["kitty"] }

[[bind]]
mods = ["SUPER"]
key = "q"
action = "close_active"

[[bind]]
mods = ["SUPER", "SHIFT"]
key = "Space"
action = "toggle_floating"

[[bind]]
mods = ["SUPER"]
key = "s"
action = { toggle_special = "scratch" }

[[bindl]]
mods = []
key = "XF86AudioMute"
action = { spawn = ["wpctl", "set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"] }

[[bindm]]
mods = ["SUPER"]
button = "left"
action = "move_window"

[[bindm]]
mods = ["SUPER"]
button = "right"
action = "resize_window"
"#;

        assert!(fs::write(&root_path, sample).is_ok());

        let loaded = load_and_validate_config(&root_path);
        assert!(loaded.is_ok(), "expected Ok, got: {loaded:?}");
        if let Ok(validated) = loaded {
            // `passes = 99` automatically clamped to safe ceiling `8`.
            assert_eq!(validated.config.decoration.blur.passes, 8);
            // Merged outputs from `local-monitors.toml` + `soopr.toml`.
            assert_eq!(validated.config.output.len(), 2);
            assert_eq!(validated.config.window_rule.len(), 2);
            assert_eq!(validated.rules.window_rule_count(), 5); // Authentication and file picker fallbacks.
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn include_depth_limit_4_and_cycle_detection_enforced() {
        let dir = unique_temp_dir("include-depth");
        // Chain: f0 -> f1 -> f2 -> f3 -> f4 -> f5 (depth 5 > MAX_INCLUDE_DEPTH 4)
        for d in 0..=5 {
            let path = dir.join(format!("f{d}.toml"));
            let content = if d < 5 {
                format!(
                    "include = [\"f{}.toml\"]\n[general]\ngaps_in = {d}.0\n",
                    d + 1
                )
            } else {
                String::from("[general]\ngaps_in = 5.0\n")
            };
            assert!(fs::write(path, content).is_ok());
        }

        // f1 -> f2 -> f3 -> f4 -> f5 has max depth 4 => MUST SUCCEED.
        let ok_res = load_and_validate_config(&dir.join("f1.toml"));
        assert!(ok_res.is_ok());

        // f0 -> ... -> f5 reaches depth 5 => MUST FAIL with IncludeDepthExceeded.
        let err_res = load_and_validate_config(&dir.join("f0.toml"));
        assert!(matches!(
            err_res,
            Err(ConfigError::IncludeDepthExceeded {
                max_depth: MAX_INCLUDE_DEPTH,
                ..
            })
        ));

        // Circular symlink/include: a.toml -> b.toml -> a.toml => MUST FAIL with IncludeCycle.
        assert!(fs::write(dir.join("a.toml"), "include = [\"b.toml\"]\n").is_ok());
        assert!(fs::write(dir.join("b.toml"), "include = [\"a.toml\"]\n").is_ok());
        let cycle_res = load_and_validate_config(&dir.join("a.toml"));
        assert!(matches!(cycle_res, Err(ConfigError::IncludeCycle { .. })));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_preserving_toml_edit_retains_user_comments() {
        let orig = "# Top user comment\n[general]\ngaps_in = 5.0 # inline note\ngaps_out = 10.0\n";
        let edited = set_dotted_key_preserving_format(orig, "general.gaps_in", "14.0");
        assert!(edited.is_ok());
        if let Ok(text) = edited {
            assert!(text.contains("# Top user comment"));
            assert!(text.contains("# inline note"));
            assert!(text.contains("gaps_in = 14.0"));
        }
    }

    #[test]
    fn syntax_error_reports_accurate_line_and_column() {
        let broken = "[general]\ngaps_in = 5.0\ninvalid_toml = [[[\n";
        let res = parse_and_validate_str(broken, std::path::Path::new("soopr.toml"));
        match res {
            Err(ConfigError::TomlSyntax { line, column, .. }) => {
                assert_eq!(line, 3);
                assert!(column >= 1);
            }
            other => panic!("expected TomlSyntax error with line 3, got: {other:?}"),
        }
    }

    #[test]
    fn companion_rename_does_not_reload_toml() -> Result<(), Box<dyn std::error::Error>> {
        let dir = unique_temp_dir("companion-watch");
        let cache = dir.join("theme");
        fs::create_dir_all(&cache)?;
        let uniforms = cache.join("uniforms.json");
        let (tx, rx) = mpsc::channel();
        let notify = tx.clone();
        let watcher = ConfigWatcher::start_with_companion(
            dir.join("soopr.toml"),
            &[],
            move |_| {
                let _ = tx.send(false);
            },
            Some(uniforms.clone()),
            move || {
                let _ = notify.send(true);
            },
        )?;
        for content in ["light", "dark", "light"] {
            let tmp = cache.join(".tmp");
            fs::write(&tmp, content)?;
            fs::rename(tmp, &uniforms)?;
            assert!(rx.recv_timeout(Duration::from_secs(3))?);
        }
        drop(watcher);
        assert!(rx.try_recv().is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn parent_dir_watcher_catches_atomic_mv_and_rejects_corrupt_toml() {
        let dir = unique_temp_dir("watcher-mv");
        let root_path = dir.join("soopr.toml");
        assert!(fs::write(&root_path, "[general]\ngaps_in = 5.0\n").is_ok());

        let (tx, rx) = mpsc::channel::<ConfigWatchEvent>();
        let watcher = ConfigWatcher::start(root_path.clone(), &[], move |evt| {
            let _ = tx.send(evt);
        });
        assert!(watcher.is_ok());
        let _keep_alive = watcher;

        // 1. Simulate Vim/Neovim or `mv` atomic inode replacement (`write .bak` -> `rename`).
        let staging =
            std::env::temp_dir().join(format!("soopr-atomic-staging-{}.toml", std::process::id()));
        assert!(fs::write(&staging, "[general]\ngaps_in = 14.0\n").is_ok());
        assert!(fs::rename(&staging, &root_path).is_ok());

        let first_evt = rx.recv_timeout(Duration::from_secs(3));
        assert!(first_evt.is_ok(), "timed out waiting for atomic mv reload");
        if let Ok(ConfigWatchEvent::Reloaded(validated)) = first_evt {
            assert!((validated.config.general.gaps_in - 14.0).abs() < 1e-9);
        } else {
            panic!("expected Reloaded event after atomic rename, got: {first_evt:?}");
        }

        // 2. Inject broken TOML syntax -> watcher emits ReloadFailed with line/column.
        assert!(
            fs::write(
                &root_path,
                "[general]\ngaps_in = 14.0\ninvalid_toml = [[[\n"
            )
            .is_ok()
        );
        let second_evt = rx.recv_timeout(Duration::from_secs(3));
        assert!(
            second_evt.is_ok(),
            "timed out waiting for corrupt TOML rejection"
        );
        match second_evt {
            Ok(ConfigWatchEvent::ReloadFailed(err)) => {
                assert_eq!(err.line(), Some(3));
                assert!(err.column().is_some());
            }
            other => panic!("expected ReloadFailed event, got: {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_mode_and_transform_selectors_parse_and_validate() {
        use std::path::Path;

        use super::{OutputModeSelector, OutputTransformSpec};

        assert_eq!(
            OutputModeSelector::parse("preferred"),
            Ok(OutputModeSelector::Preferred)
        );
        assert_eq!(
            OutputModeSelector::parse("1920x1080"),
            Ok(OutputModeSelector::Resolution {
                width: 1920,
                height: 1080
            })
        );
        assert_eq!(
            OutputModeSelector::parse("2560x1440@239.97Hz"),
            Ok(OutputModeSelector::ResolutionRefresh {
                width: 2560,
                height: 1440,
                refresh_mhz: 239_970
            })
        );
        assert!(OutputModeSelector::parse("invalid-mode").is_err());

        assert_eq!(
            OutputTransformSpec::parse("90"),
            Ok(OutputTransformSpec::Rotate90)
        );
        assert_eq!(
            OutputTransformSpec::parse("flipped-270"),
            Ok(OutputTransformSpec::Flipped270)
        );
        assert!(OutputTransformSpec::parse("45deg").is_err());

        let valid = parse_and_validate_str(
            r#"
[[output]]
match_name = "DP-1"
mode = "2560x1440@240"
scale = 1.25
transform = "90"
"#,
            Path::new("virtual.toml"),
        );
        assert!(valid.is_ok(), "expected valid [[output]], got: {valid:?}");
        if let Ok(v) = valid {
            assert_eq!(v.config.output.first().and_then(|o| o.position), None);
        }

        let invalid = parse_and_validate_str(
            r#"
[[output]]
match_name = "DP-1"
mode = "1920x1080"
transform = "bogus"
"#,
            Path::new("virtual.toml"),
        );
        assert!(invalid.is_err());
    }

    #[test]
    fn extreme_blur_passes_and_decoration_border_width_clamp_cleanly() {
        let valid = parse_and_validate_str(
            r#"
[decoration]
border_width = 3.5

[decoration.blur]
passes = 999
"#,
            std::path::Path::new("virtual.toml"),
        );
        assert!(
            valid.is_ok(),
            "extreme blur passes must clamp, got: {valid:?}"
        );
        if let Ok(v) = valid {
            assert_eq!(v.config.decoration.blur.passes, 8);
            assert!((v.config.effective_border_width() - 3.5).abs() < 1e-9);
            assert!((v.config.to_layout_params().border_width - 3.5).abs() < 1e-9);
        }

        let zero_passes = parse_and_validate_str(
            r#"
[decoration.blur]
passes = -10
"#,
            std::path::Path::new("virtual.toml"),
        );
        assert!(zero_passes.is_ok());
        if let Ok(v) = zero_passes {
            assert_eq!(v.config.decoration.blur.passes, 1);
        }
    }

    #[test]
    fn embedded_default_soopr_toml_parses_and_compiles_cleanly() {
        let parsed = parse_and_validate_str(
            super::DEFAULT_SOOPR_TOML,
            std::path::Path::new("defaults/soopr.toml"),
        );
        assert!(
            parsed.is_ok(),
            "defaults/soopr.toml failed validation: {parsed:?}"
        );
        if let Ok(validated) = parsed {
            assert!(!validated.config.autostart.commands.is_empty());
            assert!(!validated.config.bind.is_empty());
            assert!(!validated.config.binde.is_empty());
            assert!(!validated.config.bindl.is_empty());
            assert!(!validated.config.bindm.is_empty());
            // Guarantee portability: no hardcoded developer home path or hyde-shell dependency.
            assert!(!super::DEFAULT_SOOPR_TOML.contains("/home/"));
            assert!(!super::DEFAULT_SOOPR_TOML.contains("hyde-shell"));
            // SwayNC replaces mako as the default notification daemon / Control Center.
            assert!(
                validated
                    .config
                    .autostart
                    .commands
                    .iter()
                    .any(|cmd| cmd.first().map(String::as_str) == Some("swaync"))
            );
            assert!(
                !validated
                    .config
                    .autostart
                    .commands
                    .iter()
                    .any(|cmd| cmd.iter().any(|arg| arg.contains("mako")))
            );
            assert!(validated.config.bind.iter().any(|b| {
                b.key == "n"
                    && b.mods == [String::from("SUPER")]
                    && b.action
                        == super::BindAction::Spawn(vec![
                            String::from("soopr-panel"),
                            String::from("swaync"),
                        ])
            }));
            for ns in [
                "waybar",
                "swaync-control-center",
                "swaync-notification-window",
                "launcher",
            ] {
                assert!(
                    validated.rules.evaluate_layer(ns).blur.is_some(),
                    "layer namespace `{ns}` must receive compositor blur"
                );
            }
            let launcher_rule = validated.rules.evaluate_layer("launcher");
            assert_eq!(launcher_rule.ignore_alpha, Some(0.15));
            assert_eq!(launcher_rule.geometry_corner_radius, Some(16.0));
            assert_eq!(
                validated.config.theme.presets,
                vec![
                    String::from("dark"),
                    String::from("light"),
                    String::from("catppuccin-mocha"),
                    String::from("catppuccin-latte"),
                ]
            );
            assert_eq!(
                validated.config.theme.bar_polarity,
                super::BarPolarityPolicy::Theme
            );
            assert!(
                validated
                    .rules
                    .evaluate_layer("waybar")
                    .ignore_alpha
                    .is_some_and(|a| a < 0.07),
                "waybar blur mask must stay below the 0.07 minimum adaptive scrim alpha"
            );
        }
    }

    #[test]
    fn first_run_bootstrap_populates_empty_dir_and_preserves_existing_files() {
        use super::{BootstrapOptions, bootstrap_user_config_dir};

        let tmp = unique_temp_dir("bootstrap");
        let first = bootstrap_user_config_dir(&tmp, BootstrapOptions::default());
        assert!(first.is_ok(), "first bootstrap failed: {first:?}");
        if let Ok(rep) = first {
            assert_eq!(rep.created_files.len(), 15);
            assert!(rep.skipped_existing.is_empty());
        }

        let soopr_toml = tmp.join("soopr").join("soopr.toml");
        assert_eq!(
            fs::read(tmp.join("soopr/gtk-frame.css")).ok(),
            Some(Vec::new())
        );
        let portal = tmp.join("xdg-desktop-portal/soopr-portals.conf");
        assert!(fs::read_to_string(&portal).is_ok_and(|text| {
            text.contains("default=gtk\norg.freedesktop.impl.portal.FileChooser=soopr")
        }));
        assert!(fs::write(&portal, "[preferred]\ndefault=custom\n").is_ok());
        let waybar_css = tmp.join("waybar").join("style.css");
        assert!(soopr_toml.is_file());
        assert!(waybar_css.is_file());
        assert!(tmp.join("swaync").join("config.json").is_file());
        assert!(tmp.join("swaync").join("style.css").is_file());
        assert!(tmp.join("gtk-3.0").join("gtk.css").is_file());
        assert!(tmp.join("gtk-4.0").join("gtk.css").is_file());
        assert!(tmp.join("fastfetch/config.jsonc").is_file());
        assert!(tmp.join("fish/conf.d/soopr.fish").is_file());
        assert!(!tmp.join("mako").join("config").exists());
        assert!(tmp.join("soopr").join("themes").is_dir());
        assert!(tmp.join("soopr").join("templates").is_dir());

        // User customizes waybar/style.css and soopr.toml -> second run must not overwrite either!
        let custom_marker = "/* user custom stylesheet */\n";
        assert!(fs::write(&waybar_css, custom_marker).is_ok());

        let second = bootstrap_user_config_dir(&tmp, BootstrapOptions::default());
        assert_eq!(
            fs::read_to_string(&portal).ok().as_deref(),
            Some("[preferred]\ndefault=custom\n")
        );
        assert!(second.is_ok());
        if let Ok(rep2) = second {
            assert!(rep2.created_files.is_empty());
            assert_eq!(rep2.skipped_existing.len(), 15);
        }
        assert_eq!(
            fs::read_to_string(&waybar_css).ok().as_deref(),
            Some(custom_marker)
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
