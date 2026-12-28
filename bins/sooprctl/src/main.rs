#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod battery;
mod network;

use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use clap::{Args, Parser, Subcommand};
use soopr_ipc::{
    Action, DpmsAction, Event, IpcDirection, Reply, Request, Response, SOOPR_SOCKET_ENV,
    WorkspaceMode, WorkspaceModes, encode_ndjson_line,
};

#[derive(Debug, Parser)]
#[command(
    name = "sooprctl",
    version,
    about = "Ultra-fast NDJSON CLI controller for sooprwm"
)]
struct Cli {
    /// Emit machine-readable JSON output.
    #[arg(short = 'j', long = "json", global = true)]
    json: bool,

    /// Explicit path to `$SOOPR_SOCKET` (auto-detected from environment if omitted).
    #[arg(short = 's', long = "socket", global = true)]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum SysmonCommand {
    /// Read the last five minutes of samples, oldest first.
    History,
    /// Emit the latest sample as a Waybar logo tooltip.
    Waybar,
}

#[derive(Debug, Subcommand)]
enum PerfCommand {
    Status,
    Set {
        #[arg(value_parser = ["auto","power_saver","balanced","performance","ultra"])]
        profile: String,
        #[arg(long)]
        persist: bool,
    },
}

// Use the protocol spelling for both CLI values and NDJSON.
fn parse_value<T: serde::de::DeserializeOwned>(s: &str) -> Result<T, String> {
    serde_json::from_value(serde_json::Value::String(s.into())).map_err(|err| err.to_string())
}

#[derive(Debug, Subcommand)]
enum NightLightCommand {
    Status,
    Set {
        #[arg(value_parser = parse_value::<soopr_ipc::NightLightAction>, value_name = "on|off|toggle")]
        state: soopr_ipc::NightLightAction,
        #[arg(long, value_parser = clap::value_parser!(u16).range(2500..=6500))]
        temp: Option<u16>,
        #[arg(long)]
        persist: bool,
    },
}

#[derive(Debug, Subcommand)]
enum DockCommand {
    Status,
    SetMode {
        #[arg(value_parser = ["off", "intellihide", "always_visible"])]
        mode: String,
        #[arg(long)]
        persist: bool,
    },
    Pin {
        app_id: String,
        #[arg(long)]
        persist: bool,
    },
    Unpin {
        app_id: String,
        #[arg(long)]
        persist: bool,
    },
}

#[derive(Debug, Subcommand)]
enum OsdCommand {
    Show {
        #[arg(value_parser = parse_value::<soopr_ipc::OsdKind>, value_name = "volume|brightness|mode|caffeine|custom")]
        kind: soopr_ipc::OsdKind,
        #[arg(long)]
        value: String,
        #[arg(long)]
        label: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum CaffeineCommand {
    Status {
        #[arg(long, conflicts_with = "json")]
        waybar: bool,
    },
    Toggle,
}

#[derive(Debug, Subcommand)]
enum WindowCommand {
    List,
    ToggleSticky,
    ToggleAlwaysOnTop,
    Snap {
        #[arg(value_parser = parse_value::<soopr_ipc::SnapTarget>, value_name = "left|right|top|top-left|top-right|bottom-left|bottom-right|restore")]
        target: soopr_ipc::SnapTarget,
    },
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Read battery telemetry or stream icon changes from UPower to Waybar.
    Battery {
        #[arg(long, conflicts_with = "json")]
        waybar: bool,
    },
    /// Read NetworkManager connectivity or stream event-driven icon changes to Waybar.
    Network {
        #[arg(long, conflicts_with = "json")]
        waybar: bool,
    },
    /// Change dock visibility or pinned applications.
    #[command(subcommand)]
    Dock(DockCommand),
    /// Step the default sink by 5% or toggle mute. Five fresh ups at 100% unlock boost.
    Volume {
        #[arg(value_parser = parse_value::<soopr_ipc::VolumeAction>, value_name = "up|down|mute")]
        action: soopr_ipc::VolumeAction,
    },
    /// Show a transient native notification.
    #[command(subcommand)]
    Osd(OsdCommand),
    /// Inspect or toggle compositor idle inhibition.
    #[command(subcommand)]
    Caffeine(CaffeineCommand),
    /// Query system telemetry collected by sooprwm.
    #[command(subcommand)]
    Sysmon(SysmonCommand),
    /// Inspect or switch the compositor performance profile.
    #[command(subcommand)]
    Perf(PerfCommand),
    /// Inspect or adjust display color temperature.
    #[command(subcommand)]
    NightLight(NightLightCommand),
    /// List windows or act on the focused window.
    #[command(subcommand)]
    Window(WindowCommand),

    /// Query compositor version, commit, and pinned Smithay revision.
    Version,

    /// List connected monitors / outputs and their geometries.
    #[command(visible_alias = "outputs")]
    Monitors,

    /// List regular (`1..=10`) and special (`special:<name>`) workspaces.
    Workspaces,

    /// Query the global layout and per-workspace modes, overrides and tier counts.
    WorkspaceModes {
        /// Print a Waybar JSON module for the active workspace.
        #[arg(long)]
        waybar: bool,
    },

    /// List managed client windows across all workspaces.
    #[command(visible_alias = "windows")]
    Clients,

    /// List minimized windows, newest first.
    Minimized,

    /// Query the currently focused client window, if any.
    #[command(visible_alias = "active-window")]
    Activewindow,

    /// List mapped `wlr-layer-shell-v1` surfaces across outputs.
    Layers,
    /// Inspect compiled shortcuts, including implicit submap exits.
    Shortcuts {
        #[arg(long, conflicts_with = "configured")]
        defaults: bool,
        #[arg(long)]
        configured: bool,
    },

    /// Dispatch a compositor action (e.g., `focus left`, `workspace 3`, `toggle-special scratch`).
    Dispatch {
        /// Action name (`focus`, `swap`, `resize`, `workspace`, `toggle-special`, `spawn`, etc.).
        action: String,
        /// Action arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Reload `~/.config/soopr/soopr.toml` atomically.
    Reload,

    /// Update a configuration key via IPC (use --persist to save it).
    SetConfig(ConfigSetArgs),

    /// Inspect or mutate configuration keys via format-preserving `toml_edit`.
    Config {
        #[command(subcommand)]
        sub: ConfigSubcommand,
    },

    /// Subscribe to the live NDJSON `EventStream` (starts with handshake + 4 initial snapshots).
    Events,

    /// Synchronize the desktop theme via `sooprtheme`.
    Theme {
        #[command(subcommand)]
        sub: ThemeSubcommand,
    },

    /// Bootstrap portable default `~/.config/soopr/soopr.toml`, companion configs, and initial theme cache.
    Init(InitArgs),
}

#[derive(Debug, Args)]
struct InitArgs {
    /// Overwrite soopr.toml and included Waybar, SwayNC and GTK configs.
    #[arg(long = "force")]
    force: bool,

    /// Non-destructively update managed defaults (`soopr.toml`, Waybar, SwayNC, GTK, Hyprlock, Kitty, Fastfetch)
    /// while saving timestamped `.bak.<YYYYMMDD-HHMMSS>` backups and preserving `[swap]`, `[[output]]` and `include`.
    #[arg(long = "update-configs")]
    update_configs: bool,

    /// Only bootstrap `~/.config/soopr/soopr.toml` and skip companion configs.
    #[arg(long = "no-companions")]
    no_companions: bool,

    /// Initial theme preset to pre-render into `~/.cache/soopr/theme/`.
    #[arg(long = "theme", default_value = "dark")]
    theme: String,
}

#[derive(Debug, Subcommand)]
enum ConfigSubcommand {
    /// Set a dotted configuration key (e.g., `sooprctl config set general.gaps_in 12.0 --persist`).
    Set(ConfigSetArgs),
    /// Store Settings preferences in one write. Does not change kernel state.
    Swap {
        #[arg(value_parser = ["zram", "zswap"])]
        mode: String,
        zram_size_mb: u32,
        zswap_max_pool_percent: u32,
        swapfile_size_mb: u32,
    },
}

#[derive(Debug, Args)]
struct ConfigSetArgs {
    /// Dotted TOML key path (e.g., `general.gaps_in` or `decoration.blur.passes`).
    dotted_key: String,
    /// TOML literal value (e.g., `14.0`, `true`, `"live"`).
    #[arg(allow_negative_numbers = true)]
    toml_value: String,
    /// Persist the change atomically to `soopr.toml` preserving comments.
    #[arg(long = "persist")]
    persist: bool,
}

#[derive(Debug, Subcommand)]
enum ThemeSubcommand {
    /// Apply a theme preset (`dark`, `light`, `catppuccin-mocha`, `catppuccin-latte`).
    Set {
        preset: String,
        #[arg(long = "wallpaper")]
        wallpaper: Option<PathBuf>,
        #[arg(long = "mode", default_value = "auto")]
        mode: String,
    },
}

fn connect_ipc(explicit: Option<PathBuf>) -> Result<UnixStream, String> {
    if let Some(path) = explicit {
        return UnixStream::connect(&path).map_err(|err| {
            format!(
                "failed to connect to sooprwm IPC socket `{}`: {err}",
                path.display()
            )
        });
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let display = std::env::var("WAYLAND_DISPLAY").ok();
    let inherited = std::env::var_os(SOOPR_SOCKET_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    connect_session_socket(inherited.as_deref(), &runtime, display.as_deref()).map_err(|err| {
        format!(
            "could not connect to sooprwm via `{SOOPR_SOCKET_ENV}` or {}: {err}",
            runtime.display()
        )
    })
}

fn connect_session_socket(
    inherited: Option<&Path>,
    runtime: &Path,
    display: Option<&str>,
) -> io::Result<UnixStream> {
    // A bar surviving a compositor restart may retain the old PID in SOOPR_SOCKET.
    // Reuse the successful connection, without probing and then reconnecting.
    if let Some(path) = inherited {
        match UnixStream::connect(path) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            result => return result,
        }
    }
    let prefix = display
        .and_then(|name| Path::new(name).file_name())
        .map_or_else(
            || "soopr.".to_owned(),
            |name| format!("soopr.{}.", name.to_string_lossy()),
        );
    for entry in fs::read_dir(runtime)?.flatten() {
        let name = entry.file_name();
        if let Some(name) = name.to_str()
            && name.starts_with(&prefix)
            && name.ends_with(".sock")
            && let Ok(stream) = UnixStream::connect(entry.path())
        {
            return Ok(stream);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no active `{prefix}*.sock`"),
    ))
}

fn parse_direction(raw: &str) -> Result<IpcDirection, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "left" | "l" => Ok(IpcDirection::Left),
        "right" | "r" => Ok(IpcDirection::Right),
        "up" | "u" => Ok(IpcDirection::Up),
        "down" | "d" => Ok(IpcDirection::Down),
        other => Err(format!(
            "invalid direction `{other}` (expected `left`, `right`, `up`, or `down`)"
        )),
    }
}

fn parse_workspace_index(raw: &str) -> Result<u8, String> {
    let idx = raw
        .trim()
        .parse::<u8>()
        .map_err(|_| format!("invalid workspace number `{raw}` (expected 1..=10)"))?;
    if (1..=10).contains(&idx) {
        Ok(idx)
    } else {
        Err(format!(
            "workspace `{idx}` is out of range (expected 1..=10)"
        ))
    }
}

fn parse_dispatch_action(action: &str, args: &[String]) -> Result<Action, String> {
    let norm = action.trim().to_ascii_lowercase();
    match norm.as_str() {
        "focus" | "movefocus" => {
            let dir = args.first().ok_or_else(|| {
                String::from("`dispatch focus` requires a direction (`left|right|up|down`)")
            })?;
            Ok(Action::Focus(parse_direction(dir)?))
        }
        "focus-window" | "focus_window" | "focuswindow" => {
            let raw_id = args
                .first()
                .ok_or_else(|| String::from("`dispatch focus-window` requires `<window_id>`"))?;
            let id = raw_id
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("invalid window id `{raw_id}`"))?;
            Ok(Action::FocusWindow { id })
        }
        "swap" | "swapwindow" => {
            let dir = args.first().ok_or_else(|| {
                String::from("`dispatch swap` requires a direction (`left|right|up|down`)")
            })?;
            Ok(Action::Swap(parse_direction(dir)?))
        }
        "resize" | "resizeactive" => {
            let [dx_str, dy_str, ..] = args else {
                return Err(String::from("`dispatch resize` requires `<dx> <dy>`"));
            };
            let dx = dx_str
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("invalid resize dx `{dx_str}`"))?;
            let dy = dy_str
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("invalid resize dy `{dy_str}`"))?;
            if !dx.is_finite() || !dy.is_finite() {
                return Err(String::from("resize deltas must be finite numbers"));
            }
            Ok(Action::Resize { dx, dy })
        }
        "close-active" | "close_active" | "killactive" | "close" => Ok(Action::CloseActive),
        "close-window" | "close_window" | "closewindow" => {
            let raw_id = args
                .first()
                .ok_or_else(|| String::from("`dispatch close-window` requires `<window_id>`"))?;
            let id = raw_id
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("invalid window id `{raw_id}`"))?;
            Ok(Action::CloseWindow { id })
        }
        "minimize-focused" if args.is_empty() => Ok(Action::MinimizeFocused),
        "restore-minimized" | "close-minimized" => {
            let [target] = args else {
                return Err(format!("dispatch {action} requires exactly one target"));
            };
            if norm == "restore-minimized" && target == "latest" {
                return Ok(Action::RestoreMinimized { id: None });
            }
            let id = target
                .parse::<u64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or_else(|| format!("invalid minimized window id `{target}`"))?;
            if norm == "restore-minimized" {
                Ok(Action::RestoreMinimized { id: Some(id) })
            } else {
                Ok(Action::CloseMinimized { id })
            }
        }
        "toggle-floating" | "toggle_floating" | "togglefloating" => Ok(Action::ToggleFloating),
        "toggle-fullscreen" | "toggle_fullscreen" | "fullscreen" => Ok(Action::ToggleFullscreen),
        "toggle-workspace-mode" if args.is_empty() => Ok(Action::ToggleWorkspaceMode),
        "set-workspace-mode" => {
            let [target, value] = args else {
                return Err(
                    "expected set-workspace-mode <id|active> <default|tiling|floating>".into(),
                );
            };
            let id = if target == "active" {
                None
            } else {
                Some(
                    target
                        .parse::<u64>()
                        .ok()
                        .filter(|id| *id > 0)
                        .ok_or_else(|| format!("invalid workspace id `{target}`"))?,
                )
            };
            let mode = match value.as_str() {
                "default" => None,
                "tiling" => Some(WorkspaceMode::Tiling),
                "floating" => Some(WorkspaceMode::Floating),
                _ => return Err("expected default, tiling or floating".into()),
            };
            Ok(Action::SetWorkspaceMode { id, mode })
        }
        "workspace" => {
            let raw = args
                .first()
                .ok_or_else(|| String::from("`dispatch workspace` requires `<1..10>`"))?;
            Ok(Action::Workspace {
                index: parse_workspace_index(raw)?,
            })
        }
        "move-to-workspace" | "move_to_workspace" | "movetoworkspace" => {
            let raw = args
                .first()
                .ok_or_else(|| String::from("`dispatch move-to-workspace` requires `<1..10>`"))?;
            Ok(Action::MoveToWorkspace {
                index: parse_workspace_index(raw)?,
                follow: true,
            })
        }
        "move-to-workspace-silent" | "move_to_workspace_silent" | "movetoworkspacesilent" => {
            let raw = args.first().ok_or_else(|| {
                String::from("`dispatch move-to-workspace-silent` requires `<1..10>`")
            })?;
            Ok(Action::MoveToWorkspace {
                index: parse_workspace_index(raw)?,
                follow: false,
            })
        }
        "toggle-special" | "toggle_special" | "togglespecialworkspace" => {
            let name = args
                .first()
                .cloned()
                .unwrap_or_else(|| String::from("scratch"));
            Ok(Action::ToggleSpecial { name })
        }
        "move-to-special" | "move_to_special" | "movetospecial" => {
            let name = args
                .first()
                .cloned()
                .unwrap_or_else(|| String::from("scratch"));
            Ok(Action::MoveToSpecial { name, follow: true })
        }
        "move-to-special-silent" | "move_to_special_silent" | "movetospecialsilent" => {
            let name = args
                .first()
                .cloned()
                .unwrap_or_else(|| String::from("scratch"));
            Ok(Action::MoveToSpecial {
                name,
                follow: false,
            })
        }
        "spawn" | "exec" => {
            if args.is_empty() {
                return Err(String::from(
                    "`dispatch spawn` requires `<program> [args...]`",
                ));
            }
            Ok(Action::Spawn {
                command: args.to_vec(),
            })
        }
        "submap" => {
            let name = args
                .first()
                .cloned()
                .unwrap_or_else(|| String::from("default"));
            Ok(Action::Submap { name })
        }
        "dpms" => {
            let raw = args
                .first()
                .map_or("toggle", String::as_str)
                .trim()
                .to_ascii_lowercase();
            let state = match raw.as_str() {
                "on" | "1" | "true" => DpmsAction::On,
                "off" | "0" | "false" => DpmsAction::Off,
                "toggle" => DpmsAction::Toggle,
                other => {
                    return Err(format!(
                        "invalid dpms state `{other}` (expected `on`, `off`, or `toggle`)"
                    ));
                }
            };
            Ok(Action::Dpms { state })
        }
        "exit" | "quit" => Ok(Action::Exit),
        other => Err(format!("unknown dispatch action `{other}`")),
    }
}

fn resolve_sooprtheme_socket() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("SOOPRTHEME_SOCKET")
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    let runtime_dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    if let Some(wl) = std::env::var_os("WAYLAND_DISPLAY")
        && !wl.is_empty()
    {
        let candidate = runtime_dir.join(format!("sooprtheme.{}.sock", wl.to_string_lossy()));
        if candidate.exists() {
            return Some(candidate);
        }
    }
    let fallback = runtime_dir.join("sooprtheme.sock");
    if fallback.exists() {
        return Some(fallback);
    }
    None
}

fn try_forward_to_sooprtheme_daemon(
    preset: &str,
    wallpaper: Option<&Path>,
    mode: &str,
) -> Option<Result<(), String>> {
    let sock = resolve_sooprtheme_socket()?;
    let mut stream = UnixStream::connect(&sock).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(45)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let normalized_mode = match mode.trim().to_ascii_lowercase().as_str() {
        "auto" => "auto",
        "dark" => "dark",
        "light" => "light",
        other => {
            return Some(Err(format!(
                "invalid polarity mode `{other}` (expected auto, dark, or light)"
            )));
        }
    };

    let payload = serde_json::json!({
        "cmd": "set",
        "args": {
            "preset": preset,
            "wallpaper": wallpaper,
            "mode": normalized_mode,
            "sync": true,
        }
    });
    let mut wire = serde_json::to_vec(&payload).ok()?;
    wire.push(b'\n');
    if stream.write_all(&wire).is_err() || stream.flush().is_err() {
        return Some(Err(String::from(
            "sooprtheme daemon connection interrupted",
        )));
    }

    let mut reader = io::BufReader::new(stream);
    let mut line = String::new();
    if io::BufRead::read_line(&mut reader, &mut line).is_err() || line.is_empty() {
        return Some(Err(String::from(
            "sooprtheme daemon connection interrupted",
        )));
    }
    let parsed: Result<serde_json::Value, String> = match serde_json::from_str(&line) {
        Ok(val) => val,
        Err(err) => return Some(Err(format!("invalid reply from sooprtheme daemon: {err}"))),
    };
    Some(parsed.map(|_| ()))
}

fn invoke_sooprtheme_cli_fallback(
    preset: &str,
    wallpaper: Option<&Path>,
    mode: &str,
    explicit_compositor_socket: Option<&Path>,
    as_json: bool,
) -> Result<(), String> {
    let sibling_bin = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("sooprtheme")))
        .filter(|p| p.is_file());
    let program = sibling_bin.unwrap_or_else(|| PathBuf::from("sooprtheme"));

    let mut cmd = std::process::Command::new(&program);
    if as_json {
        cmd.arg("--json");
    }
    cmd.args(["set", preset, "--mode", mode]);
    if let Some(wall) = wallpaper {
        cmd.arg("--wallpaper").arg(wall);
    }
    if let Some(comp_sock) = explicit_compositor_socket {
        cmd.arg("--compositor-socket").arg(comp_sock);
    }

    let status = cmd.status().map_err(|err| {
        format!(
            "failed to invoke `{}` for theme extraction/sync: {err}",
            program.display()
        )
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{}` exited with {status}", program.display()))
    }
}

fn send_one_shot(mut stream: UnixStream, req: &Request) -> Result<Response, String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let encoded =
        encode_ndjson_line(req).map_err(|err| format!("failed to encode request JSON: {err}"))?;
    stream
        .write_all(&encoded)
        .map_err(|err| format!("failed to write request to IPC socket: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("failed to flush IPC socket: {err}"))?;

    let mut reader = BufReader::new(stream);
    let mut reply_line = String::new();
    let n = reader
        .read_line(&mut reply_line)
        .map_err(|err| format!("failed to read IPC reply: {err}"))?;
    if n == 0 {
        return Err(String::from(
            "compositor closed IPC connection before replying",
        ));
    }

    let reply: Reply = serde_json::from_str(&reply_line)
        .map_err(|err| format!("invalid IPC reply JSON `{}`: {err}", reply_line.trim()))?;
    reply
}

fn stream_events(mut stream: UnixStream) -> Result<(), String> {
    let encoded = encode_ndjson_line(&Request::EventStream)
        .map_err(|err| format!("failed to encode EventStream request: {err}"))?;
    stream
        .write_all(&encoded)
        .map_err(|err| format!("failed to request EventStream: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("failed to flush EventStream request: {err}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();

    // Line 1: Handshake `Reply::Ok(Response::Handled)` (`02_WM_SPEC.md` §5.3).
    let n = reader
        .read_line(&mut line)
        .map_err(|err| format!("failed to read EventStream handshake: {err}"))?;
    if n == 0 {
        return Err(String::from(
            "compositor closed EventStream before handshake",
        ));
    }
    let handshake: Reply = serde_json::from_str(&line)
        .map_err(|err| format!("invalid EventStream handshake `{}`: {err}", line.trim()))?;
    let _ = handshake?;

    let mut stdout = io::stdout().lock();
    if let Err(err) = write_line_handling_broken_pipe(&mut stdout, line.trim_end()) {
        return err;
    }

    loop {
        line.clear();
        let read_bytes = reader
            .read_line(&mut line)
            .map_err(|err| format!("error reading EventStream: {err}"))?;
        if read_bytes == 0 {
            break;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        // Validate event frame is well-formed `Event` NDJSON before emitting.
        let _validated: Event = serde_json::from_str(trimmed)
            .map_err(|err| format!("malformed Event JSON `{trimmed}`: {err}"))?;
        if let Err(err) = write_line_handling_broken_pipe(&mut stdout, trimmed) {
            return err;
        }
    }

    Ok(())
}

/// Writes a single line and flushes immediately; treats downstream `BrokenPipe` (e.g., `| head -n 5`)
/// as a clean `Ok(())` termination rather than an error.
fn write_line_handling_broken_pipe(
    stdout: &mut impl Write,
    line: &str,
) -> Result<(), Result<(), String>> {
    match writeln!(stdout, "{line}").and_then(|()| stdout.flush()) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Err(Ok(())),
        Err(err) => Err(Err(format!("failed writing to stdout: {err}"))),
    }
}

fn waybar_telemetry(sample: Option<&soopr_ipc::SysmonSample>) -> serde_json::Value {
    let tooltip = sample.map_or_else(
        || "System Monitor".to_owned(),
        |s| {
            let freq = s.cpu_freq_mhz.map_or_else(
                || "—".to_owned(),
                |mhz| format!("{:.2} GHz", f64::from(mhz) / 1000.),
            );
            let temp = s
                .cpu_temp_c
                .map_or_else(|| "—".to_owned(), |c| format!("{c:.0} °C"));
            let gib = |bytes: u64| bytes as f64 / 1_073_741_824.;
            let total = s
                .ram_used_bytes
                .saturating_add(s.ram_cached_bytes)
                .saturating_add(s.ram_free_bytes);
            format!(
                "CPU   {freq} · {}%\nTemp  {temp}\nRAM   {:.1} / {:.1} GiB",
                s.cpu_percent,
                gib(s.ram_used_bytes),
                gib(total)
            )
        },
    );
    serde_json::json!({"text": "\u{200b}", "tooltip": tooltip})
}

fn waybar_workspace_mode(snapshot: &WorkspaceModes) -> serde_json::Value {
    let Some(ws) = snapshot.workspaces.iter().find(|ws| ws.active) else {
        return serde_json::json!({"text": ""});
    };
    let tooltip = match ws.effective_mode {
        WorkspaceMode::Tiling => "Go to Floating",
        WorkspaceMode::Floating => "Go to Tiling",
    };
    // An invisible nonempty label keeps Waybar's background image visible.
    serde_json::json!({"text": "\u{200b}", "class": ws.effective_mode, "tooltip": tooltip})
}

fn print_response(resp: &Response, as_json: bool) -> Result<(), String> {
    let mut out = io::stdout().lock();

    if as_json {
        let json_str = match resp {
            Response::Handled => serde_json::to_string(&serde_json::json!({ "ok": true })),
            Response::Version {
                version,
                commit,
                smithay_rev,
            } => serde_json::to_string(&serde_json::json!({
                "version": version,
                "commit": commit,
                "smithay_rev": smithay_rev,
            })),
            Response::Outputs(items) => serde_json::to_string(items),
            Response::Workspaces(items) => serde_json::to_string(items),
            Response::WorkspaceModes(snapshot) => serde_json::to_string(snapshot),
            Response::DockStatus { active } => {
                serde_json::to_string(&serde_json::json!({"active": active}))
            }
            Response::CaffeineStatus { enabled } => {
                serde_json::to_string(&serde_json::json!({"enabled": enabled}))
            }
            Response::SysmonHistory(samples) => serde_json::to_string(samples),
            Response::PerfStatus(status) => serde_json::to_string(status),
            Response::NightLightStatus(status) => serde_json::to_string(status),
            Response::Windows(items) => serde_json::to_string(items),
            Response::Minimized(items) => serde_json::to_string(items),
            Response::ActiveWindow(item) => serde_json::to_string(item),
            Response::Shortcuts(items) => serde_json::to_string(items),
            Response::Layers(items) => serde_json::to_string(items),
        }
        .map_err(|err| format!("failed to serialize JSON output: {err}"))?;

        if let Err(res) = write_line_handling_broken_pipe(&mut out, &json_str) {
            return res;
        }
        return Ok(());
    }

    let write_res: io::Result<()> = (|| match resp {
        Response::Handled => writeln!(out, "ok"),
        Response::Minimized(items) => {
            for item in items {
                writeln!(
                    out,
                    "{} [{}] {} — {}",
                    item.id, item.tier, item.app_id, item.title
                )?;
            }
            Ok(())
        }
        Response::Version {
            version,
            commit,
            smithay_rev,
        } => writeln!(
            out,
            "sooprwm {version} (commit: {commit}, smithay: {smithay_rev})"
        ),
        Response::Outputs(outputs) => {
            for o in outputs {
                writeln!(
                    out,
                    "Output {} ({} {}): {}x{}@{:.2}Hz scale={:.2} logical=({:.0},{:.0} {:.0}x{:.0}) ws={} focused={} dpms={}",
                    o.name,
                    o.make,
                    o.model,
                    o.physical_width_px,
                    o.physical_height_px,
                    f64::from(o.refresh_mhz) / 1000.0,
                    o.scale,
                    o.logical_rect.x,
                    o.logical_rect.y,
                    o.logical_rect.width,
                    o.logical_rect.height,
                    o.active_workspace_name.as_deref().unwrap_or("-"),
                    o.focused,
                    if o.dpms_on { "on" } else { "off" }
                )?;
            }
            Ok(())
        }
        Response::WorkspaceModes(snapshot) => {
            writeln!(out, "Default mode: {:?}", snapshot.default_mode)?;
            for ws in &snapshot.workspaces {
                writeln!(
                    out,
                    "{} Workspace {} (id={}) {:?}{} · {} windows, {} popups",
                    if ws.active { "*" } else { " " },
                    ws.name,
                    ws.id,
                    ws.effective_mode,
                    if ws.mode_override.is_none() {
                        " (default)"
                    } else {
                        ""
                    },
                    ws.workspace_windows,
                    ws.popup_windows
                )?;
            }
            Ok(())
        }
        Response::Workspaces(workspaces) => {
            for ws in workspaces {
                writeln!(
                    out,
                    "Workspace {} (id={}): output={} windows={} active={} focused={} urgent={}",
                    ws.name,
                    ws.id,
                    ws.output.as_deref().unwrap_or("detached"),
                    ws.window_count,
                    ws.is_active,
                    ws.is_focused,
                    ws.is_urgent
                )?;
            }
            Ok(())
        }
        Response::DockStatus { active } => {
            writeln!(out, "Dock {}", if *active { "active" } else { "off" })
        }
        Response::CaffeineStatus { enabled } => {
            writeln!(out, "Caffeine {}", if *enabled { "on" } else { "off" })
        }
        Response::SysmonHistory(samples) => {
            writeln!(
                out,
                "Unix ms\tCPU %\tRAM used (B)\tDisk R/W (B/s)\tNet RX/TX (B/s)"
            )?;
            for s in samples {
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}/{}\t{}/{}",
                    s.timestamp_ms,
                    s.cpu_percent,
                    s.ram_used_bytes,
                    s.disk_read_bytes_per_sec,
                    s.disk_write_bytes_per_sec,
                    s.net_rx_bytes_per_sec,
                    s.net_tx_bytes_per_sec
                )?;
            }
            Ok(())
        }
        Response::PerfStatus(s) => writeln!(
            out,
            "Profile {} (effective {}, detected {})\nCPU {}\nGPU {}\nBlur {} passes at 1/{} resolution",
            s.profile,
            s.effective_profile,
            s.detected_tier,
            s.cpu_model,
            s.gpu_renderer,
            s.blur_passes,
            s.blur_scale
        ),
        Response::NightLightStatus(s) => writeln!(
            out,
            "Night light {} ({} K)",
            if s.enabled { "on" } else { "off" },
            s.temperature_k
        ),
        Response::Windows(windows) => {
            for w in windows {
                writeln!(
                    out,
                    "Window {} [{}]: \"{}\" mode={:?} ws={} rect=({:.0},{:.0} {:.0}x{:.0}) focused={} urgent={} floating={} minimized={} sticky={} always_on_top={}",
                    w.id,
                    w.app_id,
                    w.title,
                    w.mode,
                    w.workspace_name.as_deref().unwrap_or("-"),
                    w.rect.x,
                    w.rect.y,
                    w.rect.width,
                    w.rect.height,
                    w.is_focused,
                    w.is_urgent,
                    w.floating,
                    w.minimized,
                    w.sticky,
                    w.always_on_top
                )?;
            }
            Ok(())
        }
        Response::ActiveWindow(maybe_win) => match maybe_win {
            Some(w) => writeln!(
                out,
                "ActiveWindow {} [{}]: \"{}\" mode={:?} ws={} rect=({:.0},{:.0} {:.0}x{:.0})",
                w.id,
                w.app_id,
                w.title,
                w.mode,
                w.workspace_name.as_deref().unwrap_or("-"),
                w.rect.x,
                w.rect.y,
                w.rect.width,
                w.rect.height
            ),
            None => writeln!(out, "none"),
        },
        Response::Shortcuts(items) => writeln!(out, "{items:#}"),
        Response::Layers(layers) => {
            for l in layers {
                writeln!(
                    out,
                    "Layer {:?} on {}: namespace=\"{}\" interactivity={:?} exclusive_zone={} rect=({:.0},{:.0} {:.0}x{:.0}) focused={}",
                    l.layer,
                    l.output,
                    l.namespace,
                    l.keyboard_interactivity,
                    l.exclusive_zone,
                    l.rect.x,
                    l.rect.y,
                    l.rect.width,
                    l.rect.height,
                    l.is_focused
                )?;
            }
            Ok(())
        }
    })();

    match write_res {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(format!("failed writing output: {err}")),
    }
}

fn run_init(args: &InitArgs, as_json: bool) -> Result<(), String> {
    let opts = soopr_config::BootstrapOptions {
        force_soopr_toml: args.force,
        update_configs: args.update_configs,
        include_companions: !args.no_companions,
    };
    let cfg_root = soopr_config::default_xdg_config_root();
    let mut report =
        soopr_config::bootstrap_user_config_dir(&cfg_root, opts).map_err(|e| e.to_string())?;
    report.theme_cache_rendered =
        soopr_config::ensure_initial_theme_cache_rendered(&args.theme, true);

    if as_json {
        let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        println!("{json}");
    } else {
        println!(
            "Bootstrapped soopr configuration in `{}` (updated={}, backed_up={}, preserved_existing={}, theme_cache_rendered={})",
            cfg_root.display(),
            report.created_files.len(),
            report.backed_up_files.len(),
            report.skipped_existing.len(),
            report.theme_cache_rendered,
        );
        for warning in &report.warnings {
            eprintln!("Warning: {warning}");
        }
        for bak in &report.backed_up_files {
            println!("  ~ backup {}", bak.display());
        }
        for created in &report.created_files {
            println!("  + {}", created.display());
        }
    }
    Ok(())
}

#[cfg(test)]
const WAYBAR_DEFAULT: &str = include_str!("../../../defaults/waybar/config.jsonc");

type WaybarTokens<'a> = Vec<(usize, &'a str)>;

/// Keep original byte offsets for surgical edits. Comments, quoted delimiters and
/// trailing commas never enter the JSON passed to serde_json for validation.
fn waybar_tokens(source: &str) -> Result<(serde_json::Value, WaybarTokens<'_>), String> {
    let mut rest = source.trim_start();
    let mut tokens = Vec::new();
    while !rest.is_empty() {
        if rest.starts_with("//") {
            rest = rest
                .split_once('\n')
                .map_or("", |(_, tail)| tail.trim_start());
            continue;
        }
        if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment
                .split_once("*/")
                .ok_or("Unclosed Waybar comment")?
                .1
                .trim_start();
            continue;
        }
        let len = if rest.starts_with('"') {
            let mut strings = serde_json::Deserializer::from_str(rest).into_iter::<String>();
            strings
                .next()
                .ok_or("Missing Waybar string")?
                .map_err(|e| e.to_string())?;
            strings.byte_offset()
        } else {
            rest.find(|ch: char| ch.is_whitespace() || "{}[],:/\"".contains(ch))
                .unwrap_or(rest.len())
                .max(1)
        };
        let (token, tail) = rest.split_at_checked(len).ok_or("Invalid Waybar token")?;
        if matches!(token, "}" | "]") && matches!(tokens.last(), Some((_, ","))) {
            tokens.pop();
        }
        tokens.push((source.len() - rest.len(), token));
        rest = tail.trim_start();
    }
    let json = tokens
        .iter()
        .map(|(_, token)| *token)
        .collect::<Vec<_>>()
        .join(" ");
    Ok((
        serde_json::from_str(&json).map_err(|e| format!("Invalid Waybar JSONC: {e}"))?,
        tokens,
    ))
}

fn update_waybar_clock(source: &str, use_24h: bool, seconds: bool) -> Result<String, String> {
    let (bar, tokens) = waybar_tokens(source)?;
    if let Some(old) = bar
        .pointer("/custom~1clock/exec")
        .and_then(serde_json::Value::as_str)
        && matches!(
            old,
            "exec soopr-clock --waybar 12"
                | "exec soopr-clock --waybar 24"
                | "exec soopr-clock --waybar 12 --seconds"
                | "exec soopr-clock --waybar 24 --seconds"
        )
    {
        let mode = if use_24h { "24" } else { "12" };
        let flag = if seconds { " --seconds" } else { "" };
        let command = format!("exec soopr-clock --waybar {mode}{flag}");
        let needle = format!(r#""{old}""#);
        if let Some(&(offset, token)) = tokens.iter().find(|(_, token)| *token == needle) {
            let mut updated = source.to_owned();
            updated.replace_range(offset..offset + token.len(), &format!(r#""{command}""#));
            if waybar_tokens(&updated)?
                .0
                .pointer("/custom~1clock/exec")
                .and_then(serde_json::Value::as_str)
                == Some(command.as_str())
            {
                return Ok(updated);
            }
        }
        return Err("Unable to safely edit managed clock".into());
    }
    let format = match (use_24h, seconds) {
        (false, false) => r#""{:%a %I:%M %p}""#,
        (false, true) => r#""{:%a %I:%M:%S %p}""#,
        (true, false) => r#""{:%a %H:%M}""#,
        (true, true) => r#""{:%a %H:%M:%S}""#,
    };
    let tooltip = if use_24h {
        r#""{:%A, %d %B %Y\n%H:%M:%S}""#
    } else {
        r#""{:%A, %d %B %Y\n%I:%M:%S %p}""#
    };
    let fields = [
        ("format", format),
        ("interval", "1"),
        ("tooltip", "true"),
        ("tooltip-format", tooltip),
        ("on-click", r#""soopr-clock""#),
    ];
    let legacy = bar.get("clock").is_none()
        && bar.get("custom/clock")
            == Some(&serde_json::json!({
                "exec": "LC_TIME=C date '+%^a %I:%M %p'", "interval": 10, "tooltip": false
            }));
    let module = if legacy { "custom/clock" } else { "clock" };
    let clock = bar
        .get(module)
        .and_then(serde_json::Value::as_object)
        .ok_or("Waybar has no native clock module")?;

    // Track only top-level module names and immediate properties of the clock.
    // Replace obsolete Soopr calendar blocks as a unit, preserving unrelated actions.
    let migrate = legacy || clock.contains_key("calendar");
    let mut depth = 0_usize;
    let mut section = "";
    let mut edits = Vec::new();
    let mut updated = source.to_owned();
    for (i, &(offset, token)) in tokens.iter().enumerate() {
        let tail = tokens.get(i..).unwrap_or_default();
        if depth == 1
            && let [(_, key), (_, ":"), ..] = tail
        {
            section = key.trim_matches('"');
        }
        if legacy
            && token == r#""custom/clock""#
            && ((depth == 1 && section == module)
                || (depth == 2 && section.starts_with("modules-")))
        {
            edits.push((offset..offset + token.len(), String::from(r#""clock""#)));
        }
        if section == module {
            if depth == 1 && token == "{" {
                if migrate {
                    let mut native = clock.clone();
                    native.remove("calendar");
                    if legacy {
                        native.remove("exec");
                    }
                    if let Some(actions) = native
                        .get_mut("actions")
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        actions.retain(|_, value| {
                            !matches!(value.as_str(), Some("shift_up" | "shift_down" | "mode"))
                        });
                        if actions.is_empty() {
                            native.remove("actions");
                        }
                    }
                    for (key, value) in fields {
                        native.insert(
                            key.to_owned(),
                            serde_json::from_str(value).map_err(|e| e.to_string())?,
                        );
                    }
                    let mut nesting = 0_usize;
                    let end = tail
                        .iter()
                        .find_map(|&(pos, part)| {
                            match part {
                                "{" => nesting += 1,
                                "}" => nesting = nesting.saturating_sub(1),
                                _ => {}
                            }
                            (nesting == 0).then_some(pos + part.len())
                        })
                        .ok_or("Unclosed clock module")?;
                    edits.push((offset..end, serde_json::Value::Object(native).to_string()));
                } else {
                    let missing = fields
                        .iter()
                        .filter(|(key, _)| !clock.contains_key(*key))
                        .map(|(key, value)| format!(r#""{key}": {value}"#))
                        .collect::<Vec<_>>();
                    if !missing.is_empty() {
                        let comma = if clock.is_empty() { "" } else { ", " };
                        edits.push((
                            offset + 1..offset + 1,
                            format!("{}{comma}", missing.join(", ")),
                        ));
                    }
                }
            }
            if !migrate
                && depth == 2
                && let [(_, key), (_, ":"), (start, old), ..] = tail
                && let Some((_, value)) = fields
                    .iter()
                    .find(|(name, _)| *name == key.trim_matches('"'))
            {
                edits.push((*start..start + old.len(), (*value).to_owned()));
            }
        }
        match token {
            "{" | "[" => depth += 1,
            "}" | "]" => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    for (range, value) in edits.into_iter().rev() {
        updated.replace_range(range, &value);
    }
    let (result, _) = waybar_tokens(&updated)?;
    if result
        .pointer("/clock/format")
        .map(ToString::to_string)
        .as_deref()
        != Some(format)
        || result
            .pointer("/clock/interval")
            .map(ToString::to_string)
            .as_deref()
            != Some("1")
    {
        return Err("Unable to safely update Waybar clock".into());
    }
    Ok(updated)
}

fn sync_waybar_clock() -> Result<(), String> {
    let root = soopr_config::default_xdg_config_root();
    let path = root.join("waybar/config.jsonc");
    if !path.exists() {
        return Ok(());
    }
    let config = soopr_config::load_and_validate_config(&root.join("soopr/soopr.toml"))
        .map_err(|e| e.to_string())?;
    // Match soopr-settings: a clock edit must never widen the vertical rail.
    let left = config.config.appearance.bar_position == soopr_config::BarPosition::Left;
    let path = if left {
        path.with_file_name("soopr-top.jsonc")
    } else {
        path
    };
    let clock = config.config.clock;
    let write = || -> io::Result<()> {
        let path = path.canonicalize()?;
        let original = fs::read_to_string(&path)?;
        let updated = update_waybar_clock(&original, clock.use_24h, clock.show_seconds)
            .map_err(io::Error::other)?;
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        let mut file = fs::File::create_new(&tmp)?;
        let result = (|| {
            file.set_permissions(fs::metadata(&path)?.permissions())?;
            file.write_all(updated.as_bytes())?;
            file.sync_data()?;
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    };
    write().map_err(|e| format!("Clock saved, Waybar update failed: {e}"))?;
    if left {
        return Ok(());
    }
    let uid = fs::metadata("/proc/self").map_err(|e| e.to_string())?;
    let status = std::process::Command::new("pkill")
        .args([
            "-USR2",
            "-u",
            &std::os::unix::fs::MetadataExt::uid(&uid).to_string(),
            "-x",
            "waybar",
        ])
        .status()
        .map_err(|e| e.to_string())?;
    if !matches!(status.code(), Some(0 | 1)) {
        return Err("Waybar reload failed".into());
    }
    Ok(())
}

fn run(cli: Cli) -> Result<(), String> {
    if let Commands::Battery { waybar } = cli.command {
        return battery::run(waybar).map_err(|err| err.to_string());
    }
    if let Commands::Network { waybar } = cli.command {
        return network::run(waybar).map_err(|err| err.to_string());
    }
    if let Commands::Config {
        sub:
            ConfigSubcommand::Swap {
                mode,
                zram_size_mb,
                zswap_max_pool_percent,
                swapfile_size_mb,
            },
    } = &cli.command
    {
        return soopr_config::edit::persist_dotted_keys_atomic(
            &soopr_config::default_config_path(),
            &[
                ("swap.mode", &format!("{mode:?}")),
                ("swap.zram_size_mb", &zram_size_mb.to_string()),
                (
                    "swap.zswap_max_pool_percent",
                    &zswap_max_pool_percent.to_string(),
                ),
                ("swap.swapfile_size_mb", &swapfile_size_mb.to_string()),
            ],
        )
        .map(|_| ())
        .map_err(|e| e.to_string());
    }
    if let Commands::Init(ref init_args) = cli.command {
        return run_init(init_args, cli.json);
    }

    if let Commands::Theme {
        sub:
            ThemeSubcommand::Set {
                preset,
                wallpaper,
                mode,
            },
    } = &cli.command
    {
        if cli.socket.is_none()
            && let Some(daemon_outcome) =
                try_forward_to_sooprtheme_daemon(preset, wallpaper.as_deref(), mode)
        {
            daemon_outcome?;
            return print_response(&Response::Handled, cli.json);
        }

        // Without a daemon, still render CSS, persist state and update all clients.
        return invoke_sooprtheme_cli_fallback(
            preset,
            wallpaper.as_deref(),
            mode,
            cli.socket.as_deref(),
            cli.json,
        );
    }

    if let Commands::Shortcuts {
        defaults,
        configured,
    } = &cli.command
        && (*defaults || *configured)
    {
        let path = soopr_config::default_config_path();
        let config = if *defaults {
            soopr_config::parse_and_validate_str(soopr_config::DEFAULT_SOOPR_TOML, &path)
        } else {
            soopr_config::load_and_validate_config(&path)
        }
        .map_err(|e| e.to_string())?;
        let items = serde_json::to_value(config.keymap.shortcuts()).map_err(|e| e.to_string())?;
        return print_response(&Response::Shortcuts(items), cli.json);
    }
    let stream = connect_ipc(cli.socket)?;

    if matches!(cli.command, Commands::Events) {
        return stream_events(stream);
    }

    let waybar = matches!(
        cli.command,
        Commands::WorkspaceModes { waybar: true }
            | Commands::Caffeine(CaffeineCommand::Status { waybar: true })
            | Commands::Sysmon(SysmonCommand::Waybar)
    );
    let request = match cli.command {
        Commands::Dock(DockCommand::Status) => Request::DockStatus,
        Commands::Dock(DockCommand::SetMode { mode, persist }) => {
            Request::DockSetMode { mode, persist }
        }
        Commands::Dock(DockCommand::Pin { app_id, persist }) => {
            Request::DockPin { app_id, persist }
        }
        Commands::Dock(DockCommand::Unpin { app_id, persist }) => {
            Request::DockUnpin { app_id, persist }
        }
        Commands::Volume { action } => Request::Volume(action),
        Commands::Osd(OsdCommand::Show { kind, value, label }) => {
            kind.validate(&value, label.as_deref())?;
            Request::OsdShow { kind, value, label }
        }
        Commands::Caffeine(CaffeineCommand::Status { .. }) => Request::CaffeineStatus,
        Commands::Caffeine(CaffeineCommand::Toggle) => Request::CaffeineToggle,
        Commands::Sysmon(SysmonCommand::History) => Request::SysmonHistory,
        Commands::Sysmon(SysmonCommand::Waybar) => Request::SysmonLatest,
        Commands::Perf(PerfCommand::Status) => Request::PerfStatus,
        Commands::Perf(PerfCommand::Set { profile, persist }) => {
            Request::PerfSet { profile, persist }
        }
        Commands::NightLight(NightLightCommand::Status) => Request::NightLightStatus,
        Commands::NightLight(NightLightCommand::Set {
            state,
            temp,
            persist,
        }) => Request::NightLightSet {
            state,
            temperature_k: temp,
            persist,
        },
        Commands::Window(WindowCommand::List) => Request::Windows,
        Commands::Window(WindowCommand::ToggleSticky) => Request::Dispatch(Action::ToggleSticky),
        Commands::Window(WindowCommand::ToggleAlwaysOnTop) => {
            Request::Dispatch(Action::ToggleAlwaysOnTop)
        }
        Commands::Window(WindowCommand::Snap { target }) => Request::Dispatch(Action::Snap(target)),
        Commands::Version => Request::Version,
        Commands::Monitors => Request::Outputs,
        Commands::Workspaces => Request::Workspaces,
        Commands::WorkspaceModes { .. } => Request::WorkspaceModes,
        Commands::Clients => Request::Windows,
        Commands::Minimized => Request::Minimized,
        Commands::Activewindow => Request::ActiveWindow,
        Commands::Shortcuts { .. } => Request::Shortcuts,
        Commands::Layers => Request::Layers,
        Commands::Dispatch { action, args } => {
            Request::Dispatch(parse_dispatch_action(&action, &args)?)
        }
        Commands::Reload => Request::ReloadConfig,
        Commands::SetConfig(set_args)
        | Commands::Config {
            sub: ConfigSubcommand::Set(set_args),
        } => Request::SetConfig {
            dotted_key: set_args.dotted_key,
            toml_value: set_args.toml_value,
            persist: set_args.persist,
        },
        Commands::Battery { .. }
        | Commands::Network { .. }
        | Commands::Theme { .. }
        | Commands::Events
        | Commands::Config {
            sub: ConfigSubcommand::Swap { .. },
        }
        | Commands::Init(_) => return Ok(()),
    };

    let response = send_one_shot(stream, &request)?;
    if waybar {
        let json = match &response {
            Response::WorkspaceModes(snapshot) => waybar_workspace_mode(snapshot),
            Response::SysmonHistory(samples) => waybar_telemetry(samples.last()),
            Response::CaffeineStatus { enabled } => serde_json::json!({
                "text": "󰅶",
                "class": if *enabled { "active" } else { "inactive" },
                "tooltip": if *enabled { "Caffeine on · Allow idle sleep" } else { "Caffeine off · Keep awake" }
            }),
            _ => return Err("expected a Waybar status response".into()),
        }.to_string();
        if let Err(result) = write_line_handling_broken_pipe(&mut io::stdout().lock(), &json) {
            return result;
        }
        return Ok(());
    }
    if let Request::SetConfig {
        dotted_key,
        persist: true,
        ..
    } = &request
        && matches!(dotted_key.as_str(), "clock.use_24h" | "clock.show_seconds")
    {
        sync_waybar_clock()?;
    }
    print_response(&response, cli.json)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr(), "sooprctl error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[test]
fn batch_one_commands_validate_before_connecting() {
    for args in [
        "sysmon history --json",
        "sysmon waybar",
        "perf status --json",
        "perf set power_saver",
        "perf set auto --persist",
        "night-light set toggle --temp 6500 --persist",
        "caffeine status --json",
        "caffeine status --waybar",
        "window list --json",
        "window snap top-left",
        "window toggle-sticky",
        "window toggle-always-on-top",
        "night-light status --json",
        "night-light set toggle --temp 2500",
    ] {
        assert!(
            Cli::try_parse_from(["sooprctl"].into_iter().chain(args.split_whitespace())).is_ok(),
            "{args}"
        );
    }
    for args in [
        "perf set fast",
        "window snap bottom",
        "night-light set on --temp 6501",
        "night-light set dark",
    ] {
        assert!(
            Cli::try_parse_from(["sooprctl"].into_iter().chain(args.split_whitespace())).is_err(),
            "{args}"
        );
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use soopr_ipc::{Action, DpmsAction, IpcDirection};

    use super::{Cli, Commands, parse_dispatch_action};

    #[test]
    fn logo_has_stable_text_and_live_tooltip() {
        let sample = soopr_ipc::SysmonSample {
            cpu_percent: 52,
            cpu_freq_mhz: Some(3250),
            cpu_temp_c: Some(49.),
            ram_used_bytes: 3 << 30,
            ram_cached_bytes: 4 << 30,
            ram_free_bytes: 9 << 30,
            ..Default::default()
        };
        let logo = super::waybar_telemetry(Some(&sample));
        assert_eq!(logo.get("text"), super::waybar_telemetry(None).get("text"));
        assert_eq!(
            logo.get("tooltip").and_then(|s| s.as_str()),
            Some("CPU   3.25 GHz · 52%\nTemp  49 °C\nRAM   3.0 / 16.0 GiB")
        );
    }

    #[test]
    fn dock_and_osd_commands() {
        for args in [
            "dock set-mode always_visible --persist",
            "dock pin org.test.App",
            "dock unpin kitty --persist",
            "dock status --json",
            "osd show brightness --value 100",
            "volume up",
            "volume down",
            "volume mute",
            "osd show volume --value 200",
            "osd show custom --value Done --label Test",
            "caffeine toggle",
        ] {
            assert!(
                Cli::try_parse_from(["sooprctl"].into_iter().chain(args.split_whitespace()))
                    .is_ok(),
                "{args}"
            );
        }
        for args in [
            "dock set-mode always",
            "volume boost",
            "osd show volume",
            "osd show arbitrary --value 42",
        ] {
            assert!(
                Cli::try_parse_from(["sooprctl"].into_iter().chain(args.split_whitespace()))
                    .is_err(),
                "{args}"
            );
        }
    }

    #[test]
    fn stale_waybar_socket_falls_back_to_its_display() -> std::io::Result<()> {
        use super::connect_session_socket;
        use std::{fs, os::unix::net::UnixListener};

        let dir = std::env::temp_dir().join(format!("sooprctl-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let stale = dir.join("soopr.wayland-1.10.sock");
        let live = dir.join("soopr.wayland-1.11.sock");
        drop(UnixListener::bind(&stale)?);
        let _other = UnixListener::bind(dir.join("soopr.wayland-10.12.sock"))?;
        let _listener = UnixListener::bind(&live)?;
        for inherited in [Some(stale.as_path()), None] {
            let stream = connect_session_socket(inherited, &dir, Some("wayland-1"))?;
            assert_eq!(stream.peer_addr()?.as_pathname(), Some(live.as_path()));
        }
        assert!(connect_session_socket(None, &dir, Some("wayland-2")).is_err());
        fs::remove_dir_all(dir)
    }

    #[test]
    fn minimized_commands_and_json() -> Result<(), String> {
        let cli = Cli::try_parse_from(["sooprctl", "minimized", "--json"])
            .map_err(|err| err.to_string())?;
        assert!(cli.json && matches!(cli.command, Commands::Minimized));
        for (action, target, expected) in [
            ("minimize-focused", None, Action::MinimizeFocused),
            (
                "restore-minimized",
                Some("latest"),
                Action::RestoreMinimized { id: None },
            ),
            (
                "restore-minimized",
                Some("42"),
                Action::RestoreMinimized { id: Some(42) },
            ),
            (
                "close-minimized",
                Some("42"),
                Action::CloseMinimized { id: 42 },
            ),
        ] {
            let args: Vec<_> = target.into_iter().map(str::to_owned).collect();
            let request = soopr_ipc::Request::Dispatch(parse_dispatch_action(action, &args)?);
            let wire = soopr_ipc::encode_ndjson_line(&request).map_err(|e| e.to_string())?;
            assert_eq!(
                serde_json::from_slice::<soopr_ipc::Request>(&wire).map_err(|e| e.to_string())?,
                soopr_ipc::Request::Dispatch(expected)
            );
        }
        assert!(parse_dispatch_action("restore-minimized", &[]).is_err());
        assert!(parse_dispatch_action("close-minimized", &["latest".into()]).is_err());
        assert!(parse_dispatch_action("minimize-focused", &["42".into()]).is_err());
        Ok(())
    }

    #[test]
    fn workspace_mode_commands_and_waybar_json() -> Result<(), String> {
        use soopr_ipc::{WorkspaceMode, WorkspaceModeInfo, WorkspaceModes};
        let (bar, _) = super::waybar_tokens(super::WAYBAR_DEFAULT)?;
        for (key, margin) in [
            ("margin-top", 8),
            ("margin-left", 10),
            ("margin-right", 10),
            ("margin-bottom", 0),
        ] {
            assert_eq!(
                bar.get(key).and_then(serde_json::Value::as_u64),
                Some(margin)
            );
        }
        let center = bar
            .get("custom/control-center")
            .ok_or("missing Control Center")?;
        assert_eq!(
            center
                .get("tooltip-format")
                .and_then(serde_json::Value::as_str),
            Some("Control Center")
        );
        assert!(center.get("on-click-right").is_none());
        let module = bar.get("custom/ws-mode").ok_or("missing module")?;
        assert_eq!(
            module.get("signal").and_then(serde_json::Value::as_u64),
            Some(8)
        );
        for key in ["on-click", "on-click-right", "exec"] {
            let cmd = module
                .get(key)
                .and_then(serde_json::Value::as_str)
                .and_then(|cmd| cmd.strip_prefix("PATH=/usr/local/bin:$PATH "))
                .ok_or("missing action or PATH")?;
            let parsed = Cli::try_parse_from(cmd.split_whitespace()).map_err(|e| e.to_string())?;
            match (key, parsed.command) {
                ("exec", Commands::WorkspaceModes { waybar: true }) => {}
                ("on-click" | "on-click-right", Commands::Dispatch { action, args }) => {
                    assert_eq!(
                        parse_dispatch_action(&action, &args)?,
                        Action::ToggleWorkspaceMode
                    );
                }
                _ => return Err(format!("unexpected {key} command: {cmd}")),
            }
        }
        let set = |id: &str, mode: &str| {
            parse_dispatch_action("set-workspace-mode", &[id.into(), mode.into()])
        };
        assert_eq!(
            set("2", "floating")?,
            Action::SetWorkspaceMode {
                id: Some(2),
                mode: Some(WorkspaceMode::Floating)
            }
        );
        assert!(set("0", "floating").is_err());
        assert!(set("active", "bogus").is_err());
        let mut snapshot = WorkspaceModes {
            default_mode: WorkspaceMode::Tiling,
            workspaces: Vec::new(),
        };
        assert_eq!(
            super::waybar_workspace_mode(&snapshot)
                .get("text")
                .and_then(serde_json::Value::as_str),
            Some("")
        );
        for (effective_mode, class) in [
            (WorkspaceMode::Tiling, "tiling"),
            (WorkspaceMode::Floating, "floating"),
        ] {
            snapshot.workspaces = vec![WorkspaceModeInfo {
                id: 2,
                name: "2".into(),
                active: true,
                effective_mode,
                mode_override: None,
                workspace_windows: 2,
                popup_windows: 1,
            }];
            let json = super::waybar_workspace_mode(&snapshot);
            assert_eq!(
                json.get("text").and_then(serde_json::Value::as_str),
                Some("\u{200b}")
            );
            assert_eq!(
                json.get("class").and_then(serde_json::Value::as_str),
                Some(class)
            );
            assert_eq!(
                json.get("tooltip").and_then(serde_json::Value::as_str),
                Some(if class == "tiling" {
                    "Go to Floating"
                } else {
                    "Go to Tiling"
                })
            );
        }
        Ok(())
    }

    #[test]
    fn waybar_realtime_tooltip_and_clock_formats() -> Result<(), String> {
        use super::{WAYBAR_DEFAULT, update_waybar_clock, waybar_tokens};
        let (bar, _) = waybar_tokens(WAYBAR_DEFAULT)?;
        assert_eq!(
            bar.pointer("/custom~1clock/on-click"),
            Some(&serde_json::json!("soopr-clock"))
        );
        assert_eq!(
            bar.pointer("/custom~1clock/tooltip"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            bar.pointer("/custom~1clock/escape"),
            Some(&serde_json::json!(true))
        );
        let native = r#"{"clock": {}}"#;
        for (use_24h, seconds, expected) in [
            (false, false, "{:%a %I:%M %p}"),
            (false, true, "{:%a %I:%M:%S %p}"),
            (true, false, "{:%a %H:%M}"),
            (true, true, "{:%a %H:%M:%S}"),
        ] {
            let updated = update_waybar_clock(WAYBAR_DEFAULT, use_24h, seconds)?;
            let command = format!(
                "exec soopr-clock --waybar {}{}",
                if use_24h { 24 } else { 12 },
                if seconds { " --seconds" } else { "" }
            );
            assert_eq!(
                waybar_tokens(&updated)?.0.pointer("/custom~1clock/exec"),
                Some(&serde_json::json!(command))
            );
            let (new_bar, _) = waybar_tokens(&update_waybar_clock(native, use_24h, seconds)?)?;
            assert_eq!(
                new_bar
                    .pointer("/clock/format")
                    .and_then(serde_json::Value::as_str),
                Some(expected)
            );
            assert_eq!(
                new_bar
                    .pointer("/clock/interval")
                    .and_then(serde_json::Value::as_u64),
                Some(1)
            );
            assert_eq!(
                new_bar
                    .pointer("/clock/tooltip-format")
                    .and_then(serde_json::Value::as_str),
                Some(if use_24h {
                    "{:%A, %d %B %Y\n%H:%M:%S}"
                } else {
                    "{:%A, %d %B %Y\n%I:%M:%S %p}"
                })
            );
            assert_eq!(update_waybar_clock(&updated, false, false)?, WAYBAR_DEFAULT);
        }
        Ok(())
    }

    #[test]
    fn waybar_edits_preserve_comments_and_migrate_only_managed_clock() -> Result<(), String> {
        use super::{update_waybar_clock, waybar_tokens};
        let source = r#"{"clock": {/* } */ "format": "https://test/\"{}", // keep
"extra": {"format": {"today": "{}"}},}, "other": {"format": "keep"}}"#;
        let updated = update_waybar_clock(source, true, true)?;
        assert!(updated.contains(r#"/* } */ "format": "{:%a %H:%M:%S}", // keep"#));
        assert!(updated.contains(r#""other": {"format": "keep"}"#));
        let legacy = r#"{"modules-right":["custom/clock"], "custom/clock": {
            "exec": "LC_TIME=C date '+%^a %I:%M %p'", "interval": 10, "tooltip": false}}"#;
        let migrated = update_waybar_clock(legacy, true, false)?;
        assert!(migrated.contains(r#""modules-right":["clock"]"#));
        let old = r#"{"clock":{"calendar":{}, "actions":{"on-scroll-up":"shift_up","on-click-right":"custom"}}}"#;
        let native = update_waybar_clock(old, true, false)?;
        assert!(native.contains("custom"));
        for source in [native, migrated] {
            let (bar, _) = waybar_tokens(&source)?;
            assert!(bar.pointer("/clock/calendar").is_none());
            assert!(bar.pointer("/clock/actions/on-scroll-up").is_none());
            assert_eq!(
                bar.pointer("/clock/interval")
                    .and_then(serde_json::Value::as_u64),
                Some(1)
            );
            assert_eq!(
                bar.pointer("/clock/on-click")
                    .and_then(serde_json::Value::as_str),
                Some("soopr-clock")
            );
        }
        assert!(update_waybar_clock(&legacy.replace("date", "custom"), false, true).is_err());
        assert!(update_waybar_clock("{invalid", false, false).is_err());
        Ok(())
    }

    #[test]
    fn cli_accepts_global_json_flag_before_or_after_subcommand() -> Result<(), clap::Error> {
        let before = Cli::try_parse_from(["sooprctl", "-j", "workspaces"])?;
        assert!(before.json);
        assert!(matches!(before.command, Commands::Workspaces));

        let after = Cli::try_parse_from(["sooprctl", "monitors", "--json"])?;
        assert!(after.json);
        assert!(matches!(after.command, Commands::Monitors));
        Ok(())
    }

    #[test]
    fn signed_settings_are_values_but_flags_are_not() -> Result<(), clap::Error> {
        for key in ["input.accel_speed", "input.accel_speed_touchpad"] {
            for value in ["-1", "-0.55", "-0.0", "0", "0.75", "1.0"] {
                let cli = Cli::try_parse_from(["sooprctl", "set-config", key, value, "--persist"])?;
                assert!(matches!(cli.command, Commands::SetConfig(args)
                    if args.persist && args.toml_value == value));
                Cli::try_parse_from(["sooprctl", "config", "set", key, value])?;
            }
            assert!(Cli::try_parse_from(["sooprctl", "set-config", key, "--bogus"]).is_err());
        }
        Ok(())
    }

    #[test]
    fn settings_can_request_persistent_updates() -> Result<(), clap::Error> {
        let cli = Cli::try_parse_from([
            "sooprctl",
            "set-config",
            "theme.surface_style",
            r#""glass""#,
            "--persist",
        ])?;
        assert!(
            matches!(cli.command, Commands::SetConfig(args) if args.persist
            && args.dotted_key == "theme.surface_style" && args.toml_value == r#""glass""#)
        );
        Ok(())
    }

    #[test]
    fn dispatch_parser_handles_core_wm_commands() -> Result<(), String> {
        assert_eq!(
            parse_dispatch_action("focus", &[String::from("left")])?,
            Action::Focus(IpcDirection::Left)
        );
        assert_eq!(
            parse_dispatch_action("workspace", &[String::from("3")])?,
            Action::Workspace { index: 3 }
        );
        assert_eq!(
            parse_dispatch_action("toggle-special", &[String::from("scratch")])?,
            Action::ToggleSpecial {
                name: String::from("scratch")
            }
        );
        assert_eq!(
            parse_dispatch_action("resize", &[String::from("-40"), String::from("20")])?,
            Action::Resize {
                dx: -40.0,
                dy: 20.0
            }
        );
        assert_eq!(
            parse_dispatch_action("dpms", &[String::from("off")])?,
            Action::Dpms {
                state: DpmsAction::Off
            }
        );
        assert!(parse_dispatch_action("workspace", &[String::from("99")]).is_err());
        Ok(())
    }
}
