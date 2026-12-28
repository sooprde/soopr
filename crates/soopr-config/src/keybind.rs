use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};
use soopr_core::layout::Direction;
use xkbcommon::xkb::{KEYSYM_CASE_INSENSITIVE, KEYSYM_NO_FLAGS, Keysym, keysym_from_name};

#[inline]
const fn keysym_raw_to_lower(raw: u32) -> u32 {
    match raw {
        0x0041..=0x005A | 0x00C0..=0x00D6 | 0x00D8..=0x00DE => raw + 0x20,
        other => other,
    }
}

/// Normalized modifier bitmask independent of Wayland/Smithay types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ModifiersMask {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

impl ModifiersMask {
    pub fn from_names(names: &[String]) -> Result<Self, KeybindParseError> {
        let mut mask = Self::default();
        for raw in names {
            match raw.trim().to_ascii_uppercase().as_str() {
                "" => {}
                "SUPER" | "LOGO" | "MOD4" | "WIN" | "META" => mask.logo = true,
                "SHIFT" => mask.shift = true,
                "CTRL" | "CONTROL" => mask.ctrl = true,
                "ALT" | "MOD1" => mask.alt = true,
                unknown => {
                    return Err(KeybindParseError(format!(
                        "unknown modifier `{unknown}` (expected SUPER, SHIFT, CTRL, or ALT)"
                    )));
                }
            }
        }
        Ok(mask)
    }
}

/// Key trigger resolved either to an XKB keysym or a raw evdev/XKB keycode (`code:<u32>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyTrigger {
    Keysym(u32),
    RawKeycode(u32),
}

impl KeyTrigger {
    pub fn parse(raw: &str) -> Result<Self, KeybindParseError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(KeybindParseError(String::from("empty key trigger")));
        }

        if let Some(code_str) = trimmed.strip_prefix("code:") {
            let code = code_str.trim().parse::<u32>().map_err(|_| {
                KeybindParseError(format!(
                    "invalid raw keycode `{trimmed}` (expected `code:<u32>`)"
                ))
            })?;
            return Ok(Self::RawKeycode(code));
        }

        // Common ergonomic aliases mapped to canonical XKB keysym names.
        let canonical = match trimmed {
            "Space" | "SPACE" => "space",
            "Enter" | "ENTER" => "Return",
            "Esc" | "ESC" => "Escape",
            "Backspace" | "BACKSPACE" => "BackSpace",
            "PgUp" | "PageUp" => "Page_Up",
            "XF86_Print" | "XF86Print" => "Print",
            "PgDn" | "PageDown" => "Page_Down",
            other => other,
        };

        let sym = keysym_from_name(canonical, KEYSYM_NO_FLAGS);
        if sym != Keysym::NoSymbol {
            return Ok(Self::Keysym(keysym_raw_to_lower(sym.raw())));
        }

        let sym_ci = keysym_from_name(canonical, KEYSYM_CASE_INSENSITIVE);
        if sym_ci != Keysym::NoSymbol {
            return Ok(Self::Keysym(keysym_raw_to_lower(sym_ci.raw())));
        }

        Err(KeybindParseError(format!(
            "unrecognized XKB keysym `{trimmed}`"
        )))
    }
}

/// Mouse button trigger for `[[bindm]]` (`left`, `right`, `middle`, or `mouse:<u32>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButtonTrigger {
    /// `BTN_LEFT` (`0x110` / `272`)
    Left,
    /// `BTN_RIGHT` (`0x111` / `273`)
    Right,
    /// `BTN_MIDDLE` (`0x112` / `274`)
    Middle,
    /// Explicit Linux input event button code.
    Code(u32),
}

impl MouseButtonTrigger {
    pub const BTN_LEFT_CODE: u32 = 0x110;
    pub const BTN_RIGHT_CODE: u32 = 0x111;
    pub const BTN_MIDDLE_CODE: u32 = 0x112;

    pub fn parse(raw: &str) -> Result<Self, KeybindParseError> {
        let trimmed = raw.trim();
        if let Some(num_str) = trimmed.strip_prefix("mouse:") {
            let code = num_str.trim().parse::<u32>().map_err(|_| {
                KeybindParseError(format!(
                    "invalid mouse button code `{trimmed}` (expected `mouse:<u32>`)"
                ))
            })?;
            return Ok(Self::Code(code));
        }

        match trimmed.to_ascii_lowercase().as_str() {
            "left" | "mouse_left" | "btn_left" | "272" => Ok(Self::Left),
            "right" | "mouse_right" | "btn_right" | "273" => Ok(Self::Right),
            "middle" | "mouse_middle" | "btn_middle" | "274" => Ok(Self::Middle),
            other => Err(KeybindParseError(format!(
                "unknown mouse button `{other}` (expected `left`, `right`, `middle`, or `mouse:<u32>`)"
            ))),
        }
    }

    #[inline]
    #[must_use]
    pub const fn matches_code(self, button_code: u32) -> bool {
        match self {
            Self::Left => button_code == Self::BTN_LEFT_CODE,
            Self::Right => button_code == Self::BTN_RIGHT_CODE,
            Self::Middle => button_code == Self::BTN_MIDDLE_CODE,
            Self::Code(c) => button_code == c,
        }
    }
}

/// Execution flags distinguishing `bind`, `binde`, `bindl`, and `bindr` (`02_WM_SPEC.md` §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct BindFlags {
    /// Repeats while held according to seat repeat rate (`binde`).
    pub repeat: bool,
    /// Allowed to execute even while `ext-session-lock-v1` is active (`bindl`).
    pub locked: bool,
    /// Triggers on `KeyState::Released` instead of `KeyState::Pressed` (`bindr`).
    pub on_release: bool,
}

/// Compositor action bound to a keyboard shortcut or mouse grab (`02_WM_SPEC.md` §4.2).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum BindAction {
    Spawn(Vec<String>),
    SpawnDefaultTerminal,
    CloseActive,
    ToggleFullscreen,
    ToggleSticky,
    ToggleAlwaysOnTop,
    ToggleFloating,
    FocusNext,
    Focus(Direction),
    Swap(Direction),
    Resize { dx: f64, dy: f64 },
    Workspace(u8),
    MoveToWorkspace { index: u8, follow: bool },
    ToggleSpecial(String),
    MoveToSpecial { name: String, follow: bool },
    Submap(String),
    MoveWindow,
    ResizeWindow,
    ReloadConfig,
    Exit,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawBindAction {
    Simple(String),
    Spawn { spawn: Vec<String> },
    Focus { focus: String },
    Swap { swap: String },
    Resize { resize: [f64; 2] },
    Workspace { workspace: u8 },
    MoveToWorkspace { move_to_workspace: u8 },
    MoveToWorkspaceSilent { move_to_workspace_silent: u8 },
    ToggleSpecial { toggle_special: String },
    MoveToSpecial { move_to_special: String },
    MoveToSpecialSilent { move_to_special_silent: String },
    Submap { submap: String },
}

impl<'de> Deserialize<'de> for BindAction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawBindAction::deserialize(deserializer)?;
        match raw {
            RawBindAction::Simple(s) => match s.trim().to_ascii_lowercase().as_str() {
                "spawn_terminal" => Ok(Self::SpawnDefaultTerminal),
                "focus_next" => Ok(Self::FocusNext),
                "close_active" | "killactive" => Ok(Self::CloseActive),
                "toggle_fullscreen" | "fullscreen" => Ok(Self::ToggleFullscreen),
                "toggle_sticky" => Ok(Self::ToggleSticky),
                "toggle_always_on_top" => Ok(Self::ToggleAlwaysOnTop),
                "toggle_floating" | "togglefloating" => Ok(Self::ToggleFloating),
                "move_window" | "movewindow" => Ok(Self::MoveWindow),
                "resize_window" | "resizewindow" => Ok(Self::ResizeWindow),
                "reload_config" | "reload" => Ok(Self::ReloadConfig),
                "reset_submap" => Ok(Self::Submap(String::from("default"))),
                "exit" | "quit" => Ok(Self::Exit),
                other => Err(serde::de::Error::custom(format!(
                    "unknown bind action `{other}`"
                ))),
            },
            RawBindAction::Spawn { spawn } => {
                if spawn.is_empty() {
                    Err(serde::de::Error::custom(
                        "`spawn` command array must not be empty",
                    ))
                } else {
                    Ok(Self::Spawn(spawn))
                }
            }
            RawBindAction::Focus { focus } => parse_direction(&focus)
                .map(Self::Focus)
                .map_err(serde::de::Error::custom),
            RawBindAction::Swap { swap } => parse_direction(&swap)
                .map(Self::Swap)
                .map_err(serde::de::Error::custom),
            RawBindAction::Resize { resize: [dx, dy] } => Ok(Self::Resize { dx, dy }),
            RawBindAction::Workspace { workspace } => {
                if (1..=10).contains(&workspace) {
                    Ok(Self::Workspace(workspace))
                } else {
                    Err(serde::de::Error::custom(format!(
                        "workspace index `{workspace}` out of range 1..=10"
                    )))
                }
            }
            RawBindAction::MoveToWorkspace { move_to_workspace } => {
                if (1..=10).contains(&move_to_workspace) {
                    Ok(Self::MoveToWorkspace {
                        index: move_to_workspace,
                        follow: true,
                    })
                } else {
                    Err(serde::de::Error::custom(format!(
                        "workspace index `{move_to_workspace}` out of range 1..=10"
                    )))
                }
            }
            RawBindAction::MoveToWorkspaceSilent {
                move_to_workspace_silent,
            } => {
                if (1..=10).contains(&move_to_workspace_silent) {
                    Ok(Self::MoveToWorkspace {
                        index: move_to_workspace_silent,
                        follow: false,
                    })
                } else {
                    Err(serde::de::Error::custom(format!(
                        "workspace index `{move_to_workspace_silent}` out of range 1..=10"
                    )))
                }
            }
            RawBindAction::ToggleSpecial { toggle_special } => {
                Ok(Self::ToggleSpecial(toggle_special))
            }
            RawBindAction::MoveToSpecial { move_to_special } => Ok(Self::MoveToSpecial {
                name: move_to_special,
                follow: true,
            }),
            RawBindAction::MoveToSpecialSilent {
                move_to_special_silent,
            } => Ok(Self::MoveToSpecial {
                name: move_to_special_silent,
                follow: false,
            }),
            RawBindAction::Submap { submap } => Ok(Self::Submap(submap)),
        }
    }
}

fn parse_direction(s: &str) -> Result<Direction, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "left" | "l" => Ok(Direction::Left),
        "right" | "r" => Ok(Direction::Right),
        "up" | "u" => Ok(Direction::Up),
        "down" | "d" => Ok(Direction::Down),
        other => Err(format!(
            "invalid direction `{other}` (expected left, right, up, or down)"
        )),
    }
}

/// Raw `[[bind]]` / `[[binde]]` / `[[bindl]]` / `[[bindr]]` entry in `soopr.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeybindConfigEntry {
    #[serde(default)]
    pub mods: Vec<String>,
    pub key: String,
    pub action: BindAction,
    #[serde(default = "default_submap_name")]
    pub submap: String,
}

/// Raw `[[bindm]]` mouse grab entry in `soopr.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MouseBindConfigEntry {
    #[serde(default)]
    pub mods: Vec<String>,
    pub button: String,
    pub action: BindAction,
    #[serde(default = "default_submap_name")]
    pub submap: String,
}

fn default_submap_name() -> String {
    String::from("default")
}

/// Error emitted when parsing modifiers, keysyms, or mouse buttons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindParseError(pub String);

impl fmt::Display for KeybindParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KeybindParseError {}

#[derive(Debug, Clone)]
pub struct CompiledKeybind {
    pub submap: String,
    pub mods: ModifiersMask,
    pub trigger: KeyTrigger,
    pub flags: BindFlags,
    pub action: BindAction,
}

#[derive(Debug, Clone)]
pub struct CompiledMouseBind {
    pub submap: String,
    pub mods: ModifiersMask,
    pub button: MouseButtonTrigger,
    pub action: BindAction,
}

/// Pre-compiled keybind and mouse-bind lookup table with submap Escape safety (`02_WM_SPEC.md` §3.1).
#[derive(Debug, Clone, Default)]
pub struct CompiledKeymap {
    keybinds: Vec<CompiledKeybind>,
    mousebinds: Vec<CompiledMouseBind>,
}

/// Lookup input parameters for a single keyboard event.
#[derive(Debug, Clone, Copy)]
pub struct KeyLookupQuery<'a> {
    pub submap: &'a str,
    pub mods: ModifiersMask,
    pub modified_keysym: u32,
    pub raw_keysym: u32,
    pub raw_keycode: u32,
    pub on_release: bool,
    pub is_repeat: bool,
    pub session_locked: bool,
}

pub const GRAB_ESCAPE_MODS: ModifiersMask = ModifiersMask {
    logo: true,
    shift: true,
    ctrl: false,
    alt: false,
};
pub const VT_MODS: ModifiersMask = ModifiersMask {
    logo: false,
    shift: false,
    ctrl: true,
    alt: true,
};

#[derive(Serialize)]
#[serde(untagged)]
enum ShortcutAction<'a> {
    Configured(&'a BindAction),
    Internal { internal: &'static str },
}

#[derive(Serialize)]
pub struct Shortcut<'a> {
    submap: &'a str,
    chord: String,
    flags: BindFlags,
    action: ShortcutAction<'a>,
}

impl CompiledKeymap {
    /// Include synthesized submap exits and preserve first-match precedence.
    pub fn shortcuts(&self) -> Vec<Shortcut<'_>> {
        fn chord(mods: ModifiersMask, key: String) -> String {
            let mut parts = Vec::new();
            for (set, name) in [
                (mods.logo, "Super"),
                (mods.ctrl, "Ctrl"),
                (mods.alt, "Alt"),
                (mods.shift, "Shift"),
            ] {
                if set {
                    parts.push(name);
                }
            }
            parts.push(&key);
            parts.join("+")
        }
        let keys = self.keybinds.iter().map(|b| {
            let key = match b.trigger {
                KeyTrigger::RawKeycode(code) => format!("code:{code}"),
                KeyTrigger::Keysym(raw) => {
                    let name = xkbcommon::xkb::keysym_get_name(Keysym::new(raw));
                    if name.len() == 1 {
                        name.to_uppercase()
                    } else {
                        name
                    }
                }
            };
            Shortcut {
                submap: &b.submap,
                chord: chord(b.mods, key),
                flags: b.flags,
                action: ShortcutAction::Configured(&b.action),
            }
        });
        keys.chain(self.mousebinds.iter().map(|b| {
            let button = match b.button {
                MouseButtonTrigger::Left => "Left drag".into(),
                MouseButtonTrigger::Right => "Right drag".into(),
                MouseButtonTrigger::Middle => "Middle drag".into(),
                MouseButtonTrigger::Code(code) => format!("Mouse {code}"),
            };
            Shortcut {
                submap: &b.submap,
                chord: chord(b.mods, button),
                flags: BindFlags::default(),
                action: ShortcutAction::Configured(&b.action),
            }
        }))
        .chain(
            [
                (GRAB_ESCAPE_MODS, "Escape", "Release input grabs"),
                (VT_MODS, "F1–F12", "Switch virtual terminal"),
                (
                    ModifiersMask::default(),
                    "Escape",
                    "Dismiss menu or preview",
                ),
            ]
            .into_iter()
            .map(|(mods, key, internal)| Shortcut {
                submap: "default",
                chord: chord(mods, key.to_owned()),
                flags: BindFlags::default(),
                action: ShortcutAction::Internal { internal },
            }),
        )
        .collect()
    }

    pub fn compile(
        binds: &[KeybindConfigEntry],
        binde: &[KeybindConfigEntry],
        bindl: &[KeybindConfigEntry],
        bindel: &[KeybindConfigEntry],
        bindr: &[KeybindConfigEntry],
        bindm: &[MouseBindConfigEntry],
    ) -> Result<Self, KeybindParseError> {
        let mut keybinds = Vec::with_capacity(
            binds.len() + binde.len() + bindl.len() + bindel.len() + bindr.len() + 2,
        );
        let mut custom_submaps: Vec<String> = Vec::new();

        let groups = [
            (
                binds,
                BindFlags {
                    repeat: false,
                    locked: false,
                    on_release: false,
                },
            ),
            (
                binde,
                BindFlags {
                    repeat: true,
                    locked: false,
                    on_release: false,
                },
            ),
            (
                bindl,
                BindFlags {
                    repeat: false,
                    locked: true,
                    on_release: false,
                },
            ),
            (
                bindel,
                BindFlags {
                    repeat: true,
                    locked: true,
                    on_release: false,
                },
            ),
            (
                bindr,
                BindFlags {
                    repeat: false,
                    locked: false,
                    on_release: true,
                },
            ),
        ];

        for (entries, flags) in groups {
            for entry in entries {
                let mods = ModifiersMask::from_names(&entry.mods)?;
                let trigger = KeyTrigger::parse(&entry.key)?;
                let submap = normalize_submap(&entry.submap);
                if submap != "default" && !custom_submaps.contains(&submap) {
                    custom_submaps.push(submap.clone());
                }
                if let BindAction::Submap(ref target_sm) = entry.action {
                    let norm = normalize_submap(target_sm);
                    if norm != "default" && !custom_submaps.contains(&norm) {
                        custom_submaps.push(norm);
                    }
                }
                keybinds.push(CompiledKeybind {
                    submap,
                    mods,
                    trigger,
                    flags,
                    action: entry.action.clone(),
                });
            }
        }

        // `02_WM_SPEC.md` §3.1: Every non-default submap MUST provide `Escape` back to `"default"`.
        let esc_trigger = KeyTrigger::Keysym(Keysym::Escape.raw());
        for sm in custom_submaps {
            let has_escape = keybinds.iter().any(|kb| {
                kb.submap == sm
                    && kb.mods == ModifiersMask::default()
                    && kb.trigger == esc_trigger
                    && !kb.flags.on_release
            });
            if !has_escape {
                keybinds.push(CompiledKeybind {
                    submap: sm,
                    mods: ModifiersMask::default(),
                    trigger: esc_trigger,
                    flags: BindFlags::default(),
                    action: BindAction::Submap(String::from("default")),
                });
            }
        }

        let mut mousebinds = Vec::with_capacity(bindm.len());
        for entry in bindm {
            let mods = ModifiersMask::from_names(&entry.mods)?;
            let button = MouseButtonTrigger::parse(&entry.button)?;
            mousebinds.push(CompiledMouseBind {
                submap: normalize_submap(&entry.submap),
                mods,
                button,
                action: entry.action.clone(),
            });
        }

        Ok(Self {
            keybinds,
            mousebinds,
        })
    }

    pub(crate) fn default_press_count(&self, mods: ModifiersMask, trigger: KeyTrigger) -> usize {
        self.keybinds
            .iter()
            .filter(|b| {
                b.submap == "default"
                    && !b.flags.on_release
                    && b.mods == mods
                    && b.trigger == trigger
            })
            .count()
    }

    /// Matches a key press or release against the active submap.
    /// Returns `Some(Some(action))` when a bind should fire, `Some(None)` when the key should be
    /// intercepted/suppressed (e.g., key-repeat on a non-repeatable `bind`), or `None` to forward
    /// the key event to the focused Wayland client.
    #[must_use]
    pub fn match_key(&self, query: KeyLookupQuery<'_>) -> Option<Option<BindAction>> {
        let lower_modified = keysym_raw_to_lower(query.modified_keysym);
        let lower_raw = keysym_raw_to_lower(query.raw_keysym);

        for kb in &self.keybinds {
            if kb.submap != query.submap {
                continue;
            }
            if kb.flags.on_release != query.on_release {
                continue;
            }
            if query.session_locked && !kb.flags.locked {
                continue;
            }
            if kb.mods != query.mods {
                continue;
            }

            let trigger_matches = match kb.trigger {
                KeyTrigger::Keysym(sym) => sym == lower_modified || sym == lower_raw,
                KeyTrigger::RawKeycode(code) => code == query.raw_keycode,
            };
            if !trigger_matches {
                continue;
            }

            if query.is_repeat && !kb.flags.repeat {
                return Some(None);
            }
            return Some(Some(kb.action.clone()));
        }

        None
    }

    /// Matches a mouse button press (`[[bindm]]`) in the active submap.
    #[must_use]
    pub fn match_mouse(
        &self,
        submap: &str,
        mods: ModifiersMask,
        button_code: u32,
        session_locked: bool,
    ) -> Option<BindAction> {
        if session_locked {
            return None;
        }
        for mb in &self.mousebinds {
            if mb.submap == submap && mb.mods == mods && mb.button.matches_code(button_code) {
                return Some(mb.action.clone());
            }
        }
        None
    }
}

fn normalize_submap(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        String::from("default")
    } else {
        String::from(trimmed)
    }
}

/// Built-in default non-repeating keybinds matching M1 + M2 (`02_WM_SPEC.md` §4.2).
#[must_use]
pub fn default_keybinds() -> Vec<KeybindConfigEntry> {
    let sup = || vec![String::from("SUPER")];
    let sup_shift = || vec![String::from("SUPER"), String::from("SHIFT")];

    let mut binds = vec![
        KeybindConfigEntry {
            mods: sup(),
            key: "l".into(),
            action: BindAction::Spawn(vec!["soopr-lock".into()]),
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: vec!["ALT".into()],
            key: "Tab".into(),
            action: BindAction::FocusNext,
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup(),
            key: String::from("Return"),
            action: BindAction::SpawnDefaultTerminal,
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup(),
            key: String::from("KP_Enter"),
            action: BindAction::SpawnDefaultTerminal,
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup(),
            key: String::from("q"),
            action: BindAction::CloseActive,
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup(),
            key: String::from("f"),
            action: BindAction::ToggleFullscreen,
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup_shift(),
            key: String::from("i"),
            action: BindAction::ToggleSticky,
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup_shift(),
            key: String::from("a"),
            action: BindAction::ToggleAlwaysOnTop,
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup_shift(),
            key: String::from("Space"),
            action: BindAction::ToggleFloating,
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup(),
            key: String::from("s"),
            action: BindAction::ToggleSpecial(String::from("scratch")),
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: vec!["SUPER".into(), "CTRL".into()],
            key: String::from("s"),
            action: BindAction::MoveToSpecial {
                name: String::from("scratch"),
                follow: false,
            },
            submap: default_submap_name(),
        },
    ];

    for (key, dir) in [
        ("h", Direction::Left),
        ("Left", Direction::Left),
        ("l", Direction::Right),
        ("Right", Direction::Right),
        ("k", Direction::Up),
        ("Up", Direction::Up),
        ("j", Direction::Down),
        ("Down", Direction::Down),
    ] {
        if matches!(key, "Left" | "Right" | "Up" | "Down") {
            binds.push(KeybindConfigEntry {
                mods: sup(),
                key: String::from(key),
                action: BindAction::Focus(dir),
                submap: default_submap_name(),
            });
        }
        binds.push(KeybindConfigEntry {
            mods: sup_shift(),
            key: String::from(key),
            action: BindAction::Swap(dir),
            submap: default_submap_name(),
        });
    }

    // Workspaces 1..=10 (`1`..=`9` -> 1..=9, `0` -> 10)
    for (key, idx) in [
        ("1", 1),
        ("2", 2),
        ("3", 3),
        ("4", 4),
        ("5", 5),
        ("6", 6),
        ("7", 7),
        ("8", 8),
        ("9", 9),
        ("0", 10),
    ] {
        binds.push(KeybindConfigEntry {
            mods: sup(),
            key: String::from(key),
            action: BindAction::Workspace(idx),
            submap: default_submap_name(),
        });
        binds.push(KeybindConfigEntry {
            mods: sup_shift(),
            key: String::from(key),
            action: BindAction::MoveToWorkspace {
                index: idx,
                follow: false,
            },
            submap: default_submap_name(),
        });
    }

    binds
}

/// Built-in default repeatable (`binde`) split/floating resize shortcuts.
#[must_use]
pub fn default_repeatable_binds() -> Vec<KeybindConfigEntry> {
    let sup_ctrl = || vec![String::from("SUPER"), String::from("CTRL")];
    let step = 40.0;

    vec![
        KeybindConfigEntry {
            mods: sup_ctrl(),
            key: String::from("h"),
            action: BindAction::Resize { dx: -step, dy: 0.0 },
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup_ctrl(),
            key: String::from("Left"),
            action: BindAction::Resize { dx: -step, dy: 0.0 },
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup_ctrl(),
            key: String::from("l"),
            action: BindAction::Resize { dx: step, dy: 0.0 },
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup_ctrl(),
            key: String::from("Right"),
            action: BindAction::Resize { dx: step, dy: 0.0 },
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup_ctrl(),
            key: String::from("k"),
            action: BindAction::Resize { dx: 0.0, dy: -step },
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup_ctrl(),
            key: String::from("Up"),
            action: BindAction::Resize { dx: 0.0, dy: -step },
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup_ctrl(),
            key: String::from("j"),
            action: BindAction::Resize { dx: 0.0, dy: step },
            submap: default_submap_name(),
        },
        KeybindConfigEntry {
            mods: sup_ctrl(),
            key: String::from("Down"),
            action: BindAction::Resize { dx: 0.0, dy: step },
            submap: default_submap_name(),
        },
    ]
}

/// Built-in default `[[bindl]]` lock-safe non-repeating media/mute shortcuts.
#[must_use]
pub fn default_locked_binds() -> Vec<KeybindConfigEntry> {
    let entry = |key: &str, argv: &[&str]| KeybindConfigEntry {
        mods: Vec::new(),
        key: String::from(key),
        action: BindAction::Spawn(argv.iter().map(|s| (*s).to_owned()).collect()),
        submap: default_submap_name(),
    };
    vec![
        entry(
            "XF86AudioMute",
            &["wpctl", "set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"],
        ),
        entry(
            "F10",
            &["wpctl", "set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"],
        ),
        entry(
            "XF86AudioMicMute",
            &["wpctl", "set-mute", "@DEFAULT_AUDIO_SOURCE@", "toggle"],
        ),
        entry("XF86AudioPlay", &["playerctl", "play-pause"]),
        entry("XF86AudioPause", &["playerctl", "play-pause"]),
        entry("XF86AudioNext", &["playerctl", "next"]),
        entry("XF86AudioPrev", &["playerctl", "previous"]),
    ]
}

/// Built-in default `[[bindel]]` repeatable + lock-safe volume and brightness shortcuts.
#[must_use]
pub fn default_repeatable_locked_binds() -> Vec<KeybindConfigEntry> {
    let entry = |key: &str, argv: &[&str]| KeybindConfigEntry {
        mods: Vec::new(),
        key: String::from(key),
        action: BindAction::Spawn(argv.iter().map(|s| (*s).to_owned()).collect()),
        submap: default_submap_name(),
    };
    vec![
        entry(
            "XF86AudioLowerVolume",
            &["wpctl", "set-volume", "@DEFAULT_AUDIO_SINK@", "5%-"],
        ),
        entry(
            "F11",
            &["wpctl", "set-volume", "@DEFAULT_AUDIO_SINK@", "5%-"],
        ),
        entry(
            "XF86AudioRaiseVolume",
            &[
                "wpctl",
                "set-volume",
                "-l",
                "1.0",
                "@DEFAULT_AUDIO_SINK@",
                "5%+",
            ],
        ),
        entry(
            "F12",
            &[
                "wpctl",
                "set-volume",
                "-l",
                "1.0",
                "@DEFAULT_AUDIO_SINK@",
                "5%+",
            ],
        ),
        entry("XF86MonBrightnessUp", &["brightnessctl", "set", "5%+"]),
        entry("XF86MonBrightnessDown", &["brightnessctl", "set", "5%-"]),
    ]
}

/// Built-in default `[[bindm]]` interactive pointer grabs (`Super+LeftClick` move, `Super+RightClick` resize).
#[must_use]
pub fn default_mouse_binds() -> Vec<MouseBindConfigEntry> {
    vec![
        MouseBindConfigEntry {
            mods: vec![String::from("SUPER")],
            button: String::from("left"),
            action: BindAction::MoveWindow,
            submap: default_submap_name(),
        },
        MouseBindConfigEntry {
            mods: vec![String::from("SUPER")],
            button: String::from("right"),
            action: BindAction::ResizeWindow,
            submap: default_submap_name(),
        },
    ]
}

#[cfg(test)]
mod shortcut_tests {
    use super::*;

    #[test]
    fn shipped_and_inherited_triggers_are_unique_in_each_context() -> Result<(), crate::ConfigError>
    {
        for source in [crate::DEFAULT_SOOPR_TOML, ""] {
            let map =
                crate::parse_and_validate_str(source, std::path::Path::new("soopr.toml"))?.keymap;
            let mut seen = std::collections::HashSet::new();
            for item in map.shortcuts() {
                assert!(
                    seen.insert((item.submap, item.chord.clone(), item.flags.on_release)),
                    "duplicate {} in {}",
                    item.chord,
                    item.submap
                );
            }
        }
        Ok(())
    }

    #[test]
    fn lock_and_focus_right_are_distinct_in_both_defaults() -> Result<(), crate::ConfigError> {
        for source in [crate::DEFAULT_SOOPR_TOML, ""] {
            let map =
                crate::parse_and_validate_str(source, std::path::Path::new("soopr.toml"))?.keymap;
            let lock = KeyLookupQuery {
                submap: "default",
                mods: ModifiersMask {
                    logo: true,
                    ..Default::default()
                },
                raw_keysym: Keysym::l.raw(),
                modified_keysym: Keysym::L.raw(),
                raw_keycode: 0,
                on_release: false,
                is_repeat: false,
                session_locked: false,
            };
            assert_eq!(
                map.match_key(lock),
                Some(Some(BindAction::Spawn(vec!["soopr-lock".into()])))
            );
            assert_eq!(
                map.match_key(KeyLookupQuery {
                    is_repeat: true,
                    ..lock
                }),
                Some(None)
            );
            assert_eq!(
                map.match_key(KeyLookupQuery {
                    session_locked: true,
                    ..lock
                }),
                None
            );
            assert_eq!(
                map.match_key(KeyLookupQuery {
                    on_release: true,
                    ..lock
                }),
                None
            );
            for (key, direction) in [
                (Keysym::Right, Direction::Right),
                (Keysym::Left, Direction::Left),
                (Keysym::Up, Direction::Up),
                (Keysym::Down, Direction::Down),
            ] {
                let focus = KeyLookupQuery {
                    raw_keysym: key.raw(),
                    modified_keysym: key.raw(),
                    ..lock
                };
                assert_eq!(
                    map.match_key(focus),
                    Some(Some(BindAction::Focus(direction)))
                );
            }
            for key in [Keysym::h, Keysym::j, Keysym::k, Keysym::l] {
                assert_eq!(
                    map.match_key(KeyLookupQuery {
                        mods: ModifiersMask {
                            alt: key == Keysym::l,
                            ..lock.mods
                        },
                        raw_keysym: key.raw(),
                        modified_keysym: key.raw(),
                        ..lock
                    }),
                    None
                );
            }
        }
        Ok(())
    }

    #[test]
    fn exposes_active_mapping_flags_and_implicit_escape() -> Result<(), crate::ConfigError> {
        let validated = crate::parse_and_validate_str(
            r#"
[theme]
wallpaper_colors = "live"
[[bindr]]
mods=["win","control"]
key="code:28"
action={spawn=["soopr-record","toggle"]}
submap="media"
"#,
            std::path::Path::new("soopr.toml"),
        )?;
        assert_eq!(
            validated.config.theme.wallpaper_colors,
            crate::WallpaperColors::Live
        );
        let items = validated.keymap.shortcuts();
        assert!(
            items.iter().any(|s| s.submap == "media"
                && s.chord == "Super+Ctrl+code:28"
                && s.flags.on_release)
        );
        assert!(
            items
                .iter()
                .any(|s| s.submap == "media" && s.chord == "Escape")
        );
        let shipped = crate::parse_and_validate_str(
            crate::DEFAULT_SOOPR_TOML,
            std::path::Path::new("soopr.toml"),
        )?;
        assert_eq!(
            shipped.config.theme.wallpaper_colors,
            crate::WallpaperColors::Static
        );
        assert!(shipped.keymap.shortcuts().iter().any(|s|s.chord=="Shift+Print" && matches!(s.action,ShortcutAction::Configured(BindAction::Spawn(argv)) if argv==&["soopr-record","toggle"])));
        Ok(())
    }
}
