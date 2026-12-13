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

/// Formats the single-transaction `dconf load /org/gnome/desktop/interface/` INI payload
/// (`03_THEME_SPEC.md` §3.2).
#[must_use]
pub fn build_dconf_interface_payload(palette: &SemanticPalette) -> String {
    let scheme = match palette.polarity {
        ThemePolarity::Dark => "prefer-dark",
        ThemePolarity::Light => "prefer-light",
    };
    format!(
        "[/]\ncolor-scheme='{scheme}'\ngtk-theme='{}'\nicon-theme='{}'\ncursor-theme='{}'\ncursor-size={}\n",
        palette.gtk.gtk_theme.replace('\'', ""),
        palette.gtk.icon_theme.replace('\'', ""),
        palette.gtk.cursor_theme.replace('\'', ""),
        palette.gtk.cursor_size,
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

/// Applies wallpaper transition via `awww img <path> --namespace wallpaper --transition-type wave --transition-fps 60`
/// with up to 5 retry attempts spaced by `100 ms` (`03_THEME_SPEC.md` §3.2).
#[must_use]
pub fn sync_wallpaper_awww(wallpaper_path: &Path) -> bool {
    #[derive(Debug)]
    enum AwwwOutcome {
        MissingBinary,
        Failed,
    }

    let outcome = retry_with_backoff(AWWW_MAX_ATTEMPTS, AWWW_RETRY_DELAY, |_attempt| {
        let status_res = Command::new("awww")
            .arg("img")
            .arg(wallpaper_path)
            .args([
                "--namespace",
                "wallpaper",
                "--transition-type",
                "wave",
                "--transition-fps",
                "60",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        match status_res {
            Ok(status) if status.success() => Ok(true),
            Ok(_) => Err(AwwwOutcome::Failed),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err(AwwwOutcome::MissingBinary),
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
    waybar_signaled: usize,
    terminals_signaled: usize,
    has_mako: bool,
    has_swaync: bool,
}

fn signal_owned_processes() -> ProcScanResult {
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
                if mature
                    && let Some(pid) = Pid::from_raw(raw_pid)
                    && kill_process(pid, Signal::USR2).is_ok()
                {
                    res.waybar_signaled += 1;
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
            .arg("-rs")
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

/// Applies GTK 3 / GTK 4 / XDG Desktop Portal settings in a single atomic `dconf load` pipe transaction.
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

/// Executes all 6 live sync targets in parallel after atomic template writes complete (`03_THEME_SPEC.md` §3.2).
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

        let dconf_handle = scope.spawn(|| sync_gtk_dconf_atomic(palette));

        let proc_scan = signal_owned_processes();
        let ptys_updated = broadcast_osc_to_user_ptys(&osc_payload);
        let notification_reloaded =
            reload_notification_daemon(proc_scan.has_mako, proc_scan.has_swaync);

        let compositor_updated = comp_handle.join().unwrap_or(false);
        let wallpaper_applied = wall_handle.join().unwrap_or(false);
        let gtk_dconf_loaded = dconf_handle.join().unwrap_or(false);

        SyncReport {
            compositor_updated,
            wallpaper_applied,
            waybar_signaled: proc_scan.waybar_signaled,
            terminals_signaled: proc_scan.terminals_signaled,
            ptys_updated,
            notification_reloaded,
            gtk_dconf_loaded,
        }
    })
}
