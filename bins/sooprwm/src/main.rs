#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[cfg(all(feature = "mimalloc-alloc", feature = "mlockall"))]
compile_error!(
    "Features `mimalloc-alloc` and `mlockall` are mutually exclusive: mimalloc reserves a 1 GiB arena on first allocation."
);

#[cfg(feature = "mimalloc-alloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod audio;
mod backend;
mod clock;
mod greeter;
mod input;
mod ipc_server;
mod performance;
mod protocols;
mod render;
mod shell;
mod state;
mod sysmon;
mod workspace;
mod xwayland;

use std::{
    backtrace::Backtrace,
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use ahash::AHashMap;
use clap::{Parser, ValueEnum};
use slotmap::{SecondaryMap, SlotMap, SparseSecondaryMap};
use smithay::{
    desktop::PopupManager,
    input::pointer::CursorImageStatus,
    reexports::{
        calloop::{
            EventLoop, Interest, Mode, PostAction,
            channel::{Event as ChannelEvent, channel},
            generic::Generic,
            signals::{Signal, Signals},
        },
        wayland_server::Display,
    },
    wayland::socket::ListeningSocketSource,
};
use soopr_config::{
    BootstrapOptions, ConfigWatchEvent, ConfigWatcher, ValidatedConfig, bootstrap_for_config_path,
    default_config_path, ensure_initial_theme_cache_rendered, load_and_validate_config,
};
use soopr_core::{animation::ThemeColorAnim, layout::Layout};
use soopr_ipc::ThemeGpuUniforms;
use tracing_subscriber::EnvFilter;

use crate::{
    backend::{
        Backend,
        tty::{init_tty, initialize_tty_gpus_and_globals},
        winit::{init_winit, render_winit},
    },
    clock::CompositorClock,
    ipc_server::{IpcServerState, compute_ipc_socket_path},
    protocols::{
        WaylandProtocolStates,
        capture::CaptureRuntimeState,
        session::{IdleRuntimeState, SessionLockRuntimeState},
    },
    render::shaders::ShaderRegistry,
    state::{ClientState, CoreState, State, theme_to_anim_palette},
    xwayland::{SatelliteConfig, XWaylandSatelliteSupervisor},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BackendChoice {
    /// Automatically selects `winit` when `WAYLAND_DISPLAY` or `DISPLAY` is set, else `tty`.
    Auto,
    /// Nested desktop window backend (`winit`).
    Winit,
    /// Bare-metal DRM/KMS + `libseat` + `udev` + `libinput` backend (alias: `udev`).
    #[value(alias = "udev")]
    Tty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedBackend {
    Winit,
    Tty,
}

#[must_use]
const fn resolve_backend_choice(
    choice: BackendChoice,
    has_wayland_env: bool,
    has_x11_env: bool,
) -> ResolvedBackend {
    match choice {
        BackendChoice::Winit => ResolvedBackend::Winit,
        BackendChoice::Tty => ResolvedBackend::Tty,
        BackendChoice::Auto => {
            if has_wayland_env || has_x11_env {
                ResolvedBackend::Winit
            } else {
                ResolvedBackend::Tty
            }
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "sooprwm",
    version,
    about = "Clean-room Wayland compositor for soopr"
)]
struct Cli {
    /// Execution backend (`auto`, `winit` nested window, or `tty`/`udev` bare-metal DRM/KMS).
    #[arg(long = "backend", value_enum, default_value_t = BackendChoice::Auto)]
    backend: BackendChoice,

    /// Optional explicit path to `soopr.toml` (defaults to `~/.config/soopr/soopr.toml`).
    #[arg(short = 'c', long = "config")]
    config: Option<PathBuf>,

    /// Run only this login executable on a restricted seat, exiting with it.
    #[arg(long, value_name = "COMMAND", conflicts_with = "config")]
    greeter: Option<PathBuf>,
}

fn resolve_crash_log_path() -> PathBuf {
    if let Some(state_home) = std::env::var_os("XDG_STATE_HOME")
        && !state_home.is_empty()
    {
        return PathBuf::from(state_home).join("soopr").join("crash.log");
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("soopr")
            .join("crash.log");
    }
    PathBuf::from("/tmp/soopr-crash.log")
}

/// Installs a lock-free crash-log panic hook writing directly to `~/.local/state/soopr/crash.log`
/// without any `Arc<Mutex<...>>` or `RefCell` (Architectural Invariant #3 & #10).
fn install_lock_free_panic_hook() {
    let crash_log_path = resolve_crash_log_path();
    std::panic::set_hook(Box::new(move |panic_info| {
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let pid = std::process::id();
        let location = panic_info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| String::from("<unknown location>"));
        let payload = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            *s
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.as_str()
        } else {
            "<non-string panic payload>"
        };
        let backtrace = Backtrace::force_capture();

        if let Some(parent) = crash_log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&crash_log_path)
        {
            let _ = writeln!(
                file,
                "=== sooprwm crash @ unix={unix_secs} pid={pid} ===\nlocation: {location}\nmessage: {payload}\nbacktrace:\n{backtrace}\n"
            );
            let _ = file.sync_data();
        }

        let _ = writeln!(
            std::io::stderr(),
            "sooprwm panicked at {location}: {payload} (crash log written to {})",
            crash_log_path.display()
        );
    }));
}

fn cached_theme(path: &std::path::Path) -> Option<ThemeGpuUniforms> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let mut bytes = Vec::new();
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    file.take(16384).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

// CSS can reload independently of ApplyTheme. Only reconcile the attached
// material, leaving desktop palette, cursor and animation state to IPC.
fn reconcile_bar(active: &mut ThemeGpuUniforms, cached: ThemeGpuUniforms) -> bool {
    if cached.bar_colors.is_none()
        || !cached.bar_alpha.is_some_and(|a| (0.0..=1.0).contains(&a))
        || (active.bar_colors == cached.bar_colors && active.bar_alpha == cached.bar_alpha)
    {
        return false;
    }
    active.bar_colors = cached.bar_colors;
    active.bar_alpha = cached.bar_alpha;
    true
}

fn monotonic_us() -> u128 {
    use smithay::utils::{Clock, Monotonic};
    std::time::Duration::from(Clock::<Monotonic>::new().now()).as_micros()
}

fn run_compositor(cli: Cli) -> Result<(), String> {
    let started = std::time::Instant::now();
    tracing::info!(
        mono_us = monotonic_us(),
        greeter = cli.greeter.is_some(),
        "Compositor starting"
    );
    let has_wayland_env = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let has_x11_env = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let resolved_backend = resolve_backend_choice(cli.backend, has_wayland_env, has_x11_env);

    let login = cli.greeter.is_some();
    let launcher = std::env::var("SOOPR_SESSION_LAUNCHER")
        .ok()
        .filter(|_| !login && resolved_backend == ResolvedBackend::Tty);
    let (config_path, initial_validated) = if login {
        greeter::config()?
    } else {
        let explicit_custom_config = cli.config.is_some();
        let raw_config_path = cli.config.unwrap_or_else(default_config_path);
        let config_path = if raw_config_path.is_absolute() {
            raw_config_path
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd.join(raw_config_path)
        } else {
            raw_config_path
        };
        if !explicit_custom_config && !config_path.exists() {
            match bootstrap_for_config_path(&config_path, BootstrapOptions::default()) {
                Ok(report) => {
                    tracing::info!(
                        config = %config_path.display(),
                        created_count = report.created_files.len(),
                        defaults_dir = ?report.defaults_source_dir,
                        "First-run bootstrap seeded portable default configuration"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        config = %config_path.display(),
                        error = %err,
                        "First-run config bootstrap failed; falling back to in-memory defaults"
                    );
                }
            }
        }
        if launcher.is_none() {
            let _ = ensure_initial_theme_cache_rendered("catppuccin-mocha", false);
        }

        let initial_validated = match load_and_validate_config(&config_path) {
            Ok(validated) => {
                tracing::info!(
                    path = %config_path.display(),
                    included_files = validated.source_files.len(),
                    "Loaded configuration"
                );
                validated
            }
            Err(err) => {
                tracing::warn!(
                    path = %config_path.display(),
                    line = ?err.line(),
                    column = ?err.column(),
                    error = %err,
                    "Initial configuration failed validation; booting with built-in safe defaults"
                );
                ValidatedConfig::default()
            }
        };

        (config_path, initial_validated)
    };

    if !login
        && let Some(home) = input::user_home_dir()
        && let Err(err) = std::env::set_current_dir(&home)
    {
        tracing::warn!(
            home = %home.display(),
            error = %err,
            "Could not switch compositor working directory to $HOME"
        );
    }

    let mut event_loop: EventLoop<'static, State> =
        EventLoop::try_new().map_err(|err| format!("failed to create calloop EventLoop: {err}"))?;
    let loop_handle = event_loop.handle();
    let loop_signal = event_loop.get_signal();

    let display: Display<State> =
        Display::new().map_err(|err| format!("failed to create Wayland Display: {err}"))?;
    let display_handle = display.handle();

    if let Ok(signals) = Signals::new(&[Signal::SIGINT, Signal::SIGTERM, Signal::SIGCHLD]) {
        let _ = loop_handle.insert_source(signals, |event, (), state| match event.signal() {
            Signal::SIGCHLD => {
                state.core.reap_children();
                state.core.xwayland_satellite.reap(&state.core.loop_handle);
            }
            sig => {
                tracing::info!(signal = ?sig, "Received termination signal; shutting down");
                state.core.loop_signal.stop();
            }
        });
    }

    let cache = soopr_config::default_xdg_cache_root().join("soopr/theme/uniforms.json");
    let config_watcher = if login {
        None
    } else {
        // Register atomic hot-reload channel fed by parent-directory `notify-debouncer-full` worker.
        let (cfg_tx, cfg_rx) = channel::<ConfigWatchEvent>();
        let _ = loop_handle.insert_source(cfg_rx, |evt, (), state| {
            if let ChannelEvent::Msg(watch_evt) = evt {
                match watch_evt {
                    ConfigWatchEvent::Reloaded(validated) => {
                        if let Some(written) = &state.core.pending_config_write {
                            if written == &validated.config {
                                state.core.pending_config_write = None;
                                return;
                            }
                            // An earlier watcher read can arrive after a later IPC write.
                            // Only accept a conflicting external edit if it is still current.
                            if !load_and_validate_config(&state.core.config_path)
                                .is_ok_and(|disk| disk.config == validated.config)
                            {
                                return;
                            }
                            state.core.pending_config_write = None;
                        }
                        let gaps_in = validated.config.general.gaps_in;
                        let gaps_out = validated.config.general.gaps_out;
                        let border_width = validated.config.general.border_width;
                        state.core.ephemeral_config_toml = None;
                        state.apply_validated_config(*validated);
                        state.core.ipc.mark_config_reloaded();
                        tracing::info!(
                            path = %state.core.config_path.display(),
                            gaps_in,
                            gaps_out,
                            border_width,
                            "Applied atomic configuration hot-reload"
                        );
                    }
                    ConfigWatchEvent::ReloadFailed(err) => {
                        state.core.ipc.mark_config_reload_failed(err.to_string());
                        tracing::warn!(
                            path = %state.core.config_path.display(),
                            line = ?err.line(),
                            column = ?err.column(),
                            error = %err,
                            "Atomic config hot-reload rejected; active configuration preserved"
                        );
                    }
                }
            }
        });

        let (bar_tx, bar_rx) = channel::<ThemeGpuUniforms>();
        let _ = loop_handle.insert_source(bar_rx, |evt, (), state| {
            if let ChannelEvent::Msg(cached) = evt
                && reconcile_bar(&mut state.core.active_theme, cached)
            {
                for rt in state.core.outputs.values_mut() {
                    rt.blur_state.invalidate_profile();
                }
                state.mark_full_redraw();
            }
        });
        let watched = cache.clone();
        if let Some(dir) = watched.parent() {
            let _ = fs::create_dir_all(dir);
        }
        match ConfigWatcher::start_with_companion(
            config_path.clone(),
            &initial_validated.watched_dirs,
            move |watch_evt| {
                let _ = cfg_tx.send(watch_evt);
            },
            Some(cache.clone()),
            move || {
                if let Some(theme) = cached_theme(&watched) {
                    let _ = bar_tx.send(theme);
                }
            },
        ) {
            Ok(watcher) => {
                tracing::info!(
                    watched_dirs = ?watcher.watched_directories(),
                    "Started parent-directory configuration hot-reload watcher"
                );
                Some(watcher)
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Failed to start filesystem config watcher; live reload disabled"
                );
                None
            }
        }
    };

    loop_handle
        .insert_source(
            Generic::new(display, Interest::READ, Mode::Level),
            |_, display, state| {
                // SAFETY: We do not move the underlying `Display<State>` out of `NoIoDrop`.
                let dispatch_res = unsafe { display.get_mut().dispatch_clients(state) };
                if let Err(err) = dispatch_res {
                    tracing::error!(error = %err, "Failed to dispatch Wayland client requests");
                }
                state.reap_unmapped_bar_surfaces();
                Ok(PostAction::Continue)
            },
        )
        .map_err(|err| format!("failed to insert Wayland Display into calloop: {err}"))?;

    let listening_socket = ListeningSocketSource::new_auto()
        .map_err(|err| format!("failed to create Wayland listening socket: {err}"))?;
    let wayland_socket_name = listening_socket
        .socket_name()
        .to_string_lossy()
        .into_owned();

    loop_handle
        .insert_source(listening_socket, |client_stream, (), state| {
            if let Some(child) = &state.core.greeter
                && rustix::net::sockopt::socket_peercred(&client_stream).map(|c| c.pid)
                    != Ok(child.pid())
            {
                return;
            }
            if let Err(err) = state
                .core
                .display_handle
                .insert_client(client_stream, Arc::new(ClientState::default()))
            {
                tracing::warn!(error = %err, "Failed to insert incoming Wayland client");
            }
        })
        .map_err(|err| format!("failed to register Wayland listening socket source: {err}"))?;

    // Lazy X11: sockets are bound and watched now; `xwayland-satellite` itself is only spawned
    // when the first X11 client connects (0 processes / 0 MB while idle).
    let satellite_cfg = SatelliteConfig::system_default(wayland_socket_name.clone());
    let xwayland_satellite = if login {
        XWaylandSatelliteSupervisor::disabled(satellite_cfg)
    } else {
        match XWaylandSatelliteSupervisor::bind(satellite_cfg.clone()) {
            Ok(mut supervisor) => {
                if let Err(err) = supervisor.register(&loop_handle) {
                    tracing::warn!(error = %err, "Failed to watch X11 sockets; X11 clients disabled");
                    XWaylandSatelliteSupervisor::disabled(satellite_cfg)
                } else {
                    tracing::info!(
                        DISPLAY = ?supervisor.display_env(),
                        "X11 sockets ready; xwayland-satellite will start lazily on first X11 client"
                    );
                    supervisor
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "Failed to bind X11 sockets; X11 clients disabled");
                XWaylandSatelliteSupervisor::disabled(satellite_cfg)
            }
        }
    };

    let (mut protocols, initialized_seat) = WaylandProtocolStates::new(
        &display_handle,
        &loop_handle,
        &initial_validated.config.input,
    )?;
    let ipc_socket_path = compute_ipc_socket_path(&wayland_socket_name);
    let ipc = if login {
        IpcServerState::disabled()
    } else {
        IpcServerState::bind_and_register(ipc_socket_path, &loop_handle)?
    };
    let mut outputs = SlotMap::with_key();
    let mut layout = Layout::new(initial_validated.config.to_layout_params());
    let (backend, initial_winit_output, initial_tty_devices) = match resolved_backend {
        ResolvedBackend::Winit => {
            let winit_backend = init_winit(
                &display_handle,
                &loop_handle,
                &initial_validated.config,
                &mut outputs,
                &mut layout,
                &mut protocols,
            )?;
            let out_id = winit_backend.output_id;
            (Backend::Winit(winit_backend), Some(out_id), Vec::new())
        }
        ResolvedBackend::Tty => {
            let (tty_backend, initial_devices) = init_tty(&loop_handle, &initial_validated.config)?;
            (Backend::Tty(tty_backend), None, initial_devices)
        }
    };

    // The stylesheet can predate this session. Seed only the attached
    // surface tokens, preserving the configured fallback desktop color.
    let mut initial_theme = ThemeGpuUniforms::default();
    if !login && let Some(cached) = cached_theme(&cache) {
        initial_theme.is_dark = cached.is_dark;
        reconcile_bar(&mut initial_theme, cached);
    }
    let initial_palette =
        theme_to_anim_palette(&initial_theme, initial_validated.config.background_color);

    let mut state = State {
        backend,
        core: CoreState {
            display_handle,
            loop_handle,
            loop_signal,
            clock: CompositorClock::new_live(),
            wayland_socket_name,
            config_path,
            ephemeral_config_toml: None,
            pending_config_write: None,
            night_light: Default::default(),
            performance: Default::default(),
            sysmon: Default::default(),
            config: initial_validated.config,
            rules: initial_validated.rules,
            placement_rules: initial_validated.placement_rules,
            keymap: initial_validated.keymap,
            active_submap: String::from("default"),
            config_watcher,
            active_theme: initial_theme,
            wallpaper_accent: None,
            theme_anim: ThemeColorAnim::settled(initial_palette),
            shaders: ShaderRegistry::default(),
            windows: SlotMap::with_key(),
            minimized: Default::default(),
            anim_tracks: SecondaryMap::new(),
            window_visuals: SecondaryMap::new(),
            rule_overrides: SparseSecondaryMap::new(),
            blur_regions: SparseSecondaryMap::new(),
            popup_blur_ids: AHashMap::new(),
            animation_timers: Default::default(),
            bar_surfaces: AHashMap::new(),
            close_timer: None,
            closing_windows: Vec::with_capacity(8),
            layout,
            workspace_modes: Default::default(),
            surface_to_window: AHashMap::new(),
            tracked_layers: AHashMap::new(),
            focused_on_demand_layer: None,
            popups: PopupManager::default(),
            focused_window: None,
            seat: initialized_seat.seat,
            keyboard: initialized_seat.keyboard,
            pointer: initialized_seat.pointer,
            touch: initialized_seat.touch,
            wheel_remainder: (0., 0.),
            shake: Default::default(),
            cursor_status: CursorImageStatus::default_named(),
            edge: Default::default(),
            dock: Default::default(),
            osd: Default::default(),
            icons: Default::default(),
            native: Default::default(),
            resize_edge: None,
            pending_resize: None,
            snap_preview: None,
            preview_visual: Default::default(),
            logo_hover: None,
            header_hover: None,
            header_button: None,
            last_header_click: None,
            dnd_icon: None,
            suppressed_keys: Vec::with_capacity(8),
            keyboard_sources: AHashMap::new(),
            shortcut_keys: Vec::new(),
            media_repeat: None,
            clipboard_suppression_counter: 0,
            clipboard_effective_changes: 0,
            last_host_pointer_pos: None,
            cursor_position_hint: None,
            active_shortcut_inhibitor: None,
            greeter: None,
            spawned_children: Vec::new(),
            outputs,
            session_lock: SessionLockRuntimeState::default(),
            idle: IdleRuntimeState::default(),
            capture: CaptureRuntimeState::default(),
            xwayland_satellite,
            ipc,
            protocols,
        },
    };

    state.initialize_numlock();
    if resolved_backend == ResolvedBackend::Tty {
        initialize_tty_gpus_and_globals(&mut state, initial_tty_devices)?;
    }

    state.core.performance = performance::Performance::detect(&mut state.backend);
    state.core.performance.configure(&mut state.core.config);
    state.core.sync_motion_scale();

    // Nested test sessions must leave the host desktop's frame policy alone.
    if !login
        && resolved_backend == ResolvedBackend::Tty
        && std::env::var("XDG_CURRENT_DESKTOP").as_deref() == Ok("soopr")
    {
        shell::decorations::clear_legacy_style(
            &soopr_config::default_xdg_config_root().join("soopr/gtk-frame.css"),
        );
    }

    let mut session = None;
    if let Some(program) = cli.greeter {
        state.core.greeter = Some(greeter::Greeter::start(&mut state, program)?);
    } else {
        sysmon::start(&state.core.loop_handle)?;

        if let Some(launcher) = launcher {
            match audio::start(&mut state, launcher) {
                Ok(guard) => session = Some(guard),
                Err(error) => {
                    tracing::warn!(%error, "Starting desktop without session services");
                    audio::autostart(&mut state);
                }
            }
        } else {
            audio::autostart(&mut state);
        }
    }

    state.core.clock.sync_live();
    tracing::info!(
        backend = ?resolved_backend,
        WAYLAND_DISPLAY = %state.core.wayland_socket_name,
        SOOPR_SOCKET = %state.core.ipc.socket_path.display(),
        config = %state.core.config_path.display(),
        theme = %state.core.active_theme.theme_name,
        mono_us = monotonic_us(), startup_elapsed_ms = started.elapsed().as_millis(),
        login, "Wayland compositor ready"
    );

    // Seed the per-output workspace before the first keyboard or IPC switch.
    state.core.sync_workspace_slides();
    if let Some(initial_output_id) = initial_winit_output {
        render_winit(&mut state, initial_output_id);
    }

    event_loop
        .run(None, &mut state, |state| {
            profiling::scope!("compositor_dispatch_tick");
            state.core.clock.sync_live();
            state.pace_animations();
            state.flush_coalesced_ipc_events();
            if let Err(err) = state.core.display_handle.flush_clients() {
                tracing::error!(error = %err, "Failed to flush Wayland clients");
            }
            profiling::finish_frame!();
        })
        .map_err(|err| format!("calloop event loop exited with error: {err}"))?;

    drop(session);
    state.core.reap_children();
    if login {
        // A hardware key may have been pressed during the final PAM exchange.
        for mut helper in state.core.spawned_children.drain(..) {
            let _ = helper.kill();
            let _ = helper.wait();
        }
    }
    state
        .core
        .xwayland_satellite
        .shutdown(&state.core.loop_handle);

    let output_handles: Vec<smithay::output::Output> = state
        .core
        .outputs
        .values()
        .map(|rt| rt.output.clone())
        .collect();
    for output in &output_handles {
        state.cleanup_layers_for_output(output);
    }

    for (_, out_rt) in &state.core.outputs {
        state
            .core
            .display_handle
            .remove_global::<State>(out_rt.global.clone());
    }

    state.core.bar_surfaces.clear();
    state.core.closing_windows.clear();
    state.core.window_visuals.clear();

    match state.backend {
        Backend::Winit(ref mut wb) => {
            let renderer = wb.graphics.renderer();
            for out_rt in state.core.outputs.values_mut() {
                out_rt.blur_state.destroy_with_renderer(renderer);
            }
            state.core.shaders.destroy_context(renderer);
        }
        Backend::Tty(ref mut tty) => {
            if let Ok(mut renderer) = tty.gpus.single_renderer(&tty.render_gpu) {
                for out_rt in state.core.outputs.values_mut() {
                    out_rt.blur_state.destroy_with_renderer(renderer.as_mut());
                }
                state.core.shaders.destroy_context(renderer.as_mut());
            }
            let rnodes: Vec<_> = tty.devices.values().filter_map(|d| d.render_node).collect();
            for rnode in rnodes {
                if let Ok(mut renderer) = tty.gpus.single_renderer(&rnode) {
                    state.core.shaders.destroy_context(renderer.as_mut());
                }
            }
            state.core.shaders.clear_all();
            tty.shutdown(&state.core.loop_handle, &state.core.display_handle);
        }
        #[cfg(test)]
        Backend::Headless => {}
    }

    if let Some(child) = &mut state.core.greeter {
        child.finish()?;
    }
    tracing::info!(mono_us = monotonic_us(), login, "sooprwm shut down cleanly");
    Ok(())
}

fn main() -> ExitCode {
    #[cfg(feature = "mimalloc-alloc")]
    if std::env::var_os("MIMALLOC_PURGE_DELAY").is_none() {
        // SAFETY: Executed at process entry on the single main thread prior to spawning any threads.
        unsafe {
            std::env::set_var("MIMALLOC_PURGE_DELAY", "100");
        }
    }

    install_lock_free_panic_hook();

    #[cfg(feature = "tracy")]
    let _tracy_client = tracy_client::Client::start();
    #[cfg(feature = "tracy")]
    profiling::register_thread!("sooprwm-main");

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();
    match run_compositor(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "Fatal startup error");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{BackendChoice, Cli, ResolvedBackend, resolve_backend_choice};

    #[test]
    fn attached_material_tracks_css_without_restarting_theme_animation()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut active = super::ThemeGpuUniforms::default();
        let original = active.clone();
        for name in ["dark", "light", "catppuccin-mocha", "catppuccin-latte"] {
            let mut palette = soopr_theme::SemanticPalette::load_preset(
                name,
                &[],
                soopr_theme::PolarityPolicy::Auto,
            )?;
            for alpha in [0.37, 0.55, 0.81] {
                palette.set_surface_style("glass", Some(alpha));
                let theme = palette.to_gpu_uniforms();
                assert!(super::reconcile_bar(&mut active, theme.clone()));
                assert_eq!(active.bar_colors, theme.bar_colors);
                assert_eq!(active.bar_alpha, theme.bar_alpha);
                assert_eq!(active.backdrop_srgb, original.backdrop_srgb);
                assert_eq!(active.is_dark, original.is_dark);
                assert!(!super::reconcile_bar(&mut active, theme));
            }
        }
        assert!(!super::reconcile_bar(&mut active, original));
        Ok(())
    }

    #[test]
    fn greeter_requires_one_executable_and_system_config() -> Result<(), clap::Error> {
        let cli = Cli::try_parse_from(["sooprwm", "--greeter", "/bin/login-ui"])?;
        assert_eq!(
            cli.greeter.as_deref(),
            Some(std::path::Path::new("/bin/login-ui"))
        );
        assert!(Cli::try_parse_from(["sooprwm", "--greeter"]).is_err());
        assert!(Cli::try_parse_from(["sooprwm", "--greeter", "ui", "-c", "user.toml"]).is_err());
        assert!(Cli::try_parse_from(["sooprwm", "--greeter", "ui", "args"]).is_err());
        Ok(())
    }

    #[test]
    fn backend_auto_detects_nested_vs_bare_metal_tty() {
        assert_eq!(
            resolve_backend_choice(BackendChoice::Auto, false, false),
            ResolvedBackend::Tty
        );
        assert_eq!(
            resolve_backend_choice(BackendChoice::Auto, true, false),
            ResolvedBackend::Winit
        );
        assert_eq!(
            resolve_backend_choice(BackendChoice::Auto, false, true),
            ResolvedBackend::Winit
        );
        assert_eq!(
            resolve_backend_choice(BackendChoice::Tty, true, true),
            ResolvedBackend::Tty
        );
        assert_eq!(
            resolve_backend_choice(BackendChoice::Winit, false, false),
            ResolvedBackend::Winit
        );
    }

    #[test]
    fn cli_accepts_tty_udev_alias_and_winit_flags() -> Result<(), clap::Error> {
        let default_cli = Cli::try_parse_from(["sooprwm"])?;
        assert_eq!(default_cli.backend, BackendChoice::Auto);

        let tty_cli = Cli::try_parse_from(["sooprwm", "--backend", "tty"])?;
        assert_eq!(tty_cli.backend, BackendChoice::Tty);

        let udev_cli = Cli::try_parse_from(["sooprwm", "--backend", "udev"])?;
        assert_eq!(udev_cli.backend, BackendChoice::Tty);

        let winit_cli = Cli::try_parse_from(["sooprwm", "--backend", "winit"])?;
        assert_eq!(winit_cli.backend, BackendChoice::Winit);
        Ok(())
    }
}
