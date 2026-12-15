#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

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
    ThemeGpuUniforms, encode_ndjson_line,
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
enum Commands {
    /// Query compositor version, commit, and pinned Smithay revision.
    Version,

    /// List connected monitors / outputs and their geometries.
    #[command(visible_alias = "outputs")]
    Monitors,

    /// List regular (`1..=10`) and special (`special:<name>`) workspaces.
    Workspaces,

    /// List managed client windows across all workspaces.
    #[command(visible_alias = "windows")]
    Clients,

    /// Query the currently focused client window, if any.
    #[command(visible_alias = "active-window")]
    Activewindow,

    /// List mapped `wlr-layer-shell-v1` surfaces across outputs.
    Layers,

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

    /// Inspect or mutate configuration keys via format-preserving `toml_edit`.
    Config {
        #[command(subcommand)]
        sub: ConfigSubcommand,
    },

    /// Subscribe to the live NDJSON `EventStream` (starts with handshake + 4 initial snapshots).
    Events,

    /// Push GPU shader theme uniforms or extract dynamic perceptual wallpaper themes via `sooprtheme`.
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

    /// Only bootstrap `~/.config/soopr/soopr.toml` and skip companion configs.
    #[arg(long = "no-companions")]
    no_companions: bool,

    /// Initial theme preset to pre-render into `~/.cache/soopr/theme/`.
    #[arg(long = "theme", default_value = "catppuccin-mocha")]
    theme: String,
}

#[derive(Debug, Subcommand)]
enum ConfigSubcommand {
    /// Set a dotted configuration key (e.g., `sooprctl config set general.gaps_in 12.0 --persist`).
    Set(ConfigSetArgs),
}

#[derive(Debug, Args)]
struct ConfigSetArgs {
    /// Dotted TOML key path (e.g., `general.gaps_in` or `decoration.blur.passes`).
    dotted_key: String,
    /// TOML literal value (e.g., `14.0`, `true`, `"live"`).
    toml_value: String,
    /// Persist the change atomically to `soopr.toml` preserving comments.
    #[arg(long = "persist")]
    persist: bool,
}

#[derive(Debug, Subcommand)]
enum ThemeSubcommand {
    /// Apply a built-in GPU uniform preset (`soopr-default-dark`, `catppuccin-mocha`, `tokyo-night`, `rose-pine`, `light`).
    Set {
        preset: String,
        #[arg(long = "wallpaper")]
        wallpaper: Option<PathBuf>,
        #[arg(long = "mode", default_value = "auto")]
        mode: String,
    },
}

fn resolve_socket_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(env_sock) = std::env::var_os(SOOPR_SOCKET_ENV)
        && !env_sock.is_empty()
    {
        return Ok(PathBuf::from(env_sock));
    }

    let search_dirs: [Option<PathBuf>; 2] = [
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        Some(PathBuf::from("/tmp")),
    ];
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();

    for dir in search_dirs.into_iter().flatten() {
        if let Some(found) = discover_socket_in_dir(&dir, wayland_display.as_deref()) {
            return Ok(found);
        }
    }

    Err(format!(
        "`{SOOPR_SOCKET_ENV}` is not set and no active `soopr.*.sock` was found in `$XDG_RUNTIME_DIR`"
    ))
}

fn discover_socket_in_dir(dir: &Path, wayland_display: Option<&str>) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut candidates: Vec<PathBuf> = Vec::new();

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("soopr.") || !name_str.ends_with(".sock") {
            continue;
        }
        if let Some(wd) = wayland_display {
            let expected_prefix = format!("soopr.{wd}.");
            if name_str.starts_with(&expected_prefix) {
                let p = entry.path();
                if UnixStream::connect(&p).is_ok() {
                    return Some(p);
                }
            }
        }
        candidates.push(entry.path());
    }

    candidates
        .into_iter()
        .find(|cand| UnixStream::connect(cand).is_ok())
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
        "toggle-floating" | "toggle_floating" | "togglefloating" => Ok(Action::ToggleFloating),
        "toggle-fullscreen" | "toggle_fullscreen" | "fullscreen" => Ok(Action::ToggleFullscreen),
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

fn resolve_builtin_theme_preset(preset: &str, mode: &str) -> Result<ThemeGpuUniforms, String> {
    let force_light = mode.eq_ignore_ascii_case("light");
    match preset.trim().to_ascii_lowercase().as_str() {
        "default" | "soopr-default-dark" => {
            let mut u = ThemeGpuUniforms::default();
            if force_light {
                u.is_dark = false;
                u.backdrop_srgb = [0.95, 0.95, 0.97, 1.0];
            }
            Ok(u)
        }
        "light" | "soopr-default-light" => Ok(ThemeGpuUniforms {
            theme_name: String::from("soopr-default-light"),
            is_dark: false,
            active_border_start_srgb: [0.18, 0.42, 0.86, 1.0],
            active_border_end_srgb: [0.49, 0.28, 0.85, 1.0],
            inactive_border_srgb: [0.76, 0.78, 0.84, 1.0],
            urgent_border_srgb: [0.84, 0.20, 0.31, 1.0],
            shadow_color_srgb: [0.10, 0.12, 0.16, 0.22],
            backdrop_srgb: [0.95, 0.95, 0.97, 1.0],
        }),
        "catppuccin-mocha" => Ok(ThemeGpuUniforms {
            theme_name: String::from("catppuccin-mocha"),
            is_dark: !force_light,
            active_border_start_srgb: [0.54, 0.71, 0.98, 1.0],
            active_border_end_srgb: [0.80, 0.65, 0.97, 1.0],
            inactive_border_srgb: [0.27, 0.28, 0.35, 1.0],
            urgent_border_srgb: [0.95, 0.55, 0.66, 1.0],
            shadow_color_srgb: [0.07, 0.07, 0.11, 0.48],
            backdrop_srgb: [0.12, 0.12, 0.18, 1.0],
        }),
        "tokyo-night" => Ok(ThemeGpuUniforms {
            theme_name: String::from("tokyo-night"),
            is_dark: !force_light,
            active_border_start_srgb: [0.48, 0.64, 0.97, 1.0],
            active_border_end_srgb: [0.73, 0.60, 0.97, 1.0],
            inactive_border_srgb: [0.23, 0.26, 0.38, 1.0],
            urgent_border_srgb: [0.97, 0.46, 0.56, 1.0],
            shadow_color_srgb: [0.06, 0.06, 0.09, 0.45],
            backdrop_srgb: [0.10, 0.11, 0.15, 1.0],
        }),
        "rose-pine" => Ok(ThemeGpuUniforms {
            theme_name: String::from("rose-pine"),
            is_dark: !force_light,
            active_border_start_srgb: [0.77, 0.65, 0.91, 1.0],
            active_border_end_srgb: [0.92, 0.74, 0.73, 1.0],
            inactive_border_srgb: [0.25, 0.24, 0.32, 1.0],
            urgent_border_srgb: [0.92, 0.44, 0.57, 1.0],
            shadow_color_srgb: [0.07, 0.06, 0.10, 0.45],
            backdrop_srgb: [0.10, 0.09, 0.14, 1.0],
        }),
        "gruvbox-material" => Ok(ThemeGpuUniforms {
            theme_name: String::from("gruvbox-material"),
            is_dark: !force_light,
            active_border_start_srgb: [0.49, 0.68, 0.64, 1.0],
            active_border_end_srgb: [0.85, 0.65, 0.34, 1.0],
            inactive_border_srgb: [0.31, 0.29, 0.27, 1.0],
            urgent_border_srgb: [0.92, 0.41, 0.38, 1.0],
            shadow_color_srgb: [0.06, 0.07, 0.07, 0.45],
            backdrop_srgb: [0.11, 0.13, 0.13, 1.0],
        }),
        "catppuccin-latte" => Ok(ThemeGpuUniforms {
            theme_name: String::from("catppuccin-latte"),
            is_dark: false,
            active_border_start_srgb: [0.12, 0.34, 0.77, 1.0],
            active_border_end_srgb: [0.45, 0.22, 0.72, 1.0],
            inactive_border_srgb: [0.74, 0.75, 0.80, 1.0],
            urgent_border_srgb: [0.72, 0.11, 0.23, 1.0],
            shadow_color_srgb: [0.55, 0.56, 0.63, 0.28],
            backdrop_srgb: [0.89, 0.90, 0.93, 1.0],
        }),
        other => Err(format!("unknown built-in theme `{other}`")),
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
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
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
        return None;
    }

    let mut reader = io::BufReader::new(stream);
    let mut line = String::new();
    if io::BufRead::read_line(&mut reader, &mut line).is_err() || line.is_empty() {
        return None;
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

fn send_one_shot(socket_path: &Path, req: &Request) -> Result<Response, String> {
    let mut stream = UnixStream::connect(socket_path).map_err(|err| {
        format!(
            "failed to connect to sooprwm IPC socket `{}`: {err}",
            socket_path.display()
        )
    })?;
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

fn stream_events(socket_path: &Path) -> Result<(), String> {
    let mut stream = UnixStream::connect(socket_path).map_err(|err| {
        format!(
            "failed to connect to sooprwm IPC socket `{}`: {err}",
            socket_path.display()
        )
    })?;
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
            Response::Windows(items) => serde_json::to_string(items),
            Response::ActiveWindow(item) => serde_json::to_string(item),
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
        Response::Windows(windows) => {
            for w in windows {
                writeln!(
                    out,
                    "Window {} [{}]: \"{}\" mode={:?} ws={} rect=({:.0},{:.0} {:.0}x{:.0}) focused={} urgent={}",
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
                    w.is_urgent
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
            "Bootstrapped soopr configuration in `{}` (created={}, preserved_existing={}, theme_cache_rendered={})",
            cfg_root.display(),
            report.created_files.len(),
            report.skipped_existing.len(),
            report.theme_cache_rendered,
        );
        for created in &report.created_files {
            println!("  + {}", created.display());
        }
    }
    Ok(())
}

fn run(cli: Cli) -> Result<(), String> {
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

        let needs_full_theme_engine = wallpaper.is_some()
            || preset.eq_ignore_ascii_case("wallpaper")
            || preset.eq_ignore_ascii_case("auto")
            || resolve_builtin_theme_preset(preset, mode).is_err();

        if needs_full_theme_engine {
            return invoke_sooprtheme_cli_fallback(
                preset,
                wallpaper.as_deref(),
                mode,
                cli.socket.as_deref(),
                cli.json,
            );
        }
    }

    let socket_path = resolve_socket_path(cli.socket)?;

    if matches!(cli.command, Commands::Events) {
        return stream_events(&socket_path);
    }

    let request = match cli.command {
        Commands::Version => Request::Version,
        Commands::Monitors => Request::Outputs,
        Commands::Workspaces => Request::Workspaces,
        Commands::Clients => Request::Windows,
        Commands::Activewindow => Request::ActiveWindow,
        Commands::Layers => Request::Layers,
        Commands::Dispatch { action, args } => {
            Request::Dispatch(parse_dispatch_action(&action, &args)?)
        }
        Commands::Reload => Request::ReloadConfig,
        Commands::Config {
            sub: ConfigSubcommand::Set(set_args),
        } => Request::SetConfig {
            dotted_key: set_args.dotted_key,
            toml_value: set_args.toml_value,
            persist: set_args.persist,
        },
        Commands::Theme {
            sub:
                ThemeSubcommand::Set {
                    preset,
                    wallpaper: _,
                    mode,
                },
        } => Request::ApplyTheme(resolve_builtin_theme_preset(&preset, &mode)?),
        Commands::Events | Commands::Init(_) => return Ok(()),
    };

    let response = send_one_shot(&socket_path, &request)?;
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

#[cfg(test)]
mod tests {
    use clap::Parser;
    use soopr_ipc::{Action, DpmsAction, IpcDirection};

    use super::{Cli, Commands, parse_dispatch_action};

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
