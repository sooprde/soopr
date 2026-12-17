use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use rustix::{
    fs::{Mode, OFlags},
    process::{Pid, Signal, getuid, kill_process},
};
use soopr_ipc::{
    MAX_REQUEST_LINE_BYTES, Reply, Request, Response, SOOPR_SOCKET_ENV, ThemeGpuUniforms,
    encode_ndjson_line,
};

use crate::{ThemeError, ThemePolarity, palette::SemanticPalette};

/// Maximum retry count for `awww img` to survive startup race conditions against `awww-daemon`.
pub const AWWW_MAX_ATTEMPTS: usize = 5;

/// Fixed delay (`100 ms`) between `awww img` connection attempts (`03_THEME_SPEC.md` §3.2).
pub const AWWW_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Minimum Waybar process age (`500 ms`) required before sending `SIGUSR2` (`03_THEME_SPEC.md` §3.2).
pub const WAYBAR_MIN_UPTIME_MS: f64 = 500.0;

/// Summary of a non-blocking live synchronization pass across active desktop subsystems.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub compositor_updated: bool,
    pub wallpaper_applied: bool,
    pub waybar_signaled: usize,
    pub terminals_signaled: usize,
    pub ptys_updated: usize,
    pub notification_reloaded: bool,
    pub gtk_dconf_loaded: bool,
}

/// Generic bounded retry helper (`max_attempts` tries with `delay` sleep between failures).
pub fn retry_with_backoff<T, E, F>(
    max_attempts: usize,
    delay: Duration,
    mut operation: F,
) -> Result<T, E>
where
    F: FnMut(usize) -> Result<T, E>,
{
    let attempts = max_attempts.max(1);
    let mut attempt = 1_usize;
    loop {
        match operation(attempt) {
            Ok(val) => return Ok(val),
            Err(err) => {
                if attempt >= attempts {
                    return Err(err);
                }
                thread::sleep(delay);
                attempt += 1;
            }
        }
    }
}

/// Formats the XTerm OSC escape sequence block (`10` fg, `11` bg, `12` cursor, `4;0..15` ANSI)
/// written non-blockingly to user-owned `/dev/pts/[0-9]*` terminals.
#[must_use]
pub fn build_osc_escape_payload(palette: &SemanticPalette) -> Vec<u8> {
    let mut out = String::with_capacity(420);
    out.push_str("\x1b]10;");
    out.push_str(&palette.colors.fg_primary.hex());
    out.push('\x07');

    out.push_str("\x1b]11;");
    out.push_str(&palette.colors.bg_base.hex());
    out.push('\x07');

    out.push_str("\x1b]12;");
    out.push_str(&palette.colors.cursor.hex());
    out.push('\x07');

    for (idx, color) in palette.ansi.as_array().iter().enumerate() {
        out.push_str("\x1b]4;");
        out.push_str(&idx.to_string());
        out.push(';');
        out.push_str(&color.hex());
        out.push('\x07');
    }

    out.into_bytes()
}

/// Maximum accepted length for a `dconf` INI theme name.
const MAX_DCONF_THEME_NAME_LEN: usize = 64;

/// Inclusive bounds for `cursor-size` written into the `dconf` INI payload.
const CURSOR_SIZE_MIN: u32 = 8;
const CURSOR_SIZE_MAX: u32 = 256;

/// Strips every character outside `[A-Za-z0-9._+- ]` from a `dconf` INI theme name.
///
/// A hostile `gtk-theme` / `icon-theme` / `cursor-theme` value otherwise reaches the payload
/// verbatim, letting it close the quoted slot with `'`, open a fresh `[section]` with `[`/`]`,
/// or inject arbitrary `key=value` lines through unfiltered newlines.
#[must_use]
pub fn sanitize_dconf_theme_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if out.len() >= MAX_DCONF_THEME_NAME_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+' | ' ') {
            out.push(ch);
        }
    }
    out
}

/// Resolves the effective GTK 3 theme name for `dconf` (`/org/gnome/desktop/interface/gtk-theme`),
/// mapping default `Adwaita*` / `adw-gtk3*` values atomically to `'adw-gtk3-dark'` (`Dark`) or
/// `'adw-gtk3'` (`Light`) so GTK 3 apps (`gtk3.css`) stay polarity-aligned with GTK 4 / libadwaita (`gtk4.css`).
#[must_use]
pub fn resolve_gtk_theme_for_polarity(configured: &str, polarity: ThemePolarity) -> String {
    let sanitized = sanitize_dconf_theme_name(configured);
    let is_default_adwaita_family = sanitized.is_empty()
        || sanitized.eq_ignore_ascii_case("Adwaita")
        || sanitized.eq_ignore_ascii_case("Adwaita-dark")
        || sanitized.eq_ignore_ascii_case("adw-gtk3")
        || sanitized.eq_ignore_ascii_case("adw-gtk3-dark");
    if is_default_adwaita_family {
        match polarity {
            ThemePolarity::Dark => String::from("adw-gtk3-dark"),
            ThemePolarity::Light => String::from("adw-gtk3"),
        }
    } else {
        sanitized
    }
}

#[must_use]
fn resolve_icon_theme_for_polarity(configured: &str, polarity: ThemePolarity) -> String {
    let sanitized = sanitize_dconf_theme_name(configured);
    let is_default_papirus_family = sanitized.is_empty()
        || sanitized.eq_ignore_ascii_case("Papirus")
        || sanitized.eq_ignore_ascii_case("Papirus-Dark")
        || sanitized.eq_ignore_ascii_case("Papirus-Light");
    if is_default_papirus_family {
        match polarity {
            ThemePolarity::Dark => String::from("Papirus-Dark"),
            ThemePolarity::Light => String::from("Papirus-Light"),
        }
    } else {
        sanitized
    }
}

#[must_use]
fn resolve_cursor_theme_for_polarity(configured: &str, polarity: ThemePolarity) -> String {
    let sanitized = sanitize_dconf_theme_name(configured);
    if matches!(
        sanitized.as_str(),
        "" | "catppuccin-mocha-light-cursors" | "catppuccin-latte-dark-cursors"
    ) {
        match polarity {
            ThemePolarity::Dark => String::from("catppuccin-mocha-light-cursors"),
            ThemePolarity::Light => String::from("catppuccin-latte-dark-cursors"),
        }
    } else {
        sanitized
    }
}

fn cursor_settings(palette: &SemanticPalette) -> (String, u32) {
    let cursor_theme =
        resolve_cursor_theme_for_polarity(&palette.gtk.cursor_theme, palette.polarity);
    let cursor_size = if palette.gtk.cursor_size == 0 {
        24
    } else {
        palette
            .gtk
            .cursor_size
            .clamp(CURSOR_SIZE_MIN, CURSOR_SIZE_MAX)
    };
    (cursor_theme, cursor_size)
}

/// Formats the single-transaction `dconf load /org/gnome/desktop/interface/` INI payload
/// (`03_THEME_SPEC.md` §3.2), pairing `color-scheme` (`'prefer-dark'` / `'prefer-light'` for GTK 4 + `gtk4.css`)
/// with `gtk-theme` (`'adw-gtk3-dark'` / `'adw-gtk3'` for GTK 3 + `gtk3.css`) atomically.
#[must_use]
pub fn build_dconf_interface_payload(palette: &SemanticPalette) -> String {
    let scheme = match palette.polarity {
        ThemePolarity::Dark => "prefer-dark",
        ThemePolarity::Light => "prefer-light",
    };
    let gtk_theme = resolve_gtk_theme_for_polarity(&palette.gtk.gtk_theme, palette.polarity);
    let icon_theme = resolve_icon_theme_for_polarity(&palette.gtk.icon_theme, palette.polarity);
    let (cursor_theme, cursor_size) = cursor_settings(palette);
    format!(
        "[/]\ncolor-scheme='{scheme}'\ngtk-theme='{gtk_theme}'\nicon-theme='{icon_theme}'\ncursor-theme='{cursor_theme}'\ncursor-size={cursor_size}\n"
    )
}

/// Resolves `$SOOPR_SOCKET` (or falls back to `$XDG_RUNTIME_DIR/soopr.<WAYLAND_DISPLAY>.sock`).
#[must_use]
pub fn resolve_compositor_socket(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    if let Some(env_sock) = std::env::var_os(SOOPR_SOCKET_ENV)
        && !env_sock.is_empty()
    {
        return Some(PathBuf::from(env_sock));
    }
    let runtime_dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    if let Some(wl_disp) = std::env::var_os("WAYLAND_DISPLAY")
        && !wl_disp.is_empty()
    {
        let candidate = runtime_dir.join(format!("soopr.{}.sock", wl_disp.to_string_lossy()));
        if candidate.exists() {
            return Some(candidate);
        }
    }
    let entries = fs::read_dir(&runtime_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with("soopr.") && s.ends_with(".sock") {
            return Some(entry.path());
        }
    }
    None
}

/// Pushes `Request::ApplyTheme(ThemeGpuUniforms)` to `sooprwm` over `$SOOPR_SOCKET`.
pub fn push_theme_to_compositor(
    uniforms: &ThemeGpuUniforms,
    explicit_socket: Option<&Path>,
) -> Result<(), ThemeError> {
    let socket_path = resolve_compositor_socket(explicit_socket).ok_or_else(|| {
        ThemeError::Ipc(String::from(
            "SOOPR_SOCKET not set and no active sooprwm socket found in XDG_RUNTIME_DIR",
        ))
    })?;

    let mut stream = UnixStream::connect(&socket_path).map_err(|e| {
        ThemeError::Ipc(format!(
            "failed to connect to sooprwm socket `{}`: {e}",
            socket_path.display()
        ))
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(750)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(750)));

    let req = Request::ApplyTheme(uniforms.clone());
    let wire = encode_ndjson_line(&req)
        .map_err(|e| ThemeError::Ipc(format!("NDJSON serialize error: {e}")))?;
    stream
        .write_all(&wire)
        .map_err(|e| ThemeError::Ipc(format!("socket write failed: {e}")))?;
    stream
        .flush()
        .map_err(|e| ThemeError::Ipc(format!("socket flush failed: {e}")))?;

    let mut reader = BufReader::new(stream);
    let mut line = Vec::with_capacity(128);
    let read_n = reader
        .by_ref()
        .take((MAX_REQUEST_LINE_BYTES as u64) + 1)
        .read_until(b'\n', &mut line)
        .map_err(|e| ThemeError::Ipc(format!("socket reply read failed: {e}")))?;
    if read_n == 0 {
        return Err(ThemeError::Ipc(String::from(
            "sooprwm closed IPC connection without reply",
        )));
    }

    let reply: Reply = serde_json::from_slice(&line)
        .map_err(|e| ThemeError::Ipc(format!("invalid NDJSON reply from sooprwm: {e}")))?;
    match reply {
        Ok(Response::Handled) | Ok(_) => Ok(()),
        Err(msg) => Err(ThemeError::Ipc(format!(
            "sooprwm rejected ApplyTheme: {msg}"
        ))),
    }
}

/// Apply in one frame on all outputs, including software-rendered virtual GPUs.
/// Builds the `awww img` argv with every flag *before* the `--` separator and the wallpaper
/// path last, so a hostile path (`-e`, `--namespace`, ...) can never be parsed as a flag.
pub(crate) fn awww_img_args(wallpaper_path: &Path) -> Vec<std::ffi::OsString> {
    let mut argv = vec![
        std::ffi::OsString::from("img"),
        std::ffi::OsString::from("--namespace"),
        std::ffi::OsString::from("wallpaper"),
        std::ffi::OsString::from("--transition-type"),
        std::ffi::OsString::from("none"),
        std::ffi::OsString::from("--"),
    ];
    argv.push(wallpaper_path.as_os_str().to_os_string());
    argv
}

/// Builds the `swww img` fallback argv with the same flag-before-`--` contract.
pub(crate) fn swww_img_args(wallpaper_path: &Path) -> Vec<std::ffi::OsString> {
    let mut argv = vec![
        std::ffi::OsString::from("img"),
        std::ffi::OsString::from("--transition-type"),
        std::ffi::OsString::from("none"),
        std::ffi::OsString::from("--"),
    ];
    argv.push(wallpaper_path.as_os_str().to_os_string());
    argv
}

fn wallpaper_query(client: &str) -> Command {
    let mut query = Command::new(client);
    query.arg("query");
    if client == "awww" {
        query.args(["--namespace", "wallpaper"]);
    }
    query
}

// A successful img only acknowledges the request. Check the same daemon
// and output list before persisting Active.
fn wallpaper_visible(client: &str, path: &Path) -> bool {
    let mut query = wallpaper_query(client);
    let expected = path.as_os_str().as_encoded_bytes();
    // The daemon may acknowledge the request before updating its query result.
    retry_with_backoff(20, AWWW_RETRY_DELAY, |_| {
        let reply = query.output().map_err(|_| ())?;
        if reply.status.success()
            && reply.stdout.split(|b| *b == b'\n').any(|line| {
                line.strip_suffix(expected)
                    .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(b" "))
            })
        {
            Ok(())
        } else {
            Err(())
        }
    })
    .is_ok()
}

pub fn sync_wallpaper_awww(wallpaper_path: &Path) -> bool {
    // A client can be installed without its matching daemon. The legacy
    // swww pair uses its default socket, awww uses the session namespace.
    let clients = [
        ("awww", awww_img_args(wallpaper_path)),
        ("swww", swww_img_args(wallpaper_path)),
    ];
    let outcome = retry_with_backoff(AWWW_MAX_ATTEMPTS, AWWW_RETRY_DELAY, |attempt| {
        let mut found = false;
        for (client, args) in &clients {
            match Command::new(client)
                .args(args)
                .stdin(Stdio::null())
                .output()
            {
                Ok(out) if out.status.success() => {
                    if wallpaper_visible(client, wallpaper_path) {
                        return Ok(true);
                    }
                    tracing::warn!(client, path = %wallpaper_path.display(),
                        display = ?std::env::var_os("WAYLAND_DISPLAY"),
                        runtime = ?std::env::var_os("XDG_RUNTIME_DIR"),
                        "wallpaper daemon did not confirm image");
                    return Ok(false);
                }
                Ok(out) => tracing::warn!(client, attempt, status = %out.status,
                    stderr = %String::from_utf8_lossy(&out.stderr).trim(), "wallpaper update failed"),
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => tracing::warn!(client, %err, "cannot run wallpaper client"),
            }
            // Match autostart: if the namespaced daemon owns outputs, retry
            // it instead of sending a failed request to an unrelated swww.
            if *client == "awww"
                && wallpaper_query(client)
                    .output()
                    .is_ok_and(|out| out.status.success() && !out.stdout.is_empty())
            {
                return Err(());
            }
            found = true;
        }
        if found {
            Err(())
        } else {
            tracing::warn!("no awww or swww wallpaper client installed");
            Ok(false)
        }
    });
    matches!(outcome, Ok(true))
}

fn read_system_uptime_secs() -> Option<f64> {
    let raw = fs::read_to_string("/proc/uptime").ok()?;
    let first = raw.split_whitespace().next()?;
    first.parse::<f64>().ok()
}

/// Computes a process's age in milliseconds from `/proc/<pid>/stat` field 22 (`starttime`).
fn process_uptime_ms(pid: i32, system_uptime_secs: f64, clk_tck: f64) -> Option<f64> {
    if clk_tck <= 0.0 {
        return None;
    }
    let stat_text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm_pos = stat_text.rfind(')')?;
    let tail = stat_text.get(after_comm_pos + 1..)?;
    // After `(comm)`, index 0 is `state` (field 3), so field 22 (`starttime`) is index 19.
    let starttime_str = tail.split_whitespace().nth(19)?;
    let starttime_ticks = starttime_str.parse::<u64>().ok()?;
    let age_secs = system_uptime_secs - ((starttime_ticks as f64) / clk_tck);
    Some((age_secs * 1000.0).max(0.0))
}

#[derive(Debug, Default)]
struct ProcScanResult {
    mature_waybar_pids: Vec<i32>,
    terminals_signaled: usize,
    has_mako: bool,
    has_swaync: bool,
}

fn scan_owned_processes_and_signal_terminals() -> ProcScanResult {
    let mut res = ProcScanResult::default();
    let current_uid = getuid().as_raw();
    let self_pid = std::process::id() as i32;
    let sys_uptime = read_system_uptime_secs().unwrap_or(0.0);
    let clk_tck = rustix::param::clock_ticks_per_second() as f64;

    let Ok(entries) = fs::read_dir("/proc") else {
        return res;
    };

    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(raw_pid) = pid_str.parse::<i32>() else {
            continue;
        };
        if raw_pid <= 1 || raw_pid == self_pid {
            continue;
        }

        let proc_path = entry.path();
        let Ok(meta) = fs::metadata(&proc_path) else {
            continue;
        };
        if meta.uid() != current_uid {
            continue;
        }

        let Ok(comm_raw) = fs::read_to_string(proc_path.join("comm")) else {
            continue;
        };
        let comm = comm_raw.trim();

        match comm {
            "waybar" => {
                let mature = process_uptime_ms(raw_pid, sys_uptime, clk_tck)
                    .is_none_or(|age_ms| age_ms >= WAYBAR_MIN_UPTIME_MS);
                if mature {
                    res.mature_waybar_pids.push(raw_pid);
                }
            }
            "kitty" | "nvim" => {
                if let Some(pid) = Pid::from_raw(raw_pid)
                    && kill_process(pid, Signal::USR1).is_ok()
                {
                    res.terminals_signaled += 1;
                }
            }
            "mako" => {
                res.has_mako = true;
            }
            "swaync" => {
                res.has_swaync = true;
            }
            _ => {}
        }
    }

    res
}

/// Writes `osc_payload` to all active user-owned `/dev/pts/[0-9]*` terminals using
/// `O_WRONLY | O_NOCTTY | O_NONBLOCK`, skipping frozen (`Ctrl+S` / `EAGAIN`) PTYs immediately.
#[must_use]
pub fn broadcast_osc_to_user_ptys(osc_payload: &[u8]) -> usize {
    let current_uid = getuid().as_raw();
    let Ok(entries) = fs::read_dir("/dev/pts") else {
        return 0;
    };

    let flags = OFlags::WRONLY | OFlags::NOCTTY | OFlags::NONBLOCK;
    let mut updated = 0_usize;

    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }

        let pty_path = entry.path();
        let Ok(meta) = fs::metadata(&pty_path) else {
            continue;
        };
        if meta.uid() != current_uid || !meta.file_type().is_char_device() {
            continue;
        }

        let Ok(fd) = rustix::fs::open(&pty_path, flags, Mode::empty()) else {
            continue;
        };

        if rustix::io::write(&fd, osc_payload).is_ok() {
            updated += 1;
        }
    }

    updated
}

fn reload_notification_daemon(has_mako: bool, has_swaync: bool) -> bool {
    let mut reloaded = false;
    if has_mako {
        match Command::new("makoctl")
            .arg("reload")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(st) if st.success() => reloaded = true,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
    if has_swaync {
        match Command::new("swaync-client")
            .args(["-rs", "-sw"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(st) if st.success() => reloaded = true,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
    reloaded
}

fn signal_mature_waybar(pids: &[i32]) -> usize {
    let mut signaled = 0_usize;
    for &raw_pid in pids {
        if let Some(pid) = Pid::from_raw(raw_pid)
            && kill_process(pid, Signal::USR2).is_ok()
        {
            signaled += 1;
        }
    }
    signaled
}

/// Applies GTK 3 (`gtk-theme` -> `'adw-gtk3-dark'` / `'adw-gtk3'`) and GTK 4 / libadwaita / XDG
/// Desktop Portal (`color-scheme` -> `'prefer-dark'` / `'prefer-light'`) settings in a single
/// atomic `dconf load /org/gnome/desktop/interface/` pipe transaction.
#[must_use]
pub fn sync_gtk_dconf_atomic(palette: &SemanticPalette) -> bool {
    let payload = build_dconf_interface_payload(palette);
    let mut child = match Command::new("dconf")
        .args(["load", "/org/gnome/desktop/interface/"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
        Err(_) => return false,
    };

    if let Some(mut stdin_pipe) = child.stdin.take()
        && stdin_pipe.write_all(payload.as_bytes()).is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }

    child.wait().is_ok_and(|st| st.success())
}

fn update_gtk_settings(input: &str, polarity: ThemePolarity) -> String {
    const KEY: &str = "gtk-application-prefer-dark-theme";
    let newline = if input.contains("\r\n") { "\r\n" } else { "\n" };
    let value = u8::from(polarity == ThemePolarity::Dark);
    let setting = format!("{KEY}={value}{newline}");
    let mut result = String::new();
    let mut in_settings = false;
    let mut written = false;
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_settings = trimmed == "[Settings]";
        }
        if in_settings
            && trimmed
                .split_once('=')
                .is_some_and(|(k, _)| k.trim() == KEY)
        {
            continue;
        }
        result.push_str(line);
        result.push_str(newline);
        if trimmed == "[Settings]" && !written {
            result.push_str(&setting);
            written = true;
        }
    }
    if !written {
        result.push_str("[Settings]");
        result.push_str(newline);
        result.push_str(&setting);
    }
    result
}

fn sync_gtk_settings(path: &Path, polarity: ThemePolarity) -> Result<(), ThemeError> {
    // Follow managed dotfile links instead of replacing the link on atomic rename.
    let resolved = if path.is_symlink() {
        path.canonicalize()
            .map_err(|err| ThemeError::Io(err.to_string()))?
    } else {
        path.to_path_buf()
    };
    let input = match fs::read_to_string(&resolved) {
        Ok(input) => input,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(ThemeError::Io(err.to_string())),
    };
    let updated = update_gtk_settings(&input, polarity);
    if input != updated {
        crate::template::atomic_write_file(&resolved, updated.as_bytes())?;
    }
    Ok(())
}

/// Executes all 6 live sync targets after atomic template writes (`gtk3.css`, `gtk4.css`,
/// `waybar.css`, `swaync.css`, `kitty.conf`, `fuzzel.ini`, `mako.conf`) complete
/// (`03_THEME_SPEC.md` §3.2).
///
/// Commits the atomic `dconf load` polarity transaction before signaling GTK 3 (`waybar` `SIGUSR2`)
/// and GTK 4 (`swaync-client -rs -sw`) companions so neither reloads CSS against stale polarity state.
#[must_use]
pub fn orchestrate_live_sync(
    palette: &SemanticPalette,
    wallpaper: Option<&Path>,
    compositor_socket: Option<&Path>,
) -> SyncReport {
    let uniforms = palette.to_gpu_uniforms();
    let osc_payload = build_osc_escape_payload(palette);

    thread::scope(|scope| {
        let comp_handle =
            scope.spawn(|| push_theme_to_compositor(&uniforms, compositor_socket).is_ok());

        let wall_handle = scope.spawn(|| wallpaper.is_some_and(sync_wallpaper_awww));

        let dconf_handle = scope.spawn(|| {
            let (name, size) = cursor_settings(palette);
            let size = size.to_string();
            if let Some(root) = crate::default_user_config_root() {
                for version in ["gtk-3.0", "gtk-4.0"] {
                    let path = root.join(version).join("settings.ini");
                    if let Err(error) = sync_gtk_settings(&path, palette.polarity) {
                        tracing::warn!(?path, ?error, "Could not sync GTK color preference");
                    }
                }
            }
            let loaded = sync_gtk_dconf_atomic(palette);
            // Always publish the portal preference, even when dconf load succeeded.
            let payload = build_dconf_interface_payload(palette);
            for (key, value) in payload.lines().filter_map(|line| line.split_once('=')) {
                if !loaded || key == "color-scheme" {
                    let _ = Command::new("gsettings")
                        .args(["set", "org.gnome.desktop.interface", key, value])
                        .output();
                }
            }
            // Publish to future D-Bus/systemd clients without unsafe process-wide setenv.
            let published = Command::new("dbus-update-activation-environment")
                .args(["--systemd", "XCURSOR_THEME", "XCURSOR_SIZE"])
                .env("XCURSOR_THEME", name)
                .env("XCURSOR_SIZE", size)
                .output();
            if !published.is_ok_and(|out| out.status.success()) {
                tracing::warn!("Could not publish XCursor settings to the session bus");
            }
            loaded
        });

        let proc_scan = scan_owned_processes_and_signal_terminals();
        let ptys_updated = broadcast_osc_to_user_ptys(&osc_payload);

        let gtk_dconf_loaded = dconf_handle.join().unwrap_or(false);
        let waybar_signaled = signal_mature_waybar(&proc_scan.mature_waybar_pids);
        let notification_reloaded =
            reload_notification_daemon(proc_scan.has_mako, proc_scan.has_swaync);

        let compositor_updated = comp_handle.join().unwrap_or(false);
        let wallpaper_applied = wall_handle.join().unwrap_or(false);

        SyncReport {
            compositor_updated,
            wallpaper_applied,
            waybar_signaled,
            terminals_signaled: proc_scan.terminals_signaled,
            ptys_updated,
            notification_reloaded,
            gtk_dconf_loaded,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gtk_settings_keep_user_keys_and_other_sections() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("soopr-gtk-{}", std::process::id()));
        fs::create_dir(&root)?;
        for version in ["gtk-3.0", "gtk-4.0"] {
            let path = root.join(version).join("settings.ini");
            sync_gtk_settings(&path, ThemePolarity::Dark)?;
            assert_eq!(
                fs::read_to_string(&path)?,
                "[Settings]\ngtk-application-prefer-dark-theme=1\n"
            );
            fs::write(
                &path,
                "# keep\n[Settings]\ngtk-font-name=Inter 11\ngtk-application-prefer-dark-theme = 1\n[Other]\ngtk-application-prefer-dark-theme=42\n",
            )?;
            for (polarity, value) in [(ThemePolarity::Light, 0), (ThemePolarity::Dark, 1)] {
                sync_gtk_settings(&path, polarity)?;
                let text = fs::read_to_string(&path)?;
                assert_eq!(
                    text,
                    format!(
                        "# keep\n[Settings]\ngtk-application-prefer-dark-theme={value}\ngtk-font-name=Inter 11\n[Other]\ngtk-application-prefer-dark-theme=42\n"
                    )
                );
                assert_eq!(update_gtk_settings(&text, polarity), text);
            }
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
