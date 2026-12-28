#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod media;
mod playback;
mod signin;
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
use soopr_config::BarPolarityPolicy;
use soopr_ipc::{MAX_REQUEST_LINE_BYTES, encode_ndjson_line};
use soopr_theme::{
    BarPolarity, PolarityPolicy, SemanticPalette, ThemeApplySummary, ThemeDaemonReply,
    ThemeDaemonRequest, ThemeError, apca_contrast_lc, atomic_write_file,
    default_daemon_socket_path, default_palette_cache_dir, default_preset_search_dirs,
    default_template_search_dirs, default_theme_output_dir, default_user_config_root,
    default_wallpaper_search_dirs, discover_bundled_wallpapers, orchestrate_live_sync,
    resolve_default_bundled_wallpaper, resolve_wallpaper_reference, sample_wallpaper_bar_alpha_for,
    template::render_panel_templates, wcag_contrast_ratio,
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
    /// Run the session theme daemon and manage active wallpaper playback.
    Daemon(DaemonArgs),
    /// Apply a curated preset or extract a dynamic perceptual theme from a wallpaper.
    #[command(visible_alias = "apply")]
    Set(SetArgs),
    /// Reapply active settings without changing the wallpaper or polarity policies.
    Reload {
        /// Prepare the saved theme and panel before session autostart.
        #[arg(long)]
        no_sync: bool,
    },
    /// Extract and inspect the 24 semantic tokens + 16 ANSI colors + WCAG/APCA scores without modifying desktop state.
    Extract(ExtractArgs),
    /// Query the active theme state from the running daemon or cached state file.
    Status(StatusArgs),
    /// List available curated theme presets (built-in and `~/.config/soopr/themes/*.toml`).
    Presets,
    /// List discovered bundled and user wallpapers (`assets/wallpaper/`, `/usr/local/share/soopr/wallpapers/`, `~/.config/soopr/wallpapers/`).
    Wallpapers,
    /// Validate media and emit a single PNG preview on stdout.
    Thumbnail { path: PathBuf },
    /// Publish or remove the sign-in wallpaper using the saved preference.
    SigninSync,
    #[command(hide = true)]
    SigninFrames { path: PathBuf, speed: f64 },
    /// Change the wallpaper and refresh the active theme, or restore both at login.
    Wallpaper { path: Option<PathBuf> },
    /// Cycle to the next curated theme preset or bundled wallpaper (`--wallpaper`) and synchronize all active desktop clients.
    Cycle(CycleArgs),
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

    /// Publish the saved desktop palette immediately, leaving wallpaper to the session launcher.
    #[arg(long, conflicts_with = "no_initial_sync")]
    defer_wallpaper: bool,
}

#[derive(Debug, Args)]
struct SetArgs {
    /// Preset name (`dark`, `light`, `catppuccin-mocha`, `catppuccin-latte`), `wallpaper`, or an image path.
    preset: String,

    /// Local wallpaper image, animation or video.
    #[arg(long = "wallpaper", short = 'w')]
    wallpaper: Option<PathBuf>,

    /// Polarity for custom themes and image extraction. Official presets have fixed polarity.
    #[arg(long = "mode", short = 'm', default_value = "auto")]
    mode: String,

    /// Top-bar polarity policy (`theme` or `dark`); overrides `[theme].bar_polarity` in `soopr.toml`.
    #[arg(long = "bar-polarity")]
    bar_polarity: Option<String>,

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
    /// Local wallpaper media. Moving sources use representative opening frames.
    wallpaper: PathBuf,

    /// Polarity policy (`auto`, `dark`, or `light`).
    #[arg(long = "mode", short = 'm', default_value = "auto")]
    mode: String,

    /// Top-bar polarity policy (`theme` or `dark`).
    #[arg(long = "bar-polarity")]
    bar_polarity: Option<String>,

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

#[derive(Debug, Args)]
struct CycleArgs {
    /// Cycle images while retaining the active preset and polarity policies.
    #[arg(long = "wallpaper", short = 'w')]
    wallpaper: bool,

    /// Cycle backwards to the previous wallpaper or curated preset.
    #[arg(long = "prev")]
    prev: bool,

    /// Render templates without signaling active desktop apps.
    #[arg(long = "no-sync")]
    no_sync: bool,

    /// Override `sooprtheme` daemon socket.
    #[arg(long = "daemon-socket")]
    daemon_socket: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct PersistedThemeState {
    #[serde(skip_serializing_if = "Option::is_none")]
    poster: Option<PathBuf>,
    moving: bool,
    wallpaper_speed: f64,
    preset: String,
    wallpaper: Option<PathBuf>,
    mode: PolarityPolicy,
    bar_polarity: Option<BarPolarity>,
}

impl Default for PersistedThemeState {
    fn default() -> Self {
        Self {
            poster: None,
            moving: false,
            wallpaper_speed: 1.,
            preset: String::from("dark"),
            wallpaper: None,
            mode: PolarityPolicy::Auto,
            bar_polarity: None,
        }
    }
}

fn default_cycle_presets() -> Vec<String> {
    SemanticPalette::curated_cycle_preset_names()
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

fn load_wm_theme_settings() -> soopr_config::ThemeConfig {
    soopr_config::load_and_validate_config(&soopr_config::default_config_path())
        .map(|validated| validated.config.theme.clone())
        .unwrap_or_default()
}

const fn bar_policy(policy: BarPolarityPolicy) -> BarPolarity {
    match policy {
        BarPolarityPolicy::Theme => BarPolarity::Theme,
        BarPolarityPolicy::Dark => BarPolarity::Dark,
    }
}

const fn resolve_effective_bar_polarity(
    explicit: Option<BarPolarity>,
    preset_bp: BarPolarity,
    configured_bp: BarPolarity,
) -> BarPolarity {
    if let Some(bp) = explicit {
        return bp;
    }
    if matches!(preset_bp, BarPolarity::Dark) {
        return BarPolarity::Dark;
    }
    configured_bp
}

struct EnginePaths {
    playback: Option<std::cell::RefCell<Option<playback::Player>>>,
    palette_cache_dir: PathBuf,
    output_dir: PathBuf,
    preset_dirs: Vec<PathBuf>,
    template_dirs: Vec<PathBuf>,
    compositor_socket: Option<PathBuf>,
}

impl EnginePaths {
    fn from_defaults() -> Self {
        Self {
            playback: None,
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

fn normalize_set_target(
    preset_arg: &str,
    explicit_wallpaper: Option<PathBuf>,
    state_file: &Path,
) -> (String, Option<PathBuf>) {
    let wall_dirs = default_wallpaper_search_dirs();
    // Direct image paths and legacy selectors keep the active adaptive polarity.
    let image_selector =
        preset_arg.eq_ignore_ascii_case("wallpaper") || preset_arg.eq_ignore_ascii_case("auto");
    let image_preset = || {
        let preset = read_state(state_file)
            .map_or_else(|| load_wm_theme_settings().preset, |state| state.preset);
        if SemanticPalette::adaptive_policy(&preset).is_some() {
            preset
        } else {
            String::from("wallpaper")
        }
    };
    if let Some(wall) = explicit_wallpaper {
        let resolved = if wall.is_absolute() || wall.components().count() > 1 || wall.is_file() {
            wall
        } else {
            resolve_wallpaper_reference(&wall, &wall_dirs).unwrap_or(wall)
        };
        return (
            if image_selector {
                image_preset()
            } else {
                preset_arg.to_owned()
            },
            Some(canonicalize_if_exists(&resolved)),
        );
    }
    if image_selector {
        let persisted_wall = read_state(state_file)
            .and_then(|st| st.wallpaper)
            .and_then(|saved| resolve_wallpaper_reference(&saved, &wall_dirs));
        let chosen = persisted_wall.or_else(resolve_default_bundled_wallpaper);
        return (image_preset(), chosen.map(|p| canonicalize_if_exists(&p)));
    }
    let candidate_path = Path::new(preset_arg);
    if candidate_path.is_file() {
        return (image_preset(), Some(canonicalize_if_exists(candidate_path)));
    }
    if candidate_path.extension().is_some()
        && let Some(resolved) = resolve_wallpaper_reference(candidate_path, &wall_dirs)
    {
        return (image_preset(), Some(canonicalize_if_exists(&resolved)));
    }
    (preset_arg.to_owned(), None)
}

#[derive(Clone, Copy, PartialEq)]
enum SyncMode {
    CacheOnly,
    Refresh,
    Apply,
}

impl SyncMode {
    const fn for_set(sync: bool) -> Self {
        if sync { Self::Apply } else { Self::CacheOnly }
    }
}

fn execute_theme_application(
    paths: &EnginePaths,
    preset: &str,
    wallpaper: Option<&Path>,
    mode: PolarityPolicy,
    explicit_bar_polarity: Option<BarPolarity>,
    sync: SyncMode,
) -> Result<(SemanticPalette, ThemeApplySummary), ThemeError> {
    let started = Instant::now();
    let config = soopr_config::load_and_validate_config(&soopr_config::default_config_path())
        .map(|validated| validated.config)
        .unwrap_or_default();
    let theme = &config.theme;
    let configured_bar_polarity = bar_policy(theme.bar_polarity);

    let adaptive = SemanticPalette::adaptive_policy(preset);
    let extract = matches!(preset, "wallpaper" | "auto");
    let mut fixed = if adaptive.is_none() && !extract {
        Some(SemanticPalette::load_preset(
            preset,
            &paths.preset_dirs,
            mode,
        )?)
    } else {
        None
    };
    let effective_wallpaper = wallpaper
        .map(Path::to_owned)
        .or_else(|| {
            fixed
                .as_ref()?
                .wallpapers
                .first()
                .map(PathBuf::from)
                .filter(|p| p.is_file())
        })
        .or_else(|| {
            read_state(&paths.state_file_path())?
                .wallpaper
                .filter(|p| p.is_file())
        })
        .or_else(|| {
            (adaptive.is_some() || extract)
                .then(resolve_default_bundled_wallpaper)
                .flatten()
        });
    let media = effective_wallpaper
        .as_deref()
        .map(|path| media::prepare(path, &paths.palette_cache_dir))
        .transpose()?;
    let poster = media.as_ref().map(|m| m.poster.as_path());
    let (mut palette, cache_hit) = if let Some(policy) = adaptive {
        let pal = media.as_ref().map_or_else(
            || SemanticPalette::adaptive(None, policy),
            |m| SemanticPalette::adaptive_sample(&m.sample, policy),
        );
        (pal, false)
    } else if let Some(mut pal) = fixed.take() {
        let bp = resolve_effective_bar_polarity(
            explicit_bar_polarity,
            pal.bar_polarity,
            configured_bar_polarity,
        );
        pal.bar_polarity = bp;
        let top = if let Some(m) = &media
            && m.motion.is_some()
        {
            Some(soopr_theme::sample_top_strip_luminance(&m.sample))
        } else {
            poster
                .map(|p| {
                    sample_wallpaper_bar_alpha_for(
                        p,
                        pal.effective_bar_polarity(),
                        pal.effective_bar_bg_rgb(),
                    )
                })
                .transpose()?
                .map(|v| v.0)
        };
        pal.set_bar_polarity(bp, top);
        (pal, true)
    } else {
        media
            .as_ref()
            .ok_or_else(|| media::error("No wallpaper"))?
            .extract(mode, &paths.palette_cache_dir, false)?
    };
    if adaptive.is_some() || extract {
        palette.set_bar_polarity(
            explicit_bar_polarity.unwrap_or(configured_bar_polarity),
            Some(palette.top_luminance_y),
        );
    }
    if let Some(path) = &effective_wallpaper {
        palette.wallpapers = vec![path.to_string_lossy().into_owned()];
    }
    // Stage a new client before releasing the old one. The poster also gives
    // the desktop a valid background if the decoder fails later in the stream.
    let wallpaper_applied = if sync == SyncMode::Apply
        && let (Some(path), Some(m)) = (&effective_wallpaper, &media)
    {
        let next = if let Some(motion) = m.motion {
            let owner = paths.playback.as_ref().ok_or_else(|| {
                media::error("Moving wallpapers require the sooprtheme session daemon")
            })?;
            if owner
                .borrow()
                .as_ref()
                .is_some_and(|p| p.path == *path && p.active())
            {
                None
            } else {
                Some(playback::Player::start(
                    path,
                    motion,
                    m.size,
                    theme.wallpaper_speed,
                )?)
            }
        } else {
            None
        };
        if !soopr_theme::sync_wallpaper_awww(&m.poster) {
            return Err(media::error("Wallpaper daemon did not confirm the image"));
        }
        if (m.motion.is_none() || next.is_some())
            && let Some(owner) = &paths.playback
        {
            owner.replace(next);
        }
        Some(true)
    } else {
        None
    };

    palette.set_surface_style(&theme.surface_style, theme.glass_opacity);
    if let Some(size) = theme.cursor_size {
        palette.gtk.cursor_size = size;
    }
    let left = config.appearance.bar_position == soopr_config::BarPosition::Left;
    let motion_scale = if config.animations.enabled {
        config.animations.duration_scale
    } else {
        0.
    };
    let rendered = render_panel_templates(
        &palette,
        poster,
        &paths.template_dirs,
        &paths.output_dir,
        left,
        motion_scale,
    )?;

    let mut center_changed = false;
    if paths.output_dir == default_theme_output_dir()
        && let Some(root) = default_user_config_root()
    {
        soopr_theme::waybar::sync_waybar(&root.join("waybar"), left)?;
        match soopr_theme::waybar::sync_swaync(&root.join("swaync"), left, motion_scale) {
            Ok(changed) => center_changed = changed,
            Err(error) => tracing::warn!(%error, "Could not update SwayNC positioning"),
        }
        soopr_theme::sync::sync_gtk3_files(&root, &paths.output_dir, &palette)?;
    }

    let (compositor_updated, qt_updated) = if sync != SyncMode::CacheOnly {
        let report = orchestrate_live_sync(
            &palette,
            None,
            paths.compositor_socket.as_deref(),
            center_changed,
        );
        if let Some(owner) = &paths.playback
            && let Some(player) = owner.borrow().as_ref()
        {
            player.set_speed(theme.wallpaper_speed);
            player.configure(theme.wallpaper_colors, palette.to_gpu_uniforms().is_dark);
        }
        (report.compositor_updated, report.qt_updated)
    } else {
        (false, false)
    };

    let persisted = PersistedThemeState {
        poster: poster.map(Path::to_owned),
        moving: media.as_ref().is_some_and(|m| m.motion.is_some()),
        wallpaper_speed: theme.wallpaper_speed,
        preset: if adaptive.is_some() {
            palette.name.clone()
        } else {
            preset.to_owned()
        },
        wallpaper: effective_wallpaper,
        mode: match preset {
            "catppuccin-mocha" | "catppuccin-latte" => PolarityPolicy::Auto,
            _ => adaptive.unwrap_or(mode),
        },
        bar_polarity: explicit_bar_polarity,
    };
    persist_state(paths, &persisted)?;

    let elapsed_us = started.elapsed().as_micros().try_into().unwrap_or(u64::MAX);
    let summary = ThemeApplySummary {
        theme_name: palette.name.clone(),
        polarity: palette.polarity,
        bar_polarity: palette.bar_polarity,
        cache_hit,
        elapsed_us,
        rendered_files: rendered.len(),
        compositor_updated,
        qt_updated,
        wallpaper_applied,
        uniforms: palette.to_gpu_uniforms(),
    };

    Ok((palette, summary))
}

fn send_daemon_request(
    socket_path: &Path,
    request: &ThemeDaemonRequest,
) -> Result<ThemeApplySummary, ThemeError> {
    let stream = UnixStream::connect(socket_path).map_err(|e| {
        ThemeError::Ipc(format!(
            "could not connect to sooprtheme daemon `{}`: {e}",
            socket_path.display()
        ))
    })?;
    exchange_daemon_request(stream, request)
}

fn exchange_daemon_request(
    mut stream: UnixStream,
    request: &ThemeDaemonRequest,
) -> Result<ThemeApplySummary, ThemeError> {
    let timeout = if matches!(
        request,
        ThemeDaemonRequest::Set { .. } | ThemeDaemonRequest::Reload
    ) {
        45
    } else {
        5
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(timeout)));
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
            let _ = libc::signal(
                sig as c_int,
                handle_termination_signal as *const () as libc::sighandler_t,
            );
        }
    }
}

fn persist_state(paths: &EnginePaths, state: &PersistedThemeState) -> Result<(), ThemeError> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|err| ThemeError::Io(err.to_string()))?;
    atomic_write_file(&paths.state_file_path(), &bytes)?;
    if paths.output_dir == default_theme_output_dir()
        && let Err(e) = signin::sync(paths, false)
    {
        tracing::warn!(%e,"Sign-in wallpaper unavailable");
    }
    Ok(())
}

fn read_state(path: &Path) -> Option<PersistedThemeState> {
    let mut state: PersistedThemeState = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if let Some(policy) = SemanticPalette::adaptive_policy(&state.preset) {
        state.preset = policy.as_str().to_owned();
        state.mode = policy;
    }
    Some(state)
}

fn load_persisted_state(path: &Path) -> PersistedThemeState {
    read_state(path).unwrap_or_else(|| PersistedThemeState {
        preset: load_wm_theme_settings().preset,
        wallpaper: resolve_default_bundled_wallpaper().map(|p| canonicalize_if_exists(&p)),
        ..Default::default()
    })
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
    // Static themes have no persistent Wayland connection to signal logout.
    // Tie only a compositor-launched daemon to its direct parent.
    let session = std::env::var("SOOPR_SESSION_PID")
        .ok()
        .map(|value| {
            use rustix::process::{Pid, PidfdFlags, getppid, pidfd_open};
            let pid = value
                .parse()
                .ok()
                .and_then(Pid::from_raw)
                .filter(|pid| Some(*pid) == getppid())
                .ok_or("Session compositor exited")?;
            pidfd_open(pid, PidfdFlags::empty()).map_err(|e| e.to_string())
        })
        .transpose()?;
    // Touch validated user compositor config path for diagnostic correlation if present.
    let wm_cfg_path = soopr_config::default_config_path();
    let mut paths = EnginePaths::from_defaults();
    paths.playback = Some(std::cell::RefCell::default());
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

    let mut previous_config = soopr_config::load_and_validate_config(&wm_cfg_path)
        .ok()
        .map(|v| v.config);
    let assets_changed = Arc::new(AtomicBool::new(false));
    let assets = assets_changed.clone();
    let config_path = wm_cfg_path.clone();
    let mut debouncer_opt = new_debouncer(
        Duration::from_millis(200),
        None,
        move |res: DebounceEventResult| {
            if let Ok(events) = res {
                let mut relevant = false;
                for path in events.iter().flat_map(|ev| &ev.paths) {
                    if path
                        .extension()
                        .is_some_and(|ext| ext == "toml" || ext == "j2")
                    {
                        relevant = true;
                        if path != &config_path {
                            assets.store(true, Ordering::Release);
                        }
                    }
                }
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
    let initial_sync = if args.defer_wallpaper {
        SyncMode::Refresh
    } else {
        SyncMode::for_set(!args.no_initial_sync)
    };
    let mut last_summary = match execute_theme_application(
        &paths,
        &active_state.preset,
        active_state.wallpaper.as_deref(),
        active_state.mode,
        active_state.bar_polarity,
        initial_sync,
    ) {
        Ok((_, summary)) => summary,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "initial theme failed; trying a safe wallpaper"
            );
            if matches!(
                err,
                ThemeError::UnknownPreset(_) | ThemeError::PresetParse(_)
            ) {
                active_state = PersistedThemeState::default();
            }
            active_state.wallpaper = Some(
                restore_path(&active_state, &paths.palette_cache_dir).map_err(|e| e.to_string())?,
            );
            let (_, summary) = execute_theme_application(
                &paths,
                &active_state.preset,
                active_state.wallpaper.as_deref(),
                active_state.mode,
                active_state.bar_polarity,
                initial_sync,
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
        "sooprtheme daemon ready"
    );

    let mut poll_fds = vec![
        PollFd::new(&listener, PollFlags::IN),
        PollFd::new(&sig_rx, PollFlags::IN),
        PollFd::new(&watch_rx, PollFlags::IN),
    ];
    if let Some(pidfd) = &session {
        poll_fds.push(PollFd::new(pidfd, PollFlags::IN));
    }

    let mut keep_running = true;
    while keep_running && !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
        match poll(&mut poll_fds, None) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(err) => {
                tracing::error!(error = %err, "poll failed in sooprtheme daemon");
                break;
            }
        }

        if poll_fds.get(3).is_some_and(|fd| !fd.revents().is_empty()) {
            break;
        }
        let sig_ready = poll_fds.get(1).is_some_and(|pfd| !pfd.revents().is_empty());
        if sig_ready || SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            drain_nonblocking_pipe(&sig_rx);
            break;
        }

        let watch_ready = poll_fds.get(2).is_some_and(|pfd| !pfd.revents().is_empty());
        if watch_ready {
            drain_nonblocking_pipe(&watch_rx);
            // A speed edit only changes the media clock. Keep the decoder,
            // palette, CSS and external applications completely undisturbed.
            let assets = assets_changed.swap(false, Ordering::AcqRel);
            let mut speed_only = false;
            if let Ok(validated) = soopr_config::load_and_validate_config(&wm_cfg_path) {
                let current = validated.config;
                let speed = current.theme.wallpaper_speed;
                if let Some(mut old) = previous_config.replace(current.clone()) {
                    Arc::make_mut(&mut old).theme.wallpaper_speed = speed;
                    speed_only = !assets && old == current;
                }
                if speed_only {
                    if let Some(owner) = &paths.playback
                        && let Some(player) = owner.borrow().as_ref()
                    {
                        player.set_speed(speed);
                    }
                    if let Some(mut state) = read_state(&paths.state_file_path())
                        && state.wallpaper_speed != speed
                    {
                        state.wallpaper_speed = speed;
                        if let Err(e) = persist_state(&paths, &state) {
                            tracing::warn!(%e, "Could not publish wallpaper speed");
                        }
                    }
                }
            }
            if !speed_only {
                match execute_theme_application(
                    &paths,
                    &active_state.preset,
                    active_state.wallpaper.as_deref(),
                    active_state.mode,
                    active_state.bar_polarity,
                    SyncMode::Refresh,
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
            bar_polarity,
            sync,
        }) => {
            let (norm_preset, norm_wall) =
                normalize_set_target(&preset, wallpaper, &paths.state_file_path());
            match execute_theme_application(
                paths,
                &norm_preset,
                norm_wall.as_deref(),
                mode,
                bar_polarity,
                SyncMode::for_set(sync),
            ) {
                Ok((_, summary))
                    if sync && norm_wall.is_some() && summary.wallpaper_applied != Some(true) =>
                {
                    Err(String::from(
                        "wallpaper update failed, check awww --namespace wallpaper or swww",
                    ))
                }
                Ok((_, summary)) => {
                    *active_state = load_persisted_state(&paths.state_file_path());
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
            active_state.bar_polarity,
            SyncMode::Refresh,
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

fn write_stdout_line(text: &str) -> Result<(), String> {
    match writeln!(io::stdout(), "{text}") {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

fn print_summary(summary: &ThemeApplySummary, as_json: bool) -> Result<(), String> {
    if as_json {
        let json = serde_json::to_string_pretty(summary).map_err(|e| e.to_string())?;
        write_stdout_line(&json)?;
    } else {
        let elapsed_ms = (summary.elapsed_us as f64) / 1000.0;
        write_stdout_line(&format!(
            "Applied theme `{}` ({:?}, bar_polarity={}, cache_hit={}, rendered_files={}, compositor_ipc={}, {:.2} ms)",
            summary.theme_name,
            summary.polarity,
            summary.bar_polarity.as_str(),
            summary.cache_hit,
            summary.rendered_files,
            summary.compositor_updated,
            elapsed_ms,
        ))?;
    }
    Ok(())
}

fn parse_optional_bar_polarity(raw: Option<&str>) -> Result<Option<BarPolarity>, String> {
    match raw {
        Some(val) => BarPolarity::from_str(val)
            .map(Some)
            .map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

fn run_set(args: SetArgs, as_json: bool) -> Result<(), String> {
    let policy = PolarityPolicy::from_str(&args.mode).map_err(|e| e.to_string())?;
    let explicit_bar_pol = parse_optional_bar_polarity(args.bar_polarity.as_deref())?;
    let requested_wallpaper = args.wallpaper.is_some() && !args.no_sync;
    let finish = |summary: &ThemeApplySummary| {
        if requested_wallpaper && summary.wallpaper_applied != Some(true) {
            return Err(String::from(
                "wallpaper update failed, check the wallpaper daemon and namespace",
            ));
        }
        print_summary(summary, as_json)
    };
    let mut paths = EnginePaths::from_defaults();
    let (preset, wallpaper) =
        normalize_set_target(&args.preset, args.wallpaper, &paths.state_file_path());
    let daemon_sock = args
        .daemon_socket
        .unwrap_or_else(default_daemon_socket_path);

    if args.compositor_socket.is_none()
        && let Ok(stream) = UnixStream::connect(&daemon_sock)
    {
        let req = ThemeDaemonRequest::Set {
            preset,
            wallpaper,
            mode: policy,
            bar_polarity: explicit_bar_pol,
            sync: !args.no_sync,
        };
        // Once connected, replaying a timed-out Set locally can race the daemon.
        let summary = exchange_daemon_request(stream, &req).map_err(|err| err.to_string())?;
        return finish(&summary);
    }

    paths.compositor_socket = args.compositor_socket;

    let (_, summary) = execute_theme_application(
        &paths,
        &preset,
        wallpaper.as_deref(),
        policy,
        explicit_bar_pol,
        SyncMode::for_set(!args.no_sync),
    )
    .map_err(|e| e.to_string())?;
    finish(&summary)
}

fn run_extract(args: ExtractArgs, as_json: bool) -> Result<(), String> {
    let policy = PolarityPolicy::from_str(&args.mode).map_err(|e| e.to_string())?;
    let explicit_bar_pol = parse_optional_bar_polarity(args.bar_polarity.as_deref())?;
    let configured_bar_pol = bar_policy(load_wm_theme_settings().bar_polarity);
    let effective_bar_pol = explicit_bar_pol.unwrap_or(configured_bar_pol);

    let started = Instant::now();
    let wall_path = resolve_wallpaper_reference(&args.wallpaper, &default_wallpaper_search_dirs())
        .unwrap_or_else(|| args.wallpaper.clone());

    let original = wall_path;
    let cache = default_palette_cache_dir();
    let media = media::prepare(&original, &cache).map_err(|e| e.to_string())?;
    let (mut palette, cache_hit) = media
        .extract(policy, &cache, args.no_cache)
        .map_err(|e| e.to_string())?;
    palette.wallpapers = vec![original.to_string_lossy().into_owned()];
    palette.set_bar_polarity(effective_bar_pol, Some(palette.top_luminance_y));

    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    if as_json {
        let json = serde_json::to_string_pretty(&palette).map_err(|e| e.to_string())?;
        return write_stdout_line(&json);
    }

    let cr_body = wcag_contrast_ratio(palette.colors.fg_primary, palette.colors.bg_base);
    let lc_body = apca_contrast_lc(palette.colors.fg_primary, palette.colors.bg_base);
    let cr_acc = wcag_contrast_ratio(palette.colors.accent_primary, palette.colors.bg_surface0);
    let lc_acc = apca_contrast_lc(palette.colors.accent_primary, palette.colors.bg_surface0);

    write_stdout_line(&format!(
        "Wallpaper : {}\nPolarity  : {:?} (bar_polarity = `{}`, mean linear Y = {:.4}, top P90 Y = {:.4}, bar_bg_alpha = {:.3}, cache_hit = {}, {:.2} ms)\nContrast  : fg_primary/bg_base WCAG = {:.2}:1, APCA Lc = {:+.1} | accent/surface0 WCAG = {:.2}:1, APCA Lc = {:+.1}\n",
        original.display(),
        palette.polarity,
        palette.bar_polarity.as_str(),
        palette.mean_luminance_y,
        palette.top_luminance_y,
        palette.bar_bg_alpha,
        cache_hit,
        elapsed_ms,
        cr_body,
        lc_body,
        cr_acc,
        lc_acc,
    ))?;

    write_stdout_line("Semantic Tokens (24):")?;
    for (name, color) in palette.colors.named_tokens() {
        write_stdout_line(&format!("  {name:<17} = {}", color.hex()))?;
    }
    write_stdout_line("\nHarmonized Terminal ANSI (16):")?;
    for (name, color) in palette.ansi.named_tokens() {
        write_stdout_line(&format!("  {name:<17} = {}", color.hex()))?;
    }
    Ok(())
}

fn run_reload(as_json: bool, no_sync: bool) -> Result<(), String> {
    let summary = if !no_sync && let Ok(stream) = UnixStream::connect(default_daemon_socket_path())
    {
        exchange_daemon_request(stream, &ThemeDaemonRequest::Reload)
    } else {
        let paths = EnginePaths::from_defaults();
        let state = load_persisted_state(&paths.state_file_path());
        execute_theme_application(
            &paths,
            &state.preset,
            state.wallpaper.as_deref(),
            state.mode,
            state.bar_polarity,
            if no_sync {
                SyncMode::CacheOnly
            } else {
                SyncMode::Refresh
            },
        )
        .map(|(_, summary)| summary)
    }
    .map_err(|err| err.to_string())?;
    print_summary(&summary, as_json)
}

fn run_status(args: StatusArgs, as_json: bool) -> Result<(), String> {
    let daemon_sock = args
        .daemon_socket
        .unwrap_or_else(default_daemon_socket_path);
    if daemon_sock.exists()
        && let Ok(summary) = send_daemon_request(&daemon_sock, &ThemeDaemonRequest::Status)
    {
        return print_summary(&summary, as_json);
    }

    let paths = EnginePaths::from_defaults();
    let state = load_persisted_state(&paths.state_file_path());
    if as_json {
        let json = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())?;
        write_stdout_line(&json)?;
    } else {
        write_stdout_line(&format!(
            "sooprtheme daemon: inactive (last preset = `{}`, wallpaper = {:?}, mode = `{}`)",
            state.preset,
            state.wallpaper,
            state.mode.as_str()
        ))?;
    }
    Ok(())
}

fn collect_available_presets() -> Vec<String> {
    let mut names = default_cycle_presets();

    if let Some(root) = default_user_config_root() {
        let dir = root.join("soopr/themes");
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && path.extension().and_then(|e| e.to_str()) == Some("toml")
                    && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                    && SemanticPalette::adaptive_policy(stem).is_none()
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
        write_stdout_line(&json)?;
    } else {
        for name in presets {
            write_stdout_line(&name)?;
        }
    }
    Ok(())
}

fn run_wallpapers(as_json: bool) -> Result<(), String> {
    let wallpapers = discover_bundled_wallpapers();
    if as_json {
        let json = serde_json::to_string_pretty(&wallpapers).map_err(|e| e.to_string())?;
        write_stdout_line(&json)?;
    } else {
        for wall in wallpapers {
            write_stdout_line(&wall.to_string_lossy())?;
        }
    }
    Ok(())
}

fn select_next_cycle_preset(
    cycle_list: &[String],
    current_name: &str,
    prev: bool,
) -> Option<String> {
    if cycle_list.is_empty() {
        return None;
    }
    let current_idx = cycle_list
        .iter()
        .position(|p| p.eq_ignore_ascii_case(current_name));
    let next_idx = match current_idx {
        Some(idx) if prev => {
            if idx == 0 {
                cycle_list.len().saturating_sub(1)
            } else {
                idx.saturating_sub(1)
            }
        }
        Some(idx) => (idx + 1) % cycle_list.len(),
        None if prev => cycle_list.len().saturating_sub(1),
        None => 0,
    };
    cycle_list.get(next_idx).cloned()
}

fn wallpaper_selection(state: PersistedThemeState, path: PathBuf) -> SetArgs {
    SetArgs {
        preset: state.preset,
        wallpaper: Some(path),
        mode: state.mode.as_str().to_owned(),
        bar_polarity: state.bar_polarity.map(|bp| bp.as_str().to_owned()),
        no_sync: false,
        compositor_socket: None,
        daemon_socket: None,
    }
}

fn restore_path(state: &PersistedThemeState, cache: &Path) -> Result<PathBuf, ThemeError> {
    if let Some(file) = state.wallpaper.as_ref()
        && media::valid(file)
    {
        return Ok(file.clone());
    }
    for path in discover_bundled_wallpapers() {
        if Some(&path) != state.wallpaper.as_ref() && media::valid(&path) {
            return Ok(path);
        }
    }
    neutral_wallpaper(state, cache)
}

fn neutral_wallpaper(state: &PersistedThemeState, cache: &Path) -> Result<PathBuf, ThemeError> {
    let level = if matches!(state.preset.as_str(), "light" | "catppuccin-latte") {
        255_u8
    } else {
        0
    };
    let path = cache.join(format!("neutral-{level}.png"));
    let mut bytes = io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(8, 8, image::Rgb([level; 3]))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .map_err(media::error)?;
    atomic_write_file(&path, bytes.get_ref())?;
    Ok(path)
}

fn run_wallpaper(path: Option<PathBuf>, as_json: bool) -> Result<(), String> {
    let state = load_persisted_state(&EnginePaths::from_defaults().state_file_path());
    // Autostart has already confirmed daemon output readiness. Put the last
    // prepared poster on screen before opening motion media and sampling it.
    if path.is_none()
        && state.moving
        && let Some(poster) = state.poster.as_deref()
        && poster.is_absolute()
        && poster.is_file()
    {
        let _ = soopr_theme::sync_wallpaper_awww(poster);
    }
    let image = if let Some(file) = path {
        file.canonicalize().map_err(|e| e.to_string())?
    } else {
        restore_path(&state, &default_palette_cache_dir()).map_err(|e| e.to_string())?
    };
    run_set(wallpaper_selection(state, image), as_json)
}

fn run_cycle(args: CycleArgs, as_json: bool) -> Result<(), String> {
    let paths = EnginePaths::from_defaults();
    let persisted = load_persisted_state(&paths.state_file_path());

    if args.wallpaper {
        let wallpapers = discover_bundled_wallpapers();
        if wallpapers.is_empty() {
            return Err(String::from("no bundled or user wallpapers available"));
        }

        let current_idx = persisted.wallpaper.as_ref().and_then(|curr| {
            let curr_canon = canonicalize_if_exists(curr);
            wallpapers.iter().position(|candidate| {
                canonicalize_if_exists(candidate) == curr_canon
                    || (candidate.file_name().is_some()
                        && candidate.file_name() == curr.file_name())
            })
        });

        let next_idx = match current_idx {
            Some(idx) if args.prev => {
                if idx == 0 {
                    wallpapers.len().saturating_sub(1)
                } else {
                    idx.saturating_sub(1)
                }
            }
            Some(idx) => (idx + 1) % wallpapers.len(),
            None => 0,
        };

        let next_wallpaper = (0..wallpapers.len())
            .filter_map(|offset| {
                let step = if args.prev {
                    wallpapers.len() - offset
                } else {
                    offset
                };
                wallpapers.get((next_idx + step) % wallpapers.len())
            })
            .find(|file| media::valid(file))
            .cloned()
            .ok_or_else(|| String::from("no decodable wallpaper available"))?;

        let mut selection = wallpaper_selection(persisted, next_wallpaper);
        selection.no_sync = args.no_sync;
        selection.daemon_socket = args.daemon_socket;
        return run_set(selection, as_json);
    }

    let mut cycle_presets = load_wm_theme_settings().presets;
    if cycle_presets.is_empty() {
        cycle_presets = default_cycle_presets();
    }
    let daemon_sock = args
        .daemon_socket
        .clone()
        .unwrap_or_else(default_daemon_socket_path);

    let current_name = if daemon_sock.exists()
        && let Ok(summary) = send_daemon_request(&daemon_sock, &ThemeDaemonRequest::Status)
    {
        summary.theme_name
    } else {
        persisted.preset
    };

    let next_preset = select_next_cycle_preset(&cycle_presets, &current_name, args.prev)
        .unwrap_or_else(|| String::from("dark"));

    run_set(
        SetArgs {
            preset: next_preset,
            wallpaper: None,
            mode: String::from("auto"),
            bar_polarity: None,
            no_sync: args.no_sync,
            compositor_socket: None,
            daemon_socket: args.daemon_socket,
        },
        as_json,
    )
}

fn run(cli: Cli) -> Result<(), String> {
    // Keep `AsFd` in active use for clarity with borrowed poll descriptors.
    let _ = io::stdout().as_fd();
    match cli.command {
        Some(Commands::Daemon(args)) => run_daemon(args),
        Some(Commands::Set(args)) => run_set(args, cli.json),
        Some(Commands::Reload { no_sync }) => run_reload(cli.json, no_sync),
        Some(Commands::Extract(args)) => run_extract(args, cli.json),
        Some(Commands::Status(args)) => run_status(args, cli.json),
        Some(Commands::Presets) => run_presets(cli.json),
        Some(Commands::Wallpaper { path }) => run_wallpaper(path, cli.json),
        Some(Commands::Wallpapers) => run_wallpapers(cli.json),
        Some(Commands::SigninSync) => {
            signin::sync(&EnginePaths::from_defaults(), true).map_err(|e| e.to_string())
        }
        Some(Commands::SigninFrames { path, speed }) => {
            playback::signin_frames(path, speed).map_err(|e| e.to_string())
        }
        Some(Commands::Thumbnail { path }) => media::thumbnail(&path).map_err(|e| e.to_string()),
        Some(Commands::Cycle(args)) => run_cycle(args, cli.json),
        None => run_status(
            StatusArgs {
                daemon_socket: None,
            },
            cli.json,
        ),
    }
}

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(filter)
        .init();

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
    use soopr_theme::{BarPolarity, PolarityPolicy, ThemeDaemonRequest, ThemePolarity};

    use super::{
        Cli, Commands, DaemonArgs, collect_available_presets, default_cycle_presets, run_daemon,
        select_next_cycle_preset, send_daemon_request,
    };

    pub(super) fn unique_temp_dir(tag: &str) -> PathBuf {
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
    fn moving_wallpaper_uses_opening_colors_across_theme_outputs()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = unique_temp_dir("motion-palette");
        let paths = super::EnginePaths {
            output_dir: root.join("theme"),
            palette_cache_dir: root.join("cache"),
            ..super::EnginePaths::from_defaults()
        };
        let path = root.join("intro.gif");
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(fs::File::create(&path)?);
            for rgb in [
                [0, 0, 0],
                [0, 0, 12],
                [0, 0, 220],
                [20, 40, 245],
                [230, 0, 0],
            ] {
                let [r, g, b] = rgb;
                encoder.encode_frame(image::Frame::from_parts(
                    image::RgbaImage::from_pixel(16, 16, image::Rgba([r, g, b, 255])),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(100, 1),
                ))?;
            }
        }
        for preset in [
            "dark",
            "light",
            "wallpaper",
            "catppuccin-latte",
            "catppuccin-mocha",
        ] {
            let (palette, summary) = super::execute_theme_application(
                &paths,
                preset,
                Some(&path),
                PolarityPolicy::Auto,
                None,
                super::SyncMode::CacheOnly,
            )?;
            let accent = palette.colors.accent_primary;
            if matches!(preset, "dark" | "light") {
                assert!(accent.b > accent.r && accent.b > accent.g);
                assert_eq!(palette.colors.border_active, accent);
            }
            assert_eq!(summary.uniforms, palette.to_gpu_uniforms());
            for css in ["gtk4.css", "waybar.css", "swaync.css"] {
                assert!(
                    fs::read_to_string(paths.output_dir.join(css))?.contains(&accent.hex()),
                    "{preset} {css}"
                );
            }
            let state = super::read_state(&paths.state_file_path()).ok_or("state missing")?;
            assert!(state.moving);
            assert_eq!(state.wallpaper.as_ref(), Some(&path));
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn rejected_wallpaper_leaves_state_and_css_intact() -> Result<(), Box<dyn std::error::Error>> {
        let root = unique_temp_dir("invalid");
        let paths = super::EnginePaths {
            output_dir: root.join("theme"),
            palette_cache_dir: root.join("cache"),
            ..super::EnginePaths::from_defaults()
        };
        let apply = |path: &std::path::Path| {
            super::execute_theme_application(
                &paths,
                "dark",
                Some(path),
                PolarityPolicy::Dark,
                None,
                super::SyncMode::CacheOnly,
            )
        };
        let mut state = super::PersistedThemeState::default();
        for (preset, tone) in [("light", 255), ("catppuccin-mocha", 0)] {
            state.preset = preset.into();
            let safe = super::neutral_wallpaper(&state, &root)?;
            assert!(
                image::open(&safe)?
                    .to_rgb8()
                    .pixels()
                    .all(|p| p.0 == [tone; 3])
            );
            apply(&safe)?;
        }
        let state = fs::read(paths.state_file_path())?;
        let css = fs::read(paths.output_dir.join("gtk4.css"))?;
        for name in [
            "-x.png",
            "report.pdf",
            "readme.md",
            "script.gif",
            "bad.mp4",
            "video.webm",
            "test.webp",
            "fake.jpg",
            "office.docx",
        ] {
            let path = root.join(name);
            fs::write(&path, b"#!/bin/sh\necho not-media")?;
            assert!(apply(&path).is_err());
        }
        assert!(apply(&root.join("missing.png")).is_err());
        assert_eq!(fs::read(paths.state_file_path())?, state);
        assert_eq!(fs::read(paths.output_dir.join("gtk4.css"))?, css);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn cli_parses_daemon_set_extract_presets_and_wallpapers() -> Result<(), clap::Error> {
        let c1 = Cli::try_parse_from(["sooprtheme", "daemon"])?;
        assert!(matches!(c1.command, Some(Commands::Daemon(_))));

        let c2 = Cli::try_parse_from([
            "sooprtheme",
            "set",
            "catppuccin-latte",
            "--bar-polarity",
            "dark",
        ])?;
        assert!(matches!(
            c2.command,
            Some(Commands::Set(ref args)) if args.bar_polarity.as_deref() == Some("dark")
        ));

        let c3 = Cli::try_parse_from(["sooprtheme", "--json", "presets"])?;
        assert!(c3.json);
        assert!(matches!(c3.command, Some(Commands::Presets)));

        let c4 = Cli::try_parse_from(["sooprtheme", "cycle", "--wallpaper"])?;
        assert!(matches!(
            c4.command,
            Some(Commands::Cycle(ref args)) if args.wallpaper
        ));

        let c5 = Cli::try_parse_from(["sooprtheme", "wallpapers"])?;
        assert!(matches!(c5.command, Some(Commands::Wallpapers)));
        Ok(())
    }

    #[test]
    fn wallpaper_selection_preserves_preset_and_resamples_bar()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = unique_temp_dir("wallpaper-selection");
        fs::create_dir_all(&dir)?;
        let paths = super::EnginePaths {
            output_dir: dir.join("theme"),
            ..super::EnginePaths::from_defaults()
        };
        for &preset in super::SemanticPalette::curated_cycle_preset_names() {
            let mut alphas = Vec::new();
            let mut accents = Vec::new();
            for tone in [0_u8, 255] {
                let path = dir.join(format!("-{tone}.png"));
                let rgb = if tone == 0 {
                    [4, 19, 42]
                } else {
                    [255, 221, 235]
                };
                image::RgbImage::from_pixel(80, 80, image::Rgb(rgb)).save(&path)?;
                let args = super::wallpaper_selection(
                    super::PersistedThemeState {
                        preset: preset.into(),
                        mode: if matches!(preset, "dark" | "catppuccin-mocha") {
                            PolarityPolicy::Light
                        } else {
                            PolarityPolicy::Dark
                        },
                        bar_polarity: Some(BarPolarity::Theme),
                        ..Default::default()
                    },
                    path.clone(),
                );
                let (palette, _) = super::execute_theme_application(
                    &paths,
                    &args.preset,
                    args.wallpaper.as_deref(),
                    args.mode.parse()?,
                    super::parse_optional_bar_polarity(args.bar_polarity.as_deref())?,
                    super::SyncMode::CacheOnly,
                )?;
                let saved = super::load_persisted_state(&paths.state_file_path());
                assert_eq!(saved.preset, preset);
                assert_eq!(saved.wallpaper, Some(path));
                assert_eq!(saved.bar_polarity, Some(BarPolarity::Theme));
                assert_eq!(preset, palette.name);
                assert_eq!(
                    palette.to_gpu_uniforms().is_dark,
                    matches!(preset, "dark" | "catppuccin-mocha")
                );
                accents.push(palette.colors.accent_primary);
                if matches!(preset, "dark" | "light") {
                    assert_eq!(saved.mode.as_str(), preset);
                    let css = fs::read_to_string(paths.output_dir.join("gtk4.css"))?;
                    assert!(css.contains(&palette.colors.accent_primary.hex()));
                    let icon = fs::read_to_string(paths.output_dir.join("icons/minimized.svg"))?;
                    assert!(icon.contains(&palette.effective_bar_fg_rgb().hex()));
                }
                alphas.push(palette.bar_bg_alpha);
            }
            assert_ne!(alphas.first(), alphas.last());
            assert_eq!(
                accents.first() != accents.last(),
                matches!(preset, "dark" | "light")
            );
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn legacy_state_and_direct_images_preserve_forced_polarity()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = unique_temp_dir("legacy-state");
        let file = dir.join("state.json");
        let image = dir.join("image.png");
        image::RgbImage::new(8, 8).save(&image)?;
        for (preset, expected) in [
            ("adaptive", "dark"),
            ("rose-pine", "dark"),
            ("light", "light"),
        ] {
            fs::write(
                &file,
                serde_json::to_vec(&serde_json::json!({ "preset": preset }))?,
            )?;
            let state = super::load_persisted_state(&file);
            assert_eq!(state.preset, expected);
            assert_eq!(state.mode.as_str(), expected);
            let (name, path) = super::normalize_set_target(&image.to_string_lossy(), None, &file);
            assert_eq!(name, expected);
            assert_eq!(path.as_ref(), Some(&image));
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn primary_cycle_uses_official_presets() {
        let cycle = default_cycle_presets();
        assert_eq!(cycle, soopr_config::ThemeConfig::default().presets);
        for (prev, next) in [
            ("dark", "light"),
            ("light", "catppuccin-mocha"),
            ("catppuccin-mocha", "catppuccin-latte"),
            ("catppuccin-latte", "dark"),
        ] {
            assert_eq!(
                select_next_cycle_preset(&cycle, prev, false).as_deref(),
                Some(next)
            );
            assert_eq!(
                select_next_cycle_preset(&cycle, next, true).as_deref(),
                Some(prev)
            );
        }

        let all = collect_available_presets();
        assert!(all.starts_with(&cycle));
        assert!(
            !all.iter()
                .any(|p| matches!(p.as_str(), "rose-pine" | "adaptive"))
        );
    }

    #[test]
    fn daemon_roundtrips_presets_gtk34_split_bar_polarity_and_clean_shutdown() -> Result<(), String>
    {
        let tmp = unique_temp_dir("daemon-ipc");
        let sock_path = tmp.join("sooprtheme.test.sock");
        let cache_dir = tmp.join("palettes");
        let out_dir = tmp.join("theme");

        let daemon_sock = sock_path.clone();
        let daemon_cache = cache_dir.clone();
        let daemon_out = out_dir.clone();

        let handle = thread::spawn(move || {
            run_daemon(DaemonArgs {
                socket: Some(daemon_sock),
                palette_cache_dir: Some(daemon_cache),
                output_dir: Some(daemon_out),
                no_initial_sync: true,
                defer_wallpaper: false,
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
                bar_polarity: None,
                sync: false,
            },
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(set_summary.theme_name, "catppuccin-mocha");
        assert_eq!(set_summary.polarity, ThemePolarity::Dark);
        let expected_outputs = [
            "waybar.css",
            "swaync.css",
            "kitty.conf",
            "fuzzel.ini",
            "mako.conf",
            "gtk3.css",
            "gtk4.css",
        ];
        assert_eq!(set_summary.rendered_files, expected_outputs.len());
        for filename in expected_outputs {
            assert!(out_dir.join(filename).is_file(), "missing {filename}");
        }
        assert!(!out_dir.join("gtk.css").exists());

        // Test `catppuccin-latte` with `bar_polarity = Some(BarPolarity::Dark)` override.
        let latte_dark_bar = send_daemon_request(
            &sock_path,
            &ThemeDaemonRequest::Set {
                preset: String::from("catppuccin-latte"),
                wallpaper: None,
                mode: PolarityPolicy::Auto,
                bar_polarity: Some(BarPolarity::Dark),
                sync: false,
            },
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(latte_dark_bar.theme_name, "catppuccin-latte");
        assert_eq!(latte_dark_bar.polarity, ThemePolarity::Light);
        assert_eq!(latte_dark_bar.bar_polarity, BarPolarity::Dark);
        assert_eq!(latte_dark_bar.rendered_files, expected_outputs.len());
        let waybar_css =
            fs::read_to_string(out_dir.join("waybar.css")).map_err(|e| e.to_string())?;
        assert!(waybar_css.contains("@define-color bar_fg #f5f6fa;"));

        // Verify `tokyo-night` & `gruvbox-material` remain parseable and applicable via daemon IPC.
        for legacy in ["tokyo-night", "gruvbox-material"] {
            let summary = send_daemon_request(
                &sock_path,
                &ThemeDaemonRequest::Set {
                    preset: String::from(legacy),
                    wallpaper: None,
                    mode: PolarityPolicy::Auto,
                    bar_polarity: None,
                    sync: false,
                },
            )
            .map_err(|e| e.to_string())?;
            assert_eq!(summary.theme_name, legacy);
            assert_eq!(summary.rendered_files, expected_outputs.len());
        }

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
