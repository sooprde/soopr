//! Bare-Metal TTY Backend (`libseat` + `udev` + `libinput` + `GpuManager` + KMS, Milestone 4).

pub mod kms;
pub mod scanout;
pub mod sleep;

use std::{path::PathBuf, time::Duration};

use indexmap::IndexMap;
use smithay::{
    backend::{
        drm::DrmNode,
        egl::context::ContextPriority,
        input::InputEvent,
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{
            ImportDma, ImportEgl, ImportMemWl,
            damage::OutputDamageTracker,
            multigpu::{GpuManager, gbm::GbmGlesBackend},
        },
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{self, UdevBackend, UdevEvent},
    },
    reexports::{
        calloop::{
            LoopHandle, RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        input::{self, AccelProfile},
        wayland_server::{DisplayHandle, backend::GlobalId, protocol::wl_surface::WlSurface},
    },
    wayland::{
        dmabuf::DmabufFeedbackBuilder,
        drm_syncobj::{DrmSyncobjState, supports_syncobj_eventfd},
    },
};
use soopr_config::{InputConfig, SooprConfig};

use self::{
    kms::{
        TtyDeviceBackend, TtyGbmBackend, add_drm_device, prefer_render_node, remove_drm_device,
        rescan_drm_device, resolve_render_drm_node,
    },
    sleep::SleepMonitor,
};
use crate::{backend::Backend, render::drain_current_and_pending_frame_callbacks, state::State};

/// Period (`1 Hz`) of the background texture-cache garbage collector (`01_ARCHITECTURE.md` §4.1 item 6).
const TEXTURE_CACHE_GC_PERIOD: Duration = Duration::from_secs(1);

/// Bare-metal TTY compositor backend state.
pub struct TtyBackend {
    pub session: LibSeatSession,
    pub libinput: input::Libinput,
    pub input_devices: Vec<input::Device>,
    pub render_gpu: DrmNode,
    pub gpus: GpuManager<TtyGbmBackend>,
    pub devices: IndexMap<DrmNode, TtyDeviceBackend>,
    pub session_active: bool,
    pub is_suspending: bool,
    pub ignore_bogus_vblank: bool,
    pub any_output_awake: bool,
    pub disable_direct_scanout: bool,
    pub pending_disabled_globals: Vec<GlobalId>,
    pub sleep_monitor: Option<SleepMonitor>,
    pub gc_timer_token: Option<RegistrationToken>,
}

impl TtyBackend {
    /// Early-imports client DMA-BUF commits onto `render_gpu`, immediately cutting off imports
    /// whenever all monitors are `DpmsState::Off`, the VT is inactive, or S3 sleep is in progress
    /// (`01_ARCHITECTURE.md` §3.1, §4.1 item 6 & Architectural Invariant #8).
    pub fn early_import_if_awake(&mut self, surface: &WlSurface) {
        if !self.session_active || self.is_suspending || !self.any_output_awake {
            return;
        }
        if let Err(err) = self.gpus.early_import(self.render_gpu, surface) {
            tracing::trace!(error = ?err, "Skipped multi-GPU early_import for surface");
        }
    }

    /// Switches the active Linux Virtual Terminal (`Ctrl+Alt+F1..F12`) via `libseat`.
    pub fn switch_vt(&mut self, vt_num: i32) {
        if !(1..=12).contains(&vt_num) {
            return;
        }
        match self.session.change_vt(vt_num) {
            Ok(()) => {
                tracing::info!(vt = vt_num, "Switched active virtual terminal via libseat");
            }
            Err(err) => {
                tracing::warn!(vt = vt_num, error = %err, "Failed to switch virtual terminal");
            }
        }
    }

    /// Re-applies `[input]` touchpad/pointer settings across all live `libinput` devices on hot-reload.
    pub fn apply_input_config_to_all_devices(&mut self, cfg: &InputConfig) {
        for dev in &mut self.input_devices {
            configure_libinput_device(dev, cfg);
        }
    }

    /// Cleanly releases background timers, D-Bus sleep monitor, active VR leases, and pending
    /// disabled `wl_output` globals upon compositor exit.
    pub fn shutdown(&mut self, loop_handle: &LoopHandle<'static, State>, dh: &DisplayHandle) {
        if let Some(mut sleep_mon) = self.sleep_monitor.take() {
            sleep_mon.unregister(loop_handle);
        }
        if let Some(gc_tok) = self.gc_timer_token.take() {
            loop_handle.remove(gc_tok);
        }
        for (node, mut dev) in self.devices.drain(..) {
            dev.active_leases.clear();
            loop_handle.remove(dev.registration_token);
            tracing::debug!(?node, "Closed KMS device on shutdown");
        }
        for global in self.pending_disabled_globals.drain(..) {
            dh.remove_global::<State>(global);
        }
    }
}

/// Applies `soopr.toml` `[input]` preferences (`tap_to_click`, `natural_scroll_touchpad`,
/// `accel_profile`) to a newly discovered or hot-reloaded `libinput::Device`.
pub fn configure_libinput_device(device: &mut input::Device, cfg: &InputConfig) {
    let is_touchpad = device.config_tap_finger_count() > 0;
    if is_touchpad {
        let _ = device.config_tap_set_enabled(cfg.tap_to_click);
    }
    let (natural, speed, profile) = if is_touchpad {
        (
            cfg.natural_scroll_touchpad,
            cfg.accel_speed_touchpad,
            cfg.accel_profile_touchpad
                .as_ref()
                .unwrap_or(&cfg.accel_profile),
        )
    } else {
        (cfg.natural_scroll, cfg.accel_speed, &cfg.accel_profile)
    };
    if device.config_scroll_has_natural_scroll() {
        let _ = device.config_scroll_set_natural_scroll_enabled(natural);
    }
    let desired_profile = if profile == "flat" {
        AccelProfile::Flat
    } else {
        AccelProfile::Adaptive
    };
    let _ = device.config_accel_set_profile(desired_profile);
    let _ = device.config_accel_set_speed(speed);
}

/// Bootstraps `LibSeatSession`, `UdevBackend`, `LibinputInputBackend`, `GpuManager`, the `1 Hz`
/// texture-cache GC timer, and the `systemd-logind` S3 sleep coordinator.
///
/// Returns `(TtyBackend, initial_drm_devices)` so [`initialize_tty_gpus_and_globals`] can open the
/// discovered GPUs immediately once `State` is constructed.
pub fn init_tty(
    loop_handle: &LoopHandle<'static, State>,
    config: &SooprConfig,
) -> Result<(TtyBackend, Vec<(DrmNode, PathBuf)>), String> {
    let (session, session_notifier) = LibSeatSession::new()
        .map_err(|err| format!("failed to open libseat session (ensure seatd or systemd-logind is running on a TTY): {err}"))?;
    let seat_name = session.seat();
    let session_active = session.is_active();

    let udev_backend = UdevBackend::new(&seat_name).map_err(|err| {
        format!("failed to initialize udev DRM monitor on seat `{seat_name}`: {err}")
    })?;

    let initial_devices: Vec<(DrmNode, PathBuf)> = udev_backend
        .device_list()
        .filter_map(|(dev_id, path)| {
            DrmNode::from_dev_id(dev_id)
                .ok()
                .map(|node| (node, path.to_path_buf()))
        })
        .collect();

    let enumerated_nodes: Vec<DrmNode> = initial_devices.iter().map(|(n, _)| *n).collect();
    let primary_gpu_path = udev::primary_gpu(&seat_name).ok().flatten();

    let render_gpu = resolve_render_drm_node(
        config.general.render_drm_device.as_deref(),
        primary_gpu_path.as_deref(),
        &enumerated_nodes,
    )
    .ok_or_else(|| format!("no usable DRM/KMS GPU device found on seat `{seat_name}`"))?;

    let gpus = GpuManager::new(GbmGlesBackend::with_context_priority(ContextPriority::High))
        .map_err(|err| format!("failed to initialize GpuManager<GbmGlesBackend>: {err}"))?;

    let mut libinput_context = input::Libinput::new_with_udev::<
        LibinputSessionInterface<LibSeatSession>,
    >(session.clone().into());
    libinput_context
        .udev_assign_seat(&seat_name)
        .map_err(|()| format!("failed to assign udev seat `{seat_name}` to libinput"))?;

    let libinput_backend = LibinputInputBackend::new(libinput_context.clone());
    loop_handle
        .insert_source(libinput_backend, |mut event, (), state| {
            match &mut event {
                InputEvent::DeviceAdded { device } => {
                    configure_libinput_device(device, &state.core.config.input);
                    if device.has_capability(input::DeviceCapability::Keyboard) {
                        state.initialize_numlock();
                        // A new device also needs the current mask when XKB didn't change.
                        device.led_update(state.core.keyboard.led_state().into());
                    }
                    if let Backend::Tty(ref mut tty) = state.backend {
                        tty.input_devices.push(device.clone());
                    }
                }
                InputEvent::DeviceRemoved { device } => {
                    if let Backend::Tty(ref mut tty) = state.backend {
                        tty.input_devices.retain(|d| d != device);
                    }
                }
                _ => {}
            }
            state.process_input_event(event);
        })
        .map_err(|err| format!("failed to register LibinputInputBackend in calloop: {err}"))?;

    loop_handle
        .insert_source(session_notifier, |event, (), state| match event {
            SessionEvent::PauseSession => handle_vt_pause(state),
            SessionEvent::ActivateSession => handle_vt_activate(state),
        })
        .map_err(|err| format!("failed to register LibSeatSessionNotifier in calloop: {err}"))?;

    loop_handle
        .insert_source(udev_backend, |event, _, state| match event {
            UdevEvent::Added { device_id, path } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id)
                    && let Err(err) = add_drm_device(state, node, &path)
                {
                    tracing::error!(?node, path = %path.display(), error = %err, "Failed to hot-add DRM GPU");
                }
            }
            UdevEvent::Changed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    rescan_drm_device(state, node);
                }
            }
            UdevEvent::Removed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    remove_drm_device(state, node);
                }
            }
        })
        .map_err(|err| format!("failed to register UdevBackend in calloop: {err}"))?;

    // 1 Hz slow GC timer reclaiming dead client `GlesTexture` / `EGLImageKHR` caches even during DPMS-off
    // (`01_ARCHITECTURE.md` §4.1 item 6 & Architectural Invariant #8).
    let gc_timer_token = loop_handle
        .insert_source(
            Timer::from_duration(TEXTURE_CACHE_GC_PERIOD),
            |_, (), state| {
                if let Backend::Tty(ref mut tty) = state.backend
                    && tty.session_active
                    && !tty.is_suspending
                    && let Err(err) = tty.gpus.cleanup_texture_cache()
                {
                    tracing::debug!(error = ?err, "1 Hz texture cache cleanup warning");
                }
                TimeoutAction::ToDuration(TEXTURE_CACHE_GC_PERIOD)
            },
        )
        .ok();

    let sleep_monitor = SleepMonitor::start(loop_handle);
    let disable_direct_scanout = std::env::var_os("SOOPR_DISABLE_DIRECT_SCANOUT").is_some();

    tracing::info!(
        seat = %seat_name,
        ?render_gpu,
        mono_us = crate::monotonic_us(),
        discovered_gpus = initial_devices.len(),
        disable_direct_scanout,
        "Initialized bare-metal TTY session (`libseat` + `udev` + `libinput`)"
    );

    Ok((
        TtyBackend {
            session,
            libinput: libinput_context,
            input_devices: Vec::new(),
            render_gpu,
            gpus,
            devices: IndexMap::new(),
            session_active,
            is_suspending: false,
            ignore_bogus_vblank: false,
            any_output_awake: false,
            disable_direct_scanout,
            pending_disabled_globals: Vec::new(),
            sleep_monitor,
            gc_timer_token,
        },
        initial_devices,
    ))
}

/// Opens all initially discovered DRM cards (render GPU first), publishes `wl_shm` formats,
/// `linux-dmabuf` default feedback, and `linux-drm-syncobj-v1` (gated by `supports_syncobj_eventfd`).
pub fn initialize_tty_gpus_and_globals(
    state: &mut State,
    mut initial_devices: Vec<(DrmNode, PathBuf)>,
) -> Result<(), String> {
    let render_gpu = match &state.backend {
        Backend::Tty(tty) => tty.render_gpu,
        Backend::Winit(_) => return Ok(()),
        #[cfg(test)]
        Backend::Headless => return Ok(()),
    };

    // Sort so the primary/render GPU card initializes first before any secondary display-only GPUs.
    initial_devices.sort_by_key(|(node, _)| usize::from(prefer_render_node(*node) != render_gpu));

    let mut opened_any = false;
    let mut last_err = String::from("no DRM device nodes enumerated");

    for (node, path) in initial_devices {
        match add_drm_device(state, node, &path) {
            Ok(()) => {
                opened_any = true;
            }
            Err(err) => {
                tracing::warn!(?node, path = %path.display(), error = %err, "Skipping DRM device during startup");
                last_err = err;
            }
        }
    }

    if !opened_any {
        return Err(format!(
            "failed to initialize any DRM/KMS GPU device: {last_err}"
        ));
    }

    let (shm_formats, dmabuf_formats, render_dev_id, syncobj_import_fd) = {
        let Backend::Tty(ref mut tty) = state.backend else {
            return Ok(());
        };
        let mut renderer = tty.gpus.single_renderer(&tty.render_gpu).map_err(|err| {
            format!(
                "failed to acquire primary GLES renderer ({:?}): {err}",
                tty.render_gpu
            )
        })?;

        if let Err(err) = renderer.bind_wl_display(&state.core.display_handle) {
            tracing::debug!(error = ?err, "Optional EGL wl_drm binding skipped; using linux-dmabuf");
        }

        let shm = renderer.shm_formats();
        let dma = renderer.dmabuf_formats();
        drop(renderer);

        let import_fd = tty
            .devices
            .values()
            .find(|d| d.render_node == Some(tty.render_gpu))
            .or_else(|| tty.devices.values().next())
            .map(|d| d.drm_output_manager.device().device_fd().clone());

        (shm, dma, tty.render_gpu.dev_id(), import_fd)
    };

    state.core.protocols.shm_state.update_formats(shm_formats);

    if let Ok(default_feedback) =
        DmabufFeedbackBuilder::new(render_dev_id, dmabuf_formats.clone()).build()
    {
        let _dmabuf_global = state
            .core
            .protocols
            .dmabuf_state
            .create_global_with_default_feedback::<State>(
                &state.core.display_handle,
                &default_feedback,
            );
    } else {
        let _dmabuf_global = state
            .core
            .protocols
            .dmabuf_state
            .create_global::<State>(&state.core.display_handle, dmabuf_formats);
    }

    // Gate `linux-drm-syncobj-v1` strictly behind `supports_syncobj_eventfd(&drm_fd)` (`01_ARCHITECTURE.md` §5.2).
    if let Some(import_fd) = syncobj_import_fd {
        if supports_syncobj_eventfd(&import_fd) {
            let syncobj = DrmSyncobjState::new::<State>(&state.core.display_handle, import_fd);
            state.core.protocols.drm_syncobj_state = Some(syncobj);
            tracing::info!(
                "Enabled `linux-drm-syncobj-v1` explicit synchronization (`supports_syncobj_eventfd = true`)"
            );
        } else {
            tracing::info!(
                "Kernel/DRM driver does not support `syncobj_eventfd`; keeping `linux-drm-syncobj-v1` unexposed"
            );
        }
    }

    Ok(())
}

/// Synchronizes hardware CRTC DPMS states, `early_import_if_awake` OOM cutoff, and dual frame
/// callback draining after `sooprctl dispatch dpms on|off|toggle`.
pub fn apply_tty_dpms_state(state: &mut State) {
    let mut any_woke = false;
    {
        let Backend::Tty(ref mut tty) = state.backend else {
            return;
        };
        let was_any_awake = tty.any_output_awake;
        let now_any_awake = state.core.outputs.values().any(|rt| rt.dpms_on);
        tty.any_output_awake = now_any_awake;
        if !was_any_awake && now_any_awake {
            any_woke = true;
        }

        for dev in tty.devices.values_mut() {
            for surf in dev.surfaces.values_mut() {
                let is_on = state
                    .core
                    .outputs
                    .get(surf.output_id)
                    .is_some_and(|rt| rt.dpms_on);
                if !is_on {
                    if let Some(out_rt) = state.core.outputs.get_mut(surf.output_id) {
                        out_rt.redraw_state.reset_to_idle(&state.core.loop_handle);
                    }
                    surf.direct_scanout_active = false;
                    if tty.session_active && !tty.is_suspending {
                        let _ = surf.drm_output.with_compositor(|c| c.clear());
                    }
                } else if any_woke {
                    surf.drm_output.reset_buffers();
                }
            }
        }
    }

    if any_woke {
        drain_current_and_pending_frame_callbacks(&state.core);
    }
    state.refresh_idle_inhibition();
    state.schedule_all_outputs_redraw();
}

fn handle_vt_pause(state: &mut State) {
    tracing::info!(
        mono_us = crate::monotonic_us(),
        "VT session paused (switching away from compositor VT)"
    );
    state.release_all_pressed_keys();

    for (_, out_rt) in &mut state.core.outputs {
        out_rt.redraw_state.reset_to_idle(&state.core.loop_handle);
    }

    let Backend::Tty(ref mut tty) = state.backend else {
        return;
    };
    tty.session_active = false;
    tty.libinput.suspend();

    for (node, dev) in &mut tty.devices {
        dev.active_leases.clear();
        if let Some(lease_state) = state.core.protocols.drm_lease_states.get_mut(node) {
            lease_state.suspend();
        }
        dev.drm_output_manager.pause();
    }
}

fn handle_vt_activate(state: &mut State) {
    tracing::info!(
        mono_us = crate::monotonic_us(),
        "VT session activated (resuming DRM master & libinput)"
    );
    let nodes: Vec<DrmNode> = {
        let Backend::Tty(ref mut tty) = state.backend else {
            return;
        };
        tty.session_active = true;
        tty.ignore_bogus_vblank = true;

        if !tty.is_suspending {
            if let Err(err) = tty.libinput.resume() {
                tracing::error!(error = ?err, "Failed to resume libinput on VT activate");
            }

            for (node, dev) in &mut tty.devices {
                let mut locked = dev.drm_output_manager.lock();
                if let Err(err) = locked.activate(false) {
                    tracing::warn!(
                        ?node,
                        error = %err,
                        "DRM activate(false) failed after VT switch; resetting device state"
                    );
                    let _ = locked.activate(true);
                }
                drop(locked);

                if let Some(lease_state) = state.core.protocols.drm_lease_states.get_mut(node) {
                    lease_state.resume::<State>();
                }
                for surf in dev.surfaces.values_mut() {
                    surf.drm_output.reset_buffers();
                    surf.direct_scanout_active = false;
                }
            }
        }
        tty.any_output_awake = state.core.outputs.values().any(|rt| rt.dpms_on);
        tty.devices.keys().copied().collect()
    };

    for (_, out_rt) in &mut state.core.outputs {
        out_rt.damage_tracker = OutputDamageTracker::from_output(&out_rt.output);
        out_rt.redraw_state.reset_to_idle(&state.core.loop_handle);
    }

    for node in nodes {
        rescan_drm_device(state, node);
    }

    drain_current_and_pending_frame_callbacks(&state.core);
    state.schedule_all_outputs_redraw();
}
