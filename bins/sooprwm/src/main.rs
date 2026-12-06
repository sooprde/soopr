#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[cfg(all(feature = "mimalloc-alloc", feature = "mlockall"))]
compile_error!(
    "Features `mimalloc-alloc` and `mlockall` are mutually exclusive: mimalloc reserves a 1 GiB arena on first allocation."
);

#[cfg(feature = "mimalloc-alloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod backend;
mod clock;
mod input;
mod ipc_server;
mod protocols;
mod render;
mod state;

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
use slotmap::{SlotMap, SparseSecondaryMap};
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
    ConfigWatchEvent, ConfigWatcher, ValidatedConfig, default_config_path, load_and_validate_config,
};
use soopr_core::layout::Layout;
use soopr_ipc::ThemeGpuUniforms;
use tracing_subscriber::EnvFilter;

use crate::{
    backend::{
        Backend,
        winit::{init_winit, render_winit},
    },
    clock::CompositorClock,
    ipc_server::{IpcServerState, compute_ipc_socket_path},
    protocols::WaylandProtocolStates,
    state::{ClientState, CoreState, State},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BackendChoice {
    Winit,
    Tty,
}

#[derive(Debug, Parser)]
#[command(
    name = "sooprwm",
    version,
    about = "Clean-room Wayland compositor for soopr"
)]
struct Cli {
    /// Execution backend (`winit` nested window or `tty` bare-metal DRM/KMS).
    #[arg(long = "backend", value_enum, default_value_t = BackendChoice::Winit)]
    backend: BackendChoice,

    /// Optional explicit path to `soopr.toml` (defaults to `~/.config/soopr/soopr.toml`).
    #[arg(short = 'c', long = "config")]
    config: Option<PathBuf>,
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

fn run_compositor(cli: Cli) -> Result<(), String> {
    if cli.backend == BackendChoice::Tty {
        return Err(String::from(
            "TTY bare-metal backend is scheduled for Milestone 4; run with `--backend winit`",
        ));
    }

    let config_path = cli.config.unwrap_or_else(default_config_path);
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
            }
            sig => {
                tracing::info!(signal = ?sig, "Received termination signal; shutting down");
                state.core.loop_signal.stop();
            }
        });
    }

    // Register atomic hot-reload channel fed by parent-directory `notify-debouncer-full` worker.
    let (cfg_tx, cfg_rx) = channel::<ConfigWatchEvent>();
    let _ = loop_handle.insert_source(cfg_rx, |evt, (), state| {
        if let ChannelEvent::Msg(watch_evt) = evt {
            match watch_evt {
                ConfigWatchEvent::Reloaded(validated) => {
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

    let config_watcher = match ConfigWatcher::start(
        config_path.clone(),
        &initial_validated.watched_dirs,
        move |watch_evt| {
            let _ = cfg_tx.send(watch_evt);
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
            if let Err(err) = state
                .core
                .display_handle
                .insert_client(client_stream, Arc::new(ClientState::default()))
            {
                tracing::warn!(error = %err, "Failed to insert incoming Wayland client");
            }
        })
        .map_err(|err| format!("failed to register Wayland listening socket source: {err}"))?;

    let (mut protocols, initialized_seat) =
        WaylandProtocolStates::new(&display_handle, &initial_validated.config.input)?;
    let ipc_socket_path = compute_ipc_socket_path(&wayland_socket_name);
    let ipc = IpcServerState::bind_and_register(ipc_socket_path, &loop_handle)?;
    let mut outputs = SlotMap::with_key();
    let mut layout = Layout::new(initial_validated.config.to_layout_params());
    let winit_backend = init_winit(
        &display_handle,
        &loop_handle,
        &initial_validated.config,
        &mut outputs,
        &mut layout,
        &mut protocols,
    )?;
    let initial_output_id = winit_backend.output_id;

    let autostart_cmds = initial_validated.config.autostart.commands.clone();

    let mut state = State {
        backend: Backend::Winit(winit_backend),
        core: CoreState {
            display_handle,
            loop_handle,
            loop_signal,
            clock: CompositorClock::new_live(),
            wayland_socket_name,
            config_path,
            ephemeral_config_toml: None,
            config: initial_validated.config,
            rules: initial_validated.rules,
            keymap: initial_validated.keymap,
            active_submap: String::from("default"),
            config_watcher,
            active_theme: ThemeGpuUniforms::default(),
            windows: SlotMap::with_key(),
            rule_overrides: SparseSecondaryMap::new(),
            layout,
            surface_to_window: AHashMap::new(),
            tracked_layers: AHashMap::new(),
            focused_on_demand_layer: None,
            popups: PopupManager::default(),
            focused_window: None,
            seat: initialized_seat.seat,
            keyboard: initialized_seat.keyboard,
            pointer: initialized_seat.pointer,
            cursor_status: CursorImageStatus::default_named(),
            dnd_icon: None,
            suppressed_keys: Vec::with_capacity(8),
            clipboard_suppression_counter: 0,
            spawned_children: Vec::new(),
            outputs,
            ipc,
            protocols,
        },
    };

    // Launch non-blocking parallel `[autostart]` commands when present in `soopr.toml`.
    for argv in &autostart_cmds {
        state.spawn_command(argv);
    }

    state.core.clock.sync_live();
    tracing::info!(
        WAYLAND_DISPLAY = %state.core.wayland_socket_name,
        SOOPR_SOCKET = %state.core.ipc.socket_path.display(),
        config = %state.core.config_path.display(),
        theme = %state.core.active_theme.theme_name,
        startup_elapsed_ms = state.core.clock.now().as_millis(),
        "Wayland & NDJSON IPC sockets ready; Super+Return=terminal, Super+Shift+Space=float, Super+F=fullscreen, Super+S=scratchpad"
    );

    render_winit(&mut state, initial_output_id);

    event_loop
        .run(None, &mut state, |state| {
            state.core.clock.sync_live();
            state.flush_coalesced_ipc_events();
            if let Err(err) = state.core.display_handle.flush_clients() {
                tracing::error!(error = %err, "Failed to flush Wayland clients");
            }
        })
        .map_err(|err| format!("calloop event loop exited with error: {err}"))?;

    state.core.reap_children();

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

    tracing::info!("sooprwm shut down cleanly");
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
