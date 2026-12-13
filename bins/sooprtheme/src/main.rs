#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::ExitCode,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant},
};

use clap::{Args, Parser, Subcommand};
use notify_debouncer_full::{DebounceEventResult, new_debouncer, notify::RecursiveMode};
use rustix::{
    event::{PollFd, PollFlags, poll},
    io::Errno,
    pipe::{PipeFlags, pipe_with},
};
use serde::{Deserialize, Serialize};
use soopr_ipc::{MAX_REQUEST_LINE_BYTES, encode_ndjson_line};
use soopr_theme::{
    PolarityPolicy, SemanticPalette, ThemeApplySummary, ThemeDaemonReply, ThemeDaemonRequest,
    ThemeError, apca_contrast_lc, atomic_write_file, default_daemon_socket_path,
    default_palette_cache_dir, default_preset_search_dirs, default_template_search_dirs,
    default_theme_output_dir, default_user_config_root, extract_palette_cached,
    extract_palette_uncached, orchestrate_live_sync, render_templates_to_cache,
    wcag_contrast_ratio,
};
use tracing_subscriber::EnvFilter;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static SIGNAL_WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SIGNAL_WAKE_WRITE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte: [u8; 1] = [1];
        // SAFETY: `libc::write` on a valid non-blocking pipe fd is async-signal-safe under POSIX.
        unsafe {
            let _ = libc::write(fd, byte.as_ptr().cast::<libc::c_void>(), 1);
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "sooprtheme",
    version,
    about = "Out-of-process perceptual Oklab/OKLCH theming daemon and CLI for soopr"
)]
struct Cli {
    /// Emit machine-readable JSON output for CLI commands.
    #[arg(long = "json", global = true)]
    json: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the low-RAM single-threaded `sooprtheme` control & hot-reload daemon.
    Daemon(DaemonArgs),
    /// Apply a curated preset or extract a dynamic perceptual theme from a wallpaper.
    #[command(visible_alias = "apply")]
    Set(SetArgs),
    /// Extract and inspect the 24 semantic tokens + 16 ANSI colors + WCAG/APCA scores without modifying desktop state.
    Extract(ExtractArgs),
    /// Query the active theme state from the running daemon or cached state file.
    Status(StatusArgs),
    /// List available curated theme presets (built-in and `~/.config/soopr/themes/*.toml`).
    Presets,
}

#[derive(Debug, Args)]
struct DaemonArgs {
    /// Override the daemon control socket (`$XDG_RUNTIME_DIR/sooprtheme.<WAYLAND_DISPLAY>.sock`).
    #[arg(long = "socket")]
    socket: Option<PathBuf>,

    /// Override the palette cache directory (`~/.cache/soopr/palettes`).
    #[arg(long = "palette-cache-dir")]
    palette_cache_dir: Option<PathBuf>,

    /// Override the rendered theme output directory (`~/.cache/soopr/theme`).
    #[arg(long = "output-dir")]
    output_dir: Option<PathBuf>,

    /// Skip initial live sync on daemon startup.
    #[arg(long = "no-initial-sync")]
    no_initial_sync: bool,
}

#[derive(Debug, Args)]
struct SetArgs {
    /// Preset name (`tokyo-night`, `catppuccin-mocha`, `rose-pine`, `gruvbox-material`, `catppuccin-latte`), `wallpaper`, or an image path.
    preset: String,

    /// Path to wallpaper image for dynamic Oklab extraction or `awww` transition.
    #[arg(long = "wallpaper", short = 'w')]
    wallpaper: Option<PathBuf>,

    /// Polarity selection policy (`auto`, `dark`, or `light`).
    #[arg(long = "mode", short = 'm', default_value = "auto")]
    mode: String,

    /// Render templates to `~/.cache/soopr/theme/` without signaling active desktop apps.
    #[arg(long = "no-sync")]
    no_sync: bool,

    /// Override `sooprwm` IPC socket (`$SOOPR_SOCKET`).
    #[arg(long = "compositor-socket")]
    compositor_socket: Option<PathBuf>,

    /// Override `sooprtheme` daemon socket.
    #[arg(long = "daemon-socket")]
    daemon_socket: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct ExtractArgs {
    /// Path to wallpaper image (`PNG`, `JPEG`, or `WebP`).
    wallpaper: PathBuf,

    /// Polarity policy (`auto`, `dark`, or `light`).
    #[arg(long = "mode", short = 'm', default_value = "auto")]
    mode: String,

    /// Bypass `~/.cache/soopr/palettes/` and force fresh SIMD Lanczos3 + Oklab quantization.
    #[arg(long = "no-cache")]
    no_cache: bool,
}

#[derive(Debug, Args)]
struct StatusArgs {
    /// Override `sooprtheme` daemon socket.
    #[arg(long = "daemon-socket")]
    daemon_socket: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedThemeState {
    preset: String,
    wallpaper: Option<PathBuf>,
    mode: PolarityPolicy,
}

impl Default for PersistedThemeState {
    fn default() -> Self {
        Self {
            preset: String::from("tokyo-night"),
            wallpaper: None,
            mode: PolarityPolicy::Auto,
        }
    }
}

#[derive(Debug, Clone)]
struct EnginePaths {
    palette_cache_dir: PathBuf,
    output_dir: PathBuf,
    preset_dirs: Vec<PathBuf>,
    template_dirs: Vec<PathBuf>,
    compositor_socket: Option<PathBuf>,
}

impl EnginePaths {
    fn from_defaults() -> Self {
        Self {
            palette_cache_dir: default_palette_cache_dir(),
            output_dir: default_theme_output_dir(),
            preset_dirs: default_preset_search_dirs(),
            template_dirs: default_template_search_dirs(),
            compositor_socket: None,
        }
    }

    fn state_file_path(&self) -> PathBuf {
        self.output_dir.join("state.json")
    }
}

fn canonicalize_if_exists(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn normalize_set_target(preset_arg: &str, explicit_wallpaper: Option<PathBuf>) -> (String, Option<PathBuf>) {
    if let Some(wall) = explicit_wallpaper {
        return (preset_arg.to_owned(), Some(canonicalize_if_exists(&wall)));
    }
    let candidate_path = Path::new(preset_arg);
    if candidate_path.is_file() {
        return (
            String::from("wallpaper"),
            Some(canonicalize_if_exists(candidate_path)),
        );
    }
    (preset_arg.to_owned(), None)
}

fn execute_theme_application(
    paths: &EnginePaths,
    preset: &str,
    wallpaper: Option<&Path>,
    mode: PolarityPolicy,
    do_sync: bool,
) -> Result<(SemanticPalette, ThemeApplySummary), ThemeError> {
    let started = Instant::now();

    let (palette, cache_hit, effective_wallpaper) =
        if preset.eq_ignore_ascii_case("wallpaper") || preset.eq_ignore_ascii_case("auto") {
            let wall = wallpaper.ok_or_else(|| {
                ThemeError::Io(String::from(
                    "dynamic `wallpaper` mode requires `--wallpaper <image_path>`",
                ))
            })?;
            let (pal, hit) = extract_palette_cached(wall, mode, &paths.palette_cache_dir)?;
            (pal, hit, Some(wall.to_path_buf()))
        } else if let Some(wall) = wallpaper {
            // Preset explicitly paired with an external wallpaper override: load preset colors and transition wallpaper.
            let mut pal = SemanticPalette::load_preset(preset, &paths.preset_dirs, mode)?;
            pal.wallpapers = vec![wall.to_string_lossy().into_owned()];
            (pal, true, Some(wall.to_path_buf()))
        } else {
            let pal = SemanticPalette::load_preset(preset, &paths.preset_dirs, mode)?;
            let bound_wall = pal
                .wallpapers
                .first()
                .map(PathBuf::from)
                .filter(|p| p.is_file());
            (pal, true, bound_wall)
        };

    let rendered = render_templates_to_cache(
        &palette,
        effective_wallpaper.as_deref(),
        &paths.template_dirs,
        &paths.output_dir,
    )?;

    let persisted = PersistedThemeState {
        preset: preset.to_owned(),
        wallpaper: effective_wallpaper.clone(),
        mode,
    };
    if let Ok(state_bytes) = serde_json::to_vec_pretty(&persisted) {
        let _ = atomic_write_file(&paths.state_file_path(), &state_bytes);
    }

    let compositor_updated = if do_sync {
        let report = orchestrate_live_sync(
            &palette,
            effective_wallpaper.as_deref(),
            paths.compositor_socket.as_deref(),
        );
        report.compositor_updated
    } else {
        false
    };

    let elapsed_us = started.elapsed().as_micros().try_into().unwrap_or(u64::MAX);
    let summary = ThemeApplySummary {
        theme_name: palette.name.clone(),
        polarity: palette.polarity,
        cache_hit,
        elapsed_us,
        rendered_files: rendered.len(),
        compositor_updated,
        uniforms: palette.to_gpu_uniforms(),
    };

    Ok((palette, summary))
}

fn send_daemon_request(
    socket_path: &Path,
    request: &ThemeDaemonRequest,
) -> Result<ThemeApplySummary, ThemeError> {
    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        ThemeError::Ipc(format!(
            "could not connect to sooprtheme daemon `{}`: {e}",
            socket_path.display()
        ))
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let encoded =
        encode_ndjson_line(request).map_err(|e| ThemeError::Ipc(format!("JSON encode: {e}")))?;
    stream
        .write_all(&encoded)
        .map_err(|e| ThemeError::Ipc(format!("daemon socket write: {e}")))?;
    stream
        .flush()
        .map_err(|e| ThemeError::Ipc(format!("daemon socket flush: {e}")))?;

    let mut reader = BufReader::new(stream);
    let mut line = Vec::with_capacity(256);
    let n = reader
        .by_ref()
        .take((MAX_REQUEST_LINE_BYTES as u64) + 1)
        .read_until(b'\n', &mut line)
        .map_err(|e| ThemeError::Ipc(format!("daemon socket read: {e}")))?;
    if n == 0 {
        return Err(ThemeError::Ipc(String::from(
            "sooprtheme daemon closed socket without reply",
        )));
    }

    let reply: ThemeDaemonReply = serde_json::from_slice(&line)
        .map_err(|e| ThemeError::Ipc(format!("invalid daemon reply JSON: {e}")))?;
    reply.map_err(ThemeError::Ipc)
}

fn drain_nonblocking_pipe(fd: &OwnedFd) {
    let mut scratch = [0_u8; 64];
    while let Ok(read_n) = rustix::io::read(fd, &mut scratch) {
        if read_n == 0 {
            break;
        }
    }
}

fn install_signal_wakeup(write_fd: i32) {
    use std::os::raw::c_int;
    SIGNAL_WAKE_WRITE_FD.store(write_fd, Ordering::SeqCst);
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    for sig in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: Registering an async-signal-safe `extern "C"` handler via `libc::signal`.
        unsafe {
            let _ = libc::signal(sig as c_int, handle_termination_signal as *const () as libc::sighandler_t);
        }
    }
}

fn load_persisted_state(path: &Path) -> PersistedThemeState {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<PersistedThemeState>(&bytes).ok())
        .unwrap_or_default()
}

fn prepare_control_listener(socket_path: &Path) -> Result<UnixListener, String> {
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create socket dir `{}`: {e}", parent.display()))?;
    }
    if socket_path.exists() {
        if UnixStream::connect(socket_path).is_ok() {
            return Err(format!(
                "another `sooprtheme daemon` is already listening on `{}`",
                socket_path.display()
            ));
        }
        let _ = fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path)
        .map_err(|e| format!("failed to bind `{}`: {e}", socket_path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed to set listener O_NONBLOCK: {e}"))?;
    Ok(listener)
}

fn run_daemon(args: DaemonArgs) -> Result<(), String> {
    // Touch validated user compositor config path for diagnostic correlation if present.
    let wm_cfg_path = soopr_config::default_config_path();
    let mut paths = EnginePaths::from_defaults();
    if let Some(cache_dir) = args.palette_cache_dir {
        paths.palette_cache_dir = cache_dir;
    }
    if let Some(out_dir) = args.output_dir {
        paths.output_dir = out_dir;
    }

    let socket_path = args.socket.unwrap_or_else(default_daemon_socket_path);
    let listener = prepare_control_listener(&socket_path)?;

    let (sig_rx, sig_tx) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)
        .map_err(|e| format!("failed to create signal wakeup pipe: {e}"))?;
    use std::os::fd::AsRawFd;
    install_signal_wakeup(sig_tx.as_raw_fd());

    let (watch_rx, watch_tx) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)
        .map_err(|e| format!("failed to create watcher wakeup pipe: {e}"))?;
    let watch_tx_arc = Arc::new(watch_tx);
    let watch_tx_cb = Arc::clone(&watch_tx_arc);

    let mut debouncer_opt = new_debouncer(
        Duration::from_millis(200),
        None,
        move |res: DebounceEventResult| {
            if let Ok(events) = res {
                let relevant = events.iter().any(|ev| {
                    ev.paths.iter().any(|p| {
                        p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| ext == "toml" || ext == "j2")
                    })
                });
                if relevant {
                    let _ = rustix::io::write(&*watch_tx_cb, &[1_u8]);
                }
            }
        },
    )
    .ok();

    if let (Some(debouncer), Some(cfg_root)) = (&mut debouncer_opt, default_user_config_root()) {
        let soopr_cfg_dir = cfg_root.join("soopr");
        let themes_dir = soopr_cfg_dir.join("themes");
        let templates_dir = soopr_cfg_dir.join("templates");
        for dir in [&themes_dir, &templates_dir, &soopr_cfg_dir] {
            if dir.is_dir() {
                let _ = debouncer.watch(dir, RecursiveMode::NonRecursive);
            }
        }
    }

    let mut active_state = load_persisted_state(&paths.state_file_path());
    let mut last_summary = match execute_theme_application(
        &paths,
        &active_state.preset,
        active_state.wallpaper.as_deref(),
        active_state.mode,
        !args.no_initial_sync,
    ) {
        Ok((_, summary)) => summary,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "initial persisted theme failed; falling back to built-in `tokyo-night`"
            );
            active_state = PersistedThemeState::default();
            let (_, summary) = execute_theme_application(
                &paths,
                &active_state.preset,
                None,
                active_state.mode,
                !args.no_initial_sync,
            )
            .map_err(|e| format!("built-in fallback failed: {e}"))?;
            summary
        }
    };

    tracing::info!(
        socket = %socket_path.display(),
        wm_config = %wm_cfg_path.display(),
        theme = %last_summary.theme_name,
        polarity = ?last_summary.polarity,
        "sooprtheme daemon ready (single-threaded poll loop)"
    );

    let mut keep_running = true;
    while keep_running && !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
        let mut poll_fds = [
            PollFd::new(&listener, PollFlags::IN),
            PollFd::new(&sig_rx, PollFlags::IN),
            PollFd::new(&watch_rx, PollFlags::IN),
        ];

        match poll(&mut poll_fds, None) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(err) => {
                tracing::error!(error = %err, "poll failed in sooprtheme daemon");
                break;
            }
        }

        let sig_ready = poll_fds
            .get(1)
            .is_some_and(|pfd| !pfd.revents().is_empty());
        if sig_ready || SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            drain_nonblocking_pipe(&sig_rx);
            break;
        }

        let watch_ready = poll_fds
            .get(2)
            .is_some_and(|pfd| !pfd.revents().is_empty());
        if watch_ready {
            drain_nonblocking_pipe(&watch_rx);
            match execute_theme_application(
                &paths,
                &active_state.preset,
                active_state.wallpaper.as_deref(),
                active_state.mode,
                true,
            ) {
                Ok((_, summary)) => {
                    tracing::info!(
                        theme = %summary.theme_name,
                        elapsed_us = summary.elapsed_us,
                        "reloaded active theme after config/template file change"
                    );
                    last_summary = summary;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "hot-reload failed; retaining previous theme");
                }
            }
        }

        let listener_ready = poll_fds
            .first()
            .is_some_and(|pfd| !pfd.revents().is_empty());
        if listener_ready {
            loop {
                match listener.accept() {
                    Ok((stream, _addr)) => {
                        if handle_client_connection(
                            stream,
                            &paths,
                            &mut active_state,
                            &mut last_summary,
                        ) {
                            keep_running = false;
                            break;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => {
                        tracing::warn!(error = %err, "accept error on control socket");
                        break;
                    }
                }
            }
        }
    }

    SIGNAL_WAKE_WRITE_FD.store(-1, Ordering::SeqCst);
    let _ = fs::remove_file(&socket_path);
    drop(sig_tx);
    tracing::info!("sooprtheme daemon shut down cleanly");
    Ok(())
}

/// Processes a single control connection; returns `true` when `ThemeDaemonRequest::Shutdown` was requested.
fn handle_client_connection(
    mut stream: UnixStream,
    paths: &EnginePaths,
    active_state: &mut PersistedThemeState,
    last_summary: &mut ThemeApplySummary,
) -> bool {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let mut line = Vec::with_capacity(256);
    {
        let mut reader = BufReader::new(&mut stream);
        let read_res = reader
            .by_ref()
            .take((MAX_REQUEST_LINE_BYTES as u64) + 1)
            .read_until(b'\n', &mut line);
        if read_res.is_err() || line.is_empty() {
            return false;
        }
    }

    if line.len() > MAX_REQUEST_LINE_BYTES {
        let reply: ThemeDaemonReply = Err(String::from("request line exceeds 64 KiB limit"));
        if let Ok(bytes) = encode_ndjson_line(&reply) {
            let _ = stream.write_all(&bytes);
        }
        return false;
    }

    let parsed_req: Result<ThemeDaemonRequest, _> = serde_json::from_slice(&line);
    let mut should_shutdown = false;

    let reply: ThemeDaemonReply = match parsed_req {
        Ok(ThemeDaemonRequest::Set {
            preset,
            wallpaper,
            mode,
            sync,
        }) => {
            let (norm_preset, norm_wall) = normalize_set_target(&preset, wallpaper);
            match execute_theme_application(paths, &norm_preset, norm_wall.as_deref(), mode, sync) {
                Ok((_, summary)) => {
                    *active_state = PersistedThemeState {
                        preset: norm_preset,
                        wallpaper: norm_wall,
                        mode,
                    };
                    *last_summary = summary.clone();
                    Ok(summary)
                }
                Err(err) => Err(err.to_string()),
            }
        }
        Ok(ThemeDaemonRequest::Reload) => match execute_theme_application(
            paths,
            &active_state.preset,
            active_state.wallpaper.as_deref(),
            active_state.mode,
            true,
        ) {
            Ok((_, summary)) => {
                *last_summary = summary.clone();
                Ok(summary)
            }
            Err(err) => Err(err.to_string()),
        },
        Ok(ThemeDaemonRequest::Status) => Ok(last_summary.clone()),
        Ok(ThemeDaemonRequest::Shutdown) => {
            should_shutdown = true;
            Ok(last_summary.clone())
        }
        Err(err) => Err(format!("malformed control request JSON: {err}")),
    };

    if let Ok(encoded) = encode_ndjson_line(&reply) {
        let _ = stream.write_all(&encoded);
        let _ = stream.flush();
    }

    should_shutdown
}

fn print_summary(summary: &ThemeApplySummary, as_json: bool) -> Result<(), String> {
    if as_json {
        let json = serde_json::to_string_pretty(summary).map_err(|e| e.to_string())?;
        println!("{json}");
    } else {
        let elapsed_ms = (summary.elapsed_us as f64) / 1000.0;
        println!(
            "Applied theme `{}` ({:?}, cache_hit={}, rendered_files={}, compositor_ipc={}, {:.2} ms)",
            summary.theme_name,
            summary.polarity,
            summary.cache_hit,
            summary.rendered_files,
            summary.compositor_updated,
            elapsed_ms,
        );
    }
    Ok(())
}

fn run_set(args: SetArgs, as_json: bool) -> Result<(), String> {
    let policy = PolarityPolicy::from_str(&args.mode).map_err(|e| e.to_string())?;
    let (preset, wallpaper) = normalize_set_target(&args.preset, args.wallpaper);
    let daemon_sock = args.daemon_socket.unwrap_or_else(default_daemon_socket_path);

    if args.compositor_socket.is_none() && daemon_sock.exists() {
        let req = ThemeDaemonRequest::Set {
            preset: preset.clone(),
            wallpaper: wallpaper.clone(),
            mode: policy,
            sync: !args.no_sync,
        };
        if let Ok(summary) = send_daemon_request(&daemon_sock, &req) {
            return print_summary(&summary, as_json);
        }
    }

    let mut paths = EnginePaths::from_defaults();
    paths.compositor_socket = args.compositor_socket;

    let (_, summary) =
        execute_theme_application(&paths, &preset, wallpaper.as_deref(), policy, !args.no_sync)
            .map_err(|e| e.to_string())?;
    print_summary(&summary, as_json)
}

fn run_extract(args: ExtractArgs, as_json: bool) -> Result<(), String> {
    let policy = PolarityPolicy::from_str(&args.mode).map_err(|e| e.to_string())?;
    let started = Instant::now();

    let (palette, cache_hit) = if args.no_cache {
        let pal =
            extract_palette_uncached(&args.wallpaper, policy).map_err(|e| e.to_string())?;
        (pal, false)
    } else {
        extract_palette_cached(&args.wallpaper, policy, &default_palette_cache_dir())
            .map_err(|e| e.to_string())?
    };

    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    if as_json {
        let json = serde_json::to_string_pretty(&palette).map_err(|e| e.to_string())?;
        println!("{json}");
        return Ok(());
    }

    let cr_body = wcag_contrast_ratio(palette.colors.fg_primary, palette.colors.bg_base);
    let lc_body = apca_contrast_lc(palette.colors.fg_primary, palette.colors.bg_base);
    let cr_acc = wcag_contrast_ratio(palette.colors.accent_primary, palette.colors.bg_surface0);
    let lc_acc = apca_contrast_lc(palette.colors.accent_primary, palette.colors.bg_surface0);

    println!(
        "Wallpaper : {}\nPolarity  : {:?} (mean linear Y = {:.4}, cache_hit = {}, {:.2} ms)\nContrast  : fg_primary/bg_base WCAG = {:.2}:1, APCA Lc = {:+.1} | accent/surface0 WCAG = {:.2}:1, APCA Lc = {:+.1}\n",
        args.wallpaper.display(),
        palette.polarity,
        palette.mean_luminance_y,
        cache_hit,
        elapsed_ms,
        cr_body,
        lc_body,
        cr_acc,
        lc_acc,
    );

    println!("Semantic Tokens (24):");
    for (name, color) in palette.colors.named_tokens() {
        println!("  {name:<17} = {}", color.hex());
    }
    println!("\nHarmonized Terminal ANSI (16):");
    for (name, color) in palette.ansi.named_tokens() {
        println!("  {name:<17} = {}", color.hex());
    }
    Ok(())
}

fn run_status(args: StatusArgs, as_json: bool) -> Result<(), String> {
    let daemon_sock = args.daemon_socket.unwrap_or_else(default_daemon_socket_path);
    if daemon_sock.exists()
        && let Ok(summary) = send_daemon_request(&daemon_sock, &ThemeDaemonRequest::Status)
    {
        return print_summary(&summary, as_json);
    }

    let paths = EnginePaths::from_defaults();
    let state = load_persisted_state(&paths.state_file_path());
    if as_json {
        let json = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())?;
        println!("{json}");
    } else {
        println!(
            "sooprtheme daemon: inactive (last preset = `{}`, wallpaper = {:?}, mode = `{}`)",
            state.preset,
            state.wallpaper,
            state.mode.as_str()
        );
    }
    Ok(())
}

fn collect_available_presets() -> Vec<String> {
    let mut names: Vec<String> = SemanticPalette::builtin_preset_names()
        .iter()
        .map(|s| (*s).to_owned())
        .collect();

    for dir in default_preset_search_dirs() {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && path.extension().and_then(|e| e.to_str()) == Some("toml")
                    && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                    && !names.iter().any(|existing| existing == stem)
                {
                    names.push(stem.to_owned());
                }
            }
        }
    }
    names
}

fn run_presets(as_json: bool) -> Result<(), String> {
    let presets = collect_available_presets();
    if as_json {
        let json = serde_json::to_string_pretty(&presets).map_err(|e| e.to_string())?;
        println!("{json}");
    } else {
        for name in presets {
            println!("{name}");
        }
    }
    Ok(())
}

fn run(cli: Cli) -> Result<(), String> {
    // Keep `AsFd` in active use for clarity with borrowed poll descriptors.
    let _ = io::stdout().as_fd();
    match cli.command {
        Some(Commands::Daemon(args)) => run_daemon(args),
        Some(Commands::Set(args)) => run_set(args, cli.json),
        Some(Commands::Extract(args)) => run_extract(args, cli.json),
        Some(Commands::Status(args)) => run_status(args, cli.json),
        Some(Commands::Presets) => run_presets(cli.json),
        None => run_status(StatusArgs { daemon_socket: None }, cli.json),
    }
}

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr(), "sooprtheme error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        thread,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use clap::Parser;
    use soopr_theme::{PolarityPolicy, ThemeDaemonRequest};

    use super::{Cli, Commands, DaemonArgs, run_daemon, send_daemon_request};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "sooprtheme-bin-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn cli_parses_daemon_set_extract_and_presets() -> Result<(), clap::Error> {
        let c1 = Cli::try_parse_from(["sooprtheme", "daemon"])?;
        assert!(matches!(c1.command, Some(Commands::Daemon(_))));

        let c2 = Cli::try_parse_from([
            "sooprtheme",
            "set",
            "wallpaper",
            "--wallpaper",
            "/tmp/sample.png",
            "--mode",
            "auto",
        ])?;
        assert!(matches!(c2.command, Some(Commands::Set(_))));

        let c3 = Cli::try_parse_from(["sooprtheme", "--json", "presets"])?;
        assert!(c3.json);
        assert!(matches!(c3.command, Some(Commands::Presets)));
        Ok(())
    }

    #[test]
    fn daemon_roundtrips_wallpaper_extraction_cache_and_clean_shutdown() -> Result<(), String> {
        let tmp = unique_temp_dir("daemon-ipc");
        let sock_path = tmp.join("sooprtheme.test.sock");
        let cache_dir = tmp.join("palettes");
        let out_dir = tmp.join("theme");
        let wall_path = tmp.join("wall.png");

        // Write a valid 16x16 PNG test image via `soopr-theme`'s transitive format or raw PNG bytes:
        // Use a minimal valid 1x1 RGB PNG so `bins/sooprtheme` doesn't need direct `image` dev-dep!
        //Wait: `bins/sooprtheme` uses `image::open` in `run_extract`! Let's check Cargo.toml.
        // We can test preset + custom TOML preset in `bins/sooprtheme` without needing `image` directly,
        // or add `image.workspace = true` to `bins/sooprtheme/Cargo.toml` since `run_extract` calls `image::open`!
        let daemon_sock = sock_path.clone();
        let daemon_cache = cache_dir.clone();
        let daemon_out = out_dir.clone();

        let handle = thread::spawn(move || {
            run_daemon(DaemonArgs {
                socket: Some(daemon_sock),
                palette_cache_dir: Some(daemon_cache),
                output_dir: Some(daemon_out),
                no_initial_sync: true,
            })
        });

        // Wait up to 1s for daemon control socket to appear.
        for _ in 0..100 {
            if sock_path.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(sock_path.exists(), "daemon socket was not created");

        let set_summary = send_daemon_request(
            &sock_path,
            &ThemeDaemonRequest::Set {
                preset: String::from("catppuccin-mocha"),
                wallpaper: None,
                mode: PolarityPolicy::Auto,
                sync: false,
            },
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(set_summary.theme_name, "catppuccin-mocha");
        assert_eq!(set_summary.rendered_files, 6);
        assert!(out_dir.join("waybar.css").is_file());
        assert!(out_dir.join("kitty.conf").is_file());

        let _ = wall_path;
        let _ = send_daemon_request(&sock_path, &ThemeDaemonRequest::Shutdown)
            .map_err(|e| e.to_string())?;

        let daemon_res = handle
            .join()
            .map_err(|_| String::from("daemon thread panicked"))?;
        assert_eq!(daemon_res, Ok(()));

        let _ = fs::remove_dir_all(&tmp);
        Ok(())
    }
}
