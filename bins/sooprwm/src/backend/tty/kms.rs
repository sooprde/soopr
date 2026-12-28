//! DRM/KMS Device Lifecycle, Hybrid-GPU `DmabufFeedback`, EDID, Hotplug & VBlank Engine (M4).

use std::{fs, io, path::Path, time::Duration};

use indexmap::IndexMap;
use smallvec::SmallVec;
use smithay::{
    backend::{
        SwapBuffersError,
        allocator::{
            Fourcc, Modifier,
            format::FormatSet,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmAccessError, DrmDevice, DrmDeviceFd, DrmError, DrmEvent, DrmEventMetadata,
            DrmEventTime, DrmNode, DrmSurface, NodeType,
            compositor::{FrameError, PrimaryPlaneElement, RenderFrameError},
            exporter::gbm::{GbmFramebufferExporter, NodeFilter},
            output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements},
        },
        egl::{EGLDevice, EGLDisplay},
        renderer::{
            ImportDma,
            damage::{Error as OutputDamageTrackerError, OutputDamageTracker},
            gles::GlesRenderer,
            multigpu::{GpuManager, MultiRenderer, gbm::GbmGlesBackend},
        },
        session::Session,
    },
    desktop::utils::OutputPresentationFeedback,
    output::{Mode as WlMode, Output, PhysicalProperties, Scale},
    reexports::{
        calloop::{
            RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        drm::{
            Device as BasicDrmDevice,
            control::{Device as ControlDevice, Mode as DrmMode, ModeTypeFlags, connector, crtc},
        },
        rustix::fs::OFlags,
        wayland_protocols::wp::{
            linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1,
            presentation_time::server::wp_presentation_feedback,
        },
    },
    utils::{Clock, DeviceFd, Monotonic, Time, Transform},
    wayland::{
        dmabuf::DmabufFeedbackBuilder,
        drm_lease::{DrmLease, DrmLeaseState},
        presentation::Refresh,
    },
};
use smithay_drm_extras::drm_scanner::{DrmScanEvent, DrmScanner};
use soopr_config::{OutputConfigEntry, OutputModeSelector, OutputTransformSpec, SooprConfig};
use soopr_core::{
    animation::AnimTrack,
    geometry::{LogicalRect, OutputScale},
    id::OutputId,
    layout::LayoutOp,
};

use crate::{
    backend::{
        Backend, RedrawState,
        tty::scanout::{
            evaluate_desired_vrr, frame_flags_for_scene, observe_direct_scanout_transition,
            sync_compositor_vrr,
        },
    },
    protocols::session::FAIL_CLOSED_LOCK_BACKDROP,
    render::{
        SooprRenderElement, SurfaceDmabufFeedback, blur::OutputBlurState,
        build_tty_output_render_elements, create_default_cursor_buffer,
        fallback_presentation_flags, flush_unblocked_clients, init_output_scratch,
        post_render_output, pre_repaint_output,
    },
    state::{OutputRuntime, State},
};

/// Grace period (`5 seconds`) before destroying an unplugged `wl_output` Wayland global so clients
/// with in-flight requests do not hit invalid-object protocol errors (`01_ARCHITECTURE.md` §4.2 item 2).
const OUTPUT_GLOBAL_DESTROY_DELAY: Duration = Duration::from_secs(5);

/// Primary KMS color formats including alpha formats (`Abgr8888`, `Argb8888`) alongside 10-bit and
/// opaque formats (`01_ARCHITECTURE.md` §4.3 VirGL + HDR-ready contract).
const SUPPORTED_COLOR_FORMATS: &[Fourcc] = &[
    Fourcc::Abgr2101010,
    Fourcc::Argb2101010,
    Fourcc::Abgr8888,
    Fourcc::Argb8888,
    Fourcc::Xbgr2101010,
    Fourcc::Xrgb2101010,
    Fourcc::Xbgr8888,
    Fourcc::Xrgb8888,
];

const SUPPORTED_COLOR_FORMATS_8BIT: &[Fourcc] = &[
    Fourcc::Abgr8888,
    Fourcc::Argb8888,
    Fourcc::Xbgr8888,
    Fourcc::Xrgb8888,
];

pub type TtyGbmBackend = GbmGlesBackend<GlesRenderer, DrmDeviceFd>;
pub type TtyRenderer<'a> = MultiRenderer<'a, 'a, TtyGbmBackend, TtyGbmBackend>;
pub type TtyDrmOutputManager = DrmOutputManager<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    Option<OutputPresentationFeedback>,
    DrmDeviceFd,
>;
pub type TtyDrmOutput = DrmOutput<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    Option<OutputPresentationFeedback>,
    DrmDeviceFd,
>;

/// Per-CRTC active KMS output surface owned by a [`TtyDeviceBackend`].
pub struct DrmSurfaceData {
    pub output_id: OutputId,
    pub connector: connector::Handle,
    #[expect(
        dead_code,
        reason = "Stored for diagnostics and hotplug mode validation"
    )]
    pub crtc: crtc::Handle,
    pub render_node: Option<DrmNode>,
    pub drm_output: TtyDrmOutput,
    pub dmabuf_feedback: Option<SurfaceDmabufFeedback>,
    pub cursor_buffer: crate::render::CursorBuffer,
    pub cursor_scale_milli: u32,
    pub vrr_active: bool,
    pub direct_scanout_active: bool,
    first_queued: bool,
    first_presented: bool,
}

/// Per-GPU (`cardN`) KMS device state managed inside [`crate::backend::tty::TtyBackend`].
pub struct TtyDeviceBackend {
    #[expect(dead_code, reason = "Identifies owning DRM card node")]
    pub node: DrmNode,
    pub render_node: Option<DrmNode>,
    pub registration_token: RegistrationToken,
    pub drm_output_manager: TtyDrmOutputManager,
    pub drm_scanner: DrmScanner,
    pub surfaces: IndexMap<crtc::Handle, DrmSurfaceData>,
    pub non_desktop_connectors: Vec<(connector::Handle, crtc::Handle)>,
    pub active_leases: Vec<DrmLease>,
}

/// Resolves the preferred render `DrmNode` from `general.render_drm_device` (supporting stable udev
/// symlinks such as `/dev/dri/by-path/pci-...-render`), falling back to `udev::primary_gpu` and
/// finally the first enumerated DRM card (`01_ARCHITECTURE.md` §4.3).
#[must_use]
pub fn resolve_render_drm_node(
    configured_path: Option<&str>,
    primary_gpu_path: Option<&Path>,
    enumerated_nodes: &[DrmNode],
) -> Option<DrmNode> {
    if let Some(raw) = configured_path.map(str::trim).filter(|s| !s.is_empty()) {
        match resolve_path_to_render_or_card_node(Path::new(raw)) {
            Ok(node) => {
                tracing::info!(
                    configured = %raw,
                    ?node,
                    "Selected render GPU from `general.render_drm_device`"
                );
                return Some(node);
            }
            Err(err) => {
                tracing::warn!(
                    configured = %raw,
                    error = %err,
                    "`general.render_drm_device` could not be resolved; falling back to primary GPU"
                );
            }
        }
    }

    if let Some(primary) = primary_gpu_path {
        match resolve_path_to_render_or_card_node(primary) {
            Ok(node) => return Some(node),
            Err(err) => {
                tracing::warn!(
                    primary = %primary.display(),
                    error = %err,
                    "Failed to resolve udev primary GPU node; trying enumerated DRM nodes"
                );
            }
        }
    }

    enumerated_nodes.first().map(|&n| prefer_render_node(n))
}

fn resolve_path_to_render_or_card_node(path: &Path) -> Result<DrmNode, String> {
    let canonical = fs::canonicalize(path)
        .map_err(|err| format!("canonicalize `{}` failed: {err}", path.display()))?;
    let node = DrmNode::from_path(&canonical)
        .map_err(|err| format!("DrmNode::from_path `{}` failed: {err}", canonical.display()))?;
    Ok(prefer_render_node(node))
}

#[must_use]
pub fn prefer_render_node(node: DrmNode) -> DrmNode {
    if node.ty() == NodeType::Render {
        return node;
    }
    node.node_with_type(NodeType::Render)
        .and_then(Result::ok)
        .unwrap_or(node)
}

/// Pure predicate detecting `SimpleCrtcMapper` CRTC reservation leaks (`01_ARCHITECTURE.md` §4.2 item 3):
/// when at least one connected connector failed to receive a CRTC despite `total_connected <= hardware_crtcs`.
#[must_use]
pub const fn should_reconstruct_drm_scanner(
    unmapped_connected_count: usize,
    total_connected_count: usize,
    hardware_crtc_count: usize,
) -> bool {
    unmapped_connected_count > 0
        && hardware_crtc_count > 0
        && total_connected_count <= hardware_crtc_count
}

/// Maps `soopr_config::OutputTransformSpec` (`"normal"`, `"90"`, `"180"`, `"270"`, `"flipped-*"`)
/// to Smithay's `Transform`.
#[must_use]
pub const fn map_output_transform(spec: OutputTransformSpec) -> Transform {
    match spec {
        OutputTransformSpec::Normal => Transform::Normal,
        OutputTransformSpec::Rotate90 => Transform::_90,
        OutputTransformSpec::Rotate180 => Transform::_180,
        OutputTransformSpec::Rotate270 => Transform::_270,
        OutputTransformSpec::Flipped => Transform::Flipped,
        OutputTransformSpec::Flipped90 => Transform::Flipped90,
        OutputTransformSpec::Flipped180 => Transform::Flipped180,
        OutputTransformSpec::Flipped270 => Transform::Flipped270,
    }
}

/// Lightweight mode summary used by [`select_mode_index`] so mode matching can be unit-tested cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeCandidate {
    pub width: u16,
    pub height: u16,
    pub refresh_mhz: u32,
    pub is_preferred: bool,
}

impl ModeCandidate {
    #[must_use]
    pub fn from_drm_mode(mode: &DrmMode) -> Self {
        let (width, height) = mode.size();
        let refresh_mhz = compute_drm_mode_refresh_mhz(mode);
        let is_preferred = mode.mode_type().contains(ModeTypeFlags::PREFERRED);
        Self {
            width,
            height,
            refresh_mhz,
            is_preferred,
        }
    }
}

#[must_use]
pub fn compute_drm_mode_refresh_mhz(mode: &DrmMode) -> u32 {
    let clock_khz = u64::from(mode.clock());
    let htotal = u64::from(mode.hsync().2);
    let vtotal = u64::from(mode.vsync().2);
    if clock_khz > 0 && htotal > 0 && vtotal > 0 {
        let denom = htotal.saturating_mul(vtotal);
        let mhz = clock_khz.saturating_mul(1_000_000) / denom;
        if let Ok(v) = u32::try_from(mhz)
            && v > 0
        {
            return v;
        }
    }
    mode.vrefresh().saturating_mul(1_000).max(60_000)
}

/// Selects the best mode index from `candidates` matching `selector`, falling back cleanly to the
/// preferred/highest mode when an exact resolution is unavailable on the monitor.
#[must_use]
pub fn select_mode_index(
    candidates: &[ModeCandidate],
    selector: OutputModeSelector,
) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }

    let pick_preferred_or_best = || -> Option<usize> {
        if let Some(idx) = candidates.iter().position(|c| c.is_preferred) {
            return Some(idx);
        }
        candidates
            .iter()
            .enumerate()
            .max_by_key(|(_, c)| {
                (
                    u64::from(c.width).saturating_mul(u64::from(c.height)),
                    c.refresh_mhz,
                )
            })
            .map(|(idx, _)| idx)
    };

    match selector {
        OutputModeSelector::Preferred => pick_preferred_or_best(),
        OutputModeSelector::Resolution { width, height } => candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| c.width == width && c.height == height)
            .max_by_key(|(_, c)| (c.refresh_mhz, c.is_preferred))
            .map(|(idx, _)| idx)
            .or_else(pick_preferred_or_best),
        OutputModeSelector::ResolutionRefresh {
            width,
            height,
            refresh_mhz,
        } => candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| c.width == width && c.height == height)
            .min_by_key(|(_, c)| c.refresh_mhz.abs_diff(refresh_mhz))
            .map(|(idx, _)| idx)
            .or_else(pick_preferred_or_best),
    }
}

#[must_use]
pub fn select_drm_mode(modes: &[DrmMode], selector: OutputModeSelector) -> Option<DrmMode> {
    let candidates: SmallVec<[ModeCandidate; 32]> =
        modes.iter().map(ModeCandidate::from_drm_mode).collect();
    let idx = select_mode_index(&candidates, selector)?;
    modes.get(idx).copied()
}

/// Opens a DRM card device via `libseat`, registers its `DrmDeviceNotifier` in `calloop`,
/// initializes its `GbmDevice` + `GbmFramebufferExporter` (`NodeFilter`) + `DrmOutputManager`,
/// registers `wp-drm-lease-v1`, and scans initial connectors.
pub fn add_drm_device(state: &mut State, node: DrmNode, path: &Path) -> Result<(), String> {
    let (drm, notifier, gbm, dev_render_node, allocator, exporter, render_formats) = {
        let Backend::Tty(ref mut tty) = state.backend else {
            return Err(String::from("add_drm_device called on non-TTY backend"));
        };

        let fd = tty
            .session
            .open(
                path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .map_err(|err| format!("libseat open `{}` failed: {err}", path.display()))?;
        let drm_fd = DrmDeviceFd::new(DeviceFd::from(fd));

        let (drm, notifier) = DrmDevice::new(drm_fd.clone(), true)
            .map_err(|err| format!("DrmDevice::new `{}` failed: {err}", path.display()))?;
        let gbm = GbmDevice::new(drm_fd)
            .map_err(|err| format!("GbmDevice::new `{}` failed: {err}", path.display()))?;

        let is_primary_target =
            prefer_render_node(node) == tty.render_gpu || tty.devices.is_empty();

        let dev_render_node = {
            // SAFETY: `gbm` wraps a live DRM fd kept open for the lifetime of the device.
            let egl_res = unsafe { EGLDisplay::new(gbm.clone()) };
            match egl_res {
                Ok(egl_display) => match EGLDevice::device_for_display(&egl_display) {
                    Ok(egl_dev) => {
                        if egl_dev.is_software() && !is_primary_target {
                            tracing::info!(
                                ?node,
                                "Secondary DRM device uses software EGL; treating as display-only target"
                            );
                            None
                        } else {
                            let rnode = egl_dev
                                .try_get_render_node()
                                .ok()
                                .flatten()
                                .unwrap_or_else(|| prefer_render_node(node));
                            match tty.gpus.as_mut().add_node(rnode, gbm.clone()) {
                                Ok(()) => Some(rnode),
                                Err(err) => {
                                    tracing::warn!(?node, ?rnode, error = %err, "Failed to add GBM node to GpuManager");
                                    None
                                }
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(?node, error = %err, "Failed to query EGLDevice for DRM node");
                        None
                    }
                },
                Err(err) => {
                    tracing::warn!(?node, error = %err, "EGLDisplay unavailable on DRM node (display-only device)");
                    None
                }
            }
        };

        // If `tty.render_gpu` had not been added yet (e.g. render_gpu pointed to a renderD node whose
        // card node was just opened), align `tty.render_gpu` if needed.
        if is_primary_target
            && let Some(rnode) = dev_render_node
            && tty.gpus.single_renderer(&tty.render_gpu).is_err()
        {
            tty.render_gpu = rnode;
        }

        let allocator = if dev_render_node.is_some() {
            GbmAllocator::new(
                gbm.clone(),
                GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
            )
        } else {
            tty.devices
                .values()
                .find(|b| b.render_node == Some(tty.render_gpu) || b.render_node.is_some())
                .map(|b| b.drm_output_manager.allocator().clone())
                .unwrap_or_else(|| {
                    GbmAllocator::new(
                        gbm.clone(),
                        GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
                    )
                })
        };

        // Configure `GbmFramebufferExporter` with `NodeFilter` (`01_ARCHITECTURE.md` §4.3).
        let exporter_filter: NodeFilter = dev_render_node.into();
        let exporter = GbmFramebufferExporter::new(gbm.clone(), exporter_filter);

        let renderer_lookup_node = dev_render_node.unwrap_or(tty.render_gpu);
        let render_formats = match tty.gpus.single_renderer(&renderer_lookup_node) {
            Ok(mut renderer) => renderer
                .as_mut()
                .egl_context()
                .dmabuf_render_formats()
                .iter()
                .filter(|fmt| dev_render_node.is_some() || fmt.modifier == Modifier::Linear)
                .copied()
                .collect::<FormatSet>(),
            Err(err) => {
                return Err(format!(
                    "failed to obtain GLES renderer for `{}` ({renderer_lookup_node:?}): {err}",
                    path.display()
                ));
            }
        };

        (
            drm,
            notifier,
            gbm,
            dev_render_node,
            allocator,
            exporter,
            render_formats,
        )
    };

    let registration_token = state
        .core
        .loop_handle
        .insert_source(notifier, move |event, metadata, state| match event {
            DrmEvent::VBlank(crtc) => {
                on_drm_vblank(state, node, crtc, *metadata);
            }
            DrmEvent::Error(err) => {
                tracing::error!(?node, error = %err, "DRM device event error");
            }
        })
        .map_err(|err| format!("failed to insert DrmDeviceNotifier in calloop: {err}"))?;

    let color_formats = if std::env::var_os("SOOPR_DISABLE_10BIT").is_some() {
        SUPPORTED_COLOR_FORMATS_8BIT
    } else {
        SUPPORTED_COLOR_FORMATS
    };

    let drm_output_manager = DrmOutputManager::new(
        drm,
        allocator,
        exporter,
        Some(gbm),
        color_formats.iter().copied(),
        render_formats,
    );

    if !state.core.protocols.drm_lease_states.contains_key(&node) {
        match DrmLeaseState::new::<State>(&state.core.display_handle, &node) {
            Ok(lease_state) => {
                state
                    .core
                    .protocols
                    .drm_lease_states
                    .insert(node, lease_state);
            }
            Err(err) => {
                tracing::debug!(
                    ?node,
                    error = %err,
                    "DRM lease global skipped for device (non-master/unsupported)"
                );
            }
        }
    }

    if let Backend::Tty(ref mut tty) = state.backend {
        tty.devices.insert(
            node,
            TtyDeviceBackend {
                node,
                render_node: dev_render_node,
                registration_token,
                drm_output_manager,
                drm_scanner: DrmScanner::new(),
                surfaces: IndexMap::new(),
                non_desktop_connectors: Vec::new(),
                active_leases: Vec::new(),
            },
        );
    }

    rescan_drm_device(state, node);
    Ok(())
}

/// Removes an unplugged DRM GPU device (`eGPU` disconnect), tearing down all outputs, leases,
/// and GBM/GLES resources cleanly.
pub fn remove_drm_device(state: &mut State, node: DrmNode) {
    let crtcs_to_remove: Vec<(connector::Info, crtc::Handle)> = {
        let Backend::Tty(ref tty) = state.backend else {
            return;
        };
        let Some(dev) = tty.devices.get(&node) else {
            return;
        };
        dev.drm_scanner
            .crtcs()
            .map(|(info, crtc)| (info.clone(), crtc))
            .collect()
    };

    for (conn_info, crtc) in crtcs_to_remove {
        connector_disconnected(state, node, &conn_info, Some(crtc));
    }

    if let Backend::Tty(ref mut tty) = state.backend
        && let Some(mut removed) = tty.devices.shift_remove(&node)
    {
        removed.active_leases.clear();
        if let Some(lease_state) = state.core.protocols.drm_lease_states.get_mut(&node) {
            lease_state.suspend();
            lease_state.disable_global::<State>();
        }
        if let Some(rnode) = removed.render_node {
            if let Ok(mut renderer) = tty.gpus.single_renderer(&rnode) {
                state.core.shaders.destroy_context(renderer.as_mut());
            }
            tty.gpus.as_mut().remove_node(&rnode);
        }
        let _ = tty.gpus.cleanup_texture_cache();
        state.core.loop_handle.remove(removed.registration_token);
        tty.any_output_awake = state.core.outputs.values().any(|rt| rt.dpms_on);
        tracing::info!(?node, "Removed DRM GPU device cleanly");
    }
}

/// Scans connectors on `node` for hotplug `Connected`, `Disconnected`, and `Changed` events,
/// automatically reconstructing `DrmScanner` if `SimpleCrtcMapper` leaks CRTC assignments
/// (`01_ARCHITECTURE.md` §4.2 item 3).
pub fn rescan_drm_device(state: &mut State, node: DrmNode) {
    let scan_events: Vec<DrmScanEvent> = {
        let Backend::Tty(ref mut tty) = state.backend else {
            return;
        };
        if !tty.session_active || tty.is_suspending {
            return;
        }
        let Some(dev) = tty.devices.get_mut(&node) else {
            return;
        };
        let drm_dev = dev.drm_output_manager.device();
        let hw_crtc_count = drm_dev.crtcs().len();

        let initial_scan = match dev.drm_scanner.scan_connectors(drm_dev) {
            Ok(res) => res,
            Err(err) => {
                tracing::warn!(?node, error = %err, "Failed to scan DRM connectors");
                return;
            }
        };

        let unmapped_connected = dev
            .drm_scanner
            .connectors()
            .values()
            .filter(|c| c.state() == connector::State::Connected)
            .filter(|c| dev.drm_scanner.crtc_for_connector(&c.handle()).is_none())
            .count();
        let total_connected = dev
            .drm_scanner
            .connectors()
            .values()
            .filter(|c| c.state() == connector::State::Connected)
            .count();

        if should_reconstruct_drm_scanner(unmapped_connected, total_connected, hw_crtc_count) {
            tracing::warn!(
                ?node,
                unmapped_connected,
                total_connected,
                hw_crtc_count,
                "Detected unmapped connector despite free hardware CRTCs; reconstructing DrmScanner"
            );
            let mut fresh_scanner = DrmScanner::new();
            match fresh_scanner.scan_connectors(drm_dev) {
                Ok(fresh_res) => {
                    let mut events: Vec<DrmScanEvent> = initial_scan
                        .disconnected
                        .into_iter()
                        .map(|(connector, crtc)| DrmScanEvent::Disconnected { connector, crtc })
                        .collect();

                    // Reconcile any active CRTC whose connector changed during reconstruction.
                    for (&active_crtc, surf) in &dev.surfaces {
                        let mapped_now = fresh_scanner.crtc_for_connector(&surf.connector);
                        if mapped_now != Some(active_crtc)
                            && let Some(info) = fresh_scanner.connectors().get(&surf.connector)
                        {
                            events.push(DrmScanEvent::Disconnected {
                                connector: info.clone(),
                                crtc: Some(active_crtc),
                            });
                        }
                    }

                    for (conn_info, crtc_opt) in fresh_res.connected {
                        let already_live = crtc_opt.is_some_and(|c| {
                            dev.surfaces
                                .get(&c)
                                .is_some_and(|s| s.connector == conn_info.handle())
                        });
                        if !already_live {
                            events.push(DrmScanEvent::Connected {
                                connector: conn_info,
                                crtc: crtc_opt,
                            });
                        }
                    }
                    dev.drm_scanner = fresh_scanner;
                    events
                }
                Err(err) => {
                    tracing::warn!(?node, error = %err, "Fresh DrmScanner scan failed; using initial scan");
                    initial_scan.into_iter().collect()
                }
            }
        } else {
            initial_scan.into_iter().collect()
        }
    };

    for event in scan_events {
        match event {
            DrmScanEvent::Disconnected { connector, crtc } => {
                connector_disconnected(state, node, &connector, crtc);
            }
            DrmScanEvent::Connected {
                connector,
                crtc: Some(crtc),
            } => {
                connector_connected(state, node, &connector, crtc);
            }
            DrmScanEvent::Changed {
                connector,
                crtc: Some(crtc),
            } => {
                connector_changed(state, node, &connector, crtc);
            }
            DrmScanEvent::Connected {
                connector,
                crtc: None,
            }
            | DrmScanEvent::Changed {
                connector,
                crtc: None,
            } => {
                tracing::warn!(
                    ?node,
                    connector = ?connector.handle(),
                    "Connector connected/changed but no hardware CRTC is available"
                );
            }
        }
    }
}

fn connector_connected(
    state: &mut State,
    node: DrmNode,
    connector: &connector::Info,
    crtc: crtc::Handle,
) {
    let output_name = format!(
        "{}-{}",
        connector.interface().as_str(),
        connector.interface_id()
    );

    // Read `non-desktop` property & EDID (`libdisplay-info`) from DRM connector.
    let (non_desktop, make, model, serial_number) = {
        let Backend::Tty(ref tty) = state.backend else {
            return;
        };
        let Some(dev) = tty.devices.get(&node) else {
            return;
        };
        if dev.surfaces.contains_key(&crtc) {
            return;
        }
        let drm_dev = dev.drm_output_manager.device();
        let is_non_desktop = query_connector_non_desktop(drm_dev, connector.handle());
        let edid = connector_edid(drm_dev, connector.handle());
        let make = edid
            .as_ref()
            .and_then(|i| i.make())
            .unwrap_or_else(|| String::from("Unknown"));
        let model = edid
            .as_ref()
            .and_then(|i| i.model())
            .unwrap_or_else(|| String::from("Unknown"));
        let serial = edid
            .as_ref()
            .and_then(|i| i.serial())
            .unwrap_or_else(|| String::from("Unknown"));
        (is_non_desktop, make, model, serial)
    };

    // VR / HMD `non-desktop` connectors are exposed exclusively via `wp-drm-lease-v1` (`01_ARCHITECTURE.md` §5.2).
    if non_desktop {
        tracing::info!(
            connector = %output_name,
            ?crtc,
            make = %make,
            model = %model,
            "Non-desktop VR connector detected; advertising on wp-drm-lease-v1"
        );
        if let Backend::Tty(ref mut tty) = state.backend
            && let Some(dev) = tty.devices.get_mut(&node)
        {
            dev.non_desktop_connectors.push((connector.handle(), crtc));
        }
        if let Some(lease_state) = state.core.protocols.drm_lease_states.get_mut(&node) {
            lease_state.add_connector::<State>(
                connector.handle(),
                output_name,
                format!("{make} {model}"),
            );
        }
        return;
    }

    let cfg_entry = find_matching_output_config(&state.core.config, &output_name);
    let mode_selector = cfg_entry
        .and_then(|c| c.parsed_mode().ok())
        .unwrap_or(OutputModeSelector::Preferred);
    let transform = cfg_entry
        .and_then(|c| c.parsed_transform().ok())
        .map_or(Transform::Normal, map_output_transform);
    let effective_scale = cfg_entry.map_or(1.0, |c| OutputScale::new(c.scale).as_f64());

    let Some(drm_mode) = select_drm_mode(connector.modes(), mode_selector) else {
        tracing::warn!(connector = %output_name, "Connector reported 0 modes; skipping initialization");
        return;
    };
    let wl_mode = WlMode::from(drm_mode);

    let auto_x = compute_next_auto_output_x(state);
    let effective_pos = cfg_entry
        .and_then(|c| c.position)
        .map_or((auto_x, 0), |[x, y]| (x, y));

    let (phys_w, phys_h) = connector.size().unwrap_or((0, 0));
    let output = Output::new(
        output_name.clone(),
        PhysicalProperties {
            size: (
                i32::try_from(phys_w).unwrap_or(0),
                i32::try_from(phys_h).unwrap_or(0),
            )
                .into(),
            subpixel: connector.subpixel().into(),
            make: make.clone(),
            model: model.clone(),
            serial_number,
        },
    );

    for m in connector.modes() {
        output.add_mode(WlMode::from(*m));
    }
    output.set_preferred(wl_mode);
    output.change_current_state(
        Some(wl_mode),
        Some(transform),
        Some(Scale::Fractional(effective_scale)),
        Some(effective_pos.into()),
    );

    // Initialize `DrmOutput` via `DrmOutputManager::lock() -> LockedDrmOutputManager` before exposing global.
    let init_res = {
        let Backend::Tty(ref mut tty) = state.backend else {
            return;
        };
        let render_gpu = tty.render_gpu;
        let Some(dev) = tty.devices.get_mut(&node) else {
            return;
        };
        let dev_render_node = dev.render_node;
        let target_rnode = dev_render_node.unwrap_or(render_gpu);

        let drm_dev = dev.drm_output_manager.device();
        let mut planes = match drm_dev.planes(&crtc) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(output = %output_name, error = %err, "Failed to query CRTC planes");
                return;
            }
        };

        // Disable hardware overlay planes on NVIDIA proprietary driver where overlay commits break atomic KMS,
        // while preserving full primary-plane direct scanout + hardware cursor plane.
        if let Ok(driver) = drm_dev.get_driver() {
            let name_lc = driver.name().to_string_lossy().to_ascii_lowercase();
            let desc_lc = driver.description().to_string_lossy().to_ascii_lowercase();
            // Virtual cursor planes can truncate the sprite even after a successful
            // atomic test. Composite both client surfaces and XCursor images on virtio.
            if name_lc.contains("virtio") || desc_lc.contains("virtio") {
                planes.cursor.clear();
            }
            if name_lc.contains("nvidia") || desc_lc.contains("nvidia") {
                planes.overlay.clear();
            }
        }

        let mut renderer = match tty.gpus.single_renderer(&target_rnode) {
            Ok(r) => r,
            Err(err) => {
                tracing::error!(output = %output_name, error = %err, "Failed to acquire renderer for connector");
                return;
            }
        };

        let empty_elements: DrmOutputRenderElements<
            TtyRenderer<'_>,
            SooprRenderElement<TtyRenderer<'_>>,
        > = DrmOutputRenderElements::default();

        let drm_output = match dev.drm_output_manager.lock().initialize_output(
            crtc,
            drm_mode,
            &[connector.handle()],
            &output,
            Some(planes),
            &mut renderer,
            &empty_elements,
        ) {
            Ok(out) => out,
            Err(err) => {
                tracing::error!(output = %output_name, ?crtc, error = %err, "Failed to initialize KMS DrmOutput");
                return;
            }
        };
        drop(renderer);

        let dmabuf_feedback = drm_output.with_compositor(|compositor| {
            build_surface_dmabuf_feedback(
                render_gpu,
                dev_render_node,
                &mut tty.gpus,
                compositor.surface(),
            )
        });

        Some((drm_output, dev_render_node, dmabuf_feedback))
    };

    let Some((drm_output, dev_render_node, dmabuf_feedback)) = init_res else {
        return;
    };

    let global = output.create_global::<State>(&state.core.display_handle);
    let logical_rect = compute_output_logical_rect(&output, wl_mode, effective_scale);
    let damage_tracker = OutputDamageTracker::from_output(&output);
    let (render_elements_scratch, windows_scratch) = init_output_scratch();

    let output_id = state.core.outputs.insert(OutputRuntime {
        output,
        global,
        damage_tracker,
        redraw_state: RedrawState::Idle,
        dpms_on: true,
        lock_surface: None,
        lock_backdrop_buffer: smithay::backend::renderer::element::solid::SolidColorBuffer::default(
        ),
        special_dim_buffer: smithay::backend::renderer::element::solid::SolidColorBuffer::default(),
        render_elements_scratch,
        windows_scratch,
        outgoing_windows_scratch: Vec::with_capacity(24),
        blur_state: OutputBlurState::default(),
        workspace_anim: None,
        special_dim_anim: AnimTrack::settled(0.0),
        has_active_animations: false,
        xray_throttle_timer_armed: false,
    });

    let scale_milli = (effective_scale * 1_000.0).round() as u32;
    let cursor_buffer =
        create_default_cursor_buffer(effective_scale, state.core.active_theme.is_dark);

    if let Backend::Tty(ref mut tty) = state.backend {
        if let Some(dev) = tty.devices.get_mut(&node) {
            dev.surfaces.insert(
                crtc,
                DrmSurfaceData {
                    output_id,
                    connector: connector.handle(),
                    crtc,
                    render_node: dev_render_node,
                    drm_output,
                    dmabuf_feedback,
                    cursor_buffer,
                    cursor_scale_milli: scale_milli,
                    vrr_active: false,
                    direct_scanout_active: false,
                    first_queued: false,
                    first_presented: false,
                },
            );
        }
        tty.any_output_awake = true;
    }

    state.core.layout.apply(LayoutOp::AddOutput {
        id: output_id,
        logical_rect,
        scale: OutputScale::new(effective_scale),
    });

    tracing::info!(
        mono_us = crate::monotonic_us(),
        output = %output_name,
        make = %make,
        model = %model,
        mode = ?wl_mode.size,
        refresh_mhz = wl_mode.refresh,
        scale = effective_scale,
        ?transform,
        "Connected KMS display output"
    );

    state.core.ipc.mark_outputs_dirty();
    state.core.ipc.mark_workspaces_dirty();
    state.sync_layout_and_focus();
    schedule_tty_redraw(state, output_id);
}

fn connector_changed(
    state: &mut State,
    node: DrmNode,
    connector: &connector::Info,
    crtc: crtc::Handle,
) {
    let maybe_output_id = {
        let Backend::Tty(ref tty) = state.backend else {
            return;
        };
        tty.devices
            .get(&node)
            .and_then(|d| d.surfaces.get(&crtc))
            .map(|s| s.output_id)
    };

    let Some(output_id) = maybe_output_id else {
        connector_connected(state, node, connector, crtc);
        return;
    };

    let Some(out_name) = state.core.outputs.get(output_id).map(|rt| rt.output.name()) else {
        return;
    };
    let selector = find_matching_output_config(&state.core.config, &out_name)
        .and_then(|c| c.parsed_mode().ok())
        .unwrap_or(OutputModeSelector::Preferred);

    let Some(new_drm_mode) = select_drm_mode(connector.modes(), selector) else {
        return;
    };

    apply_drm_mode_on_output(
        state,
        node,
        crtc,
        output_id,
        new_drm_mode,
        Some(connector.modes()),
    );
}

fn connector_disconnected(
    state: &mut State,
    node: DrmNode,
    connector: &connector::Info,
    crtc_hint: Option<crtc::Handle>,
) {
    // 1. Check if this was a `non-desktop` VR connector.
    let was_non_desktop = {
        let Backend::Tty(ref mut tty) = state.backend else {
            return;
        };
        if let Some(dev) = tty.devices.get_mut(&node)
            && let Some(pos) = dev
                .non_desktop_connectors
                .iter()
                .position(|(h, _)| *h == connector.handle())
        {
            dev.non_desktop_connectors.remove(pos);
            true
        } else {
            false
        }
    };

    if was_non_desktop {
        if let Some(lease_state) = state.core.protocols.drm_lease_states.get_mut(&node) {
            lease_state.withdraw_connector(connector.handle());
        }
        return;
    }

    // 2. Remove `DrmSurfaceData` (dropping `DrmOutput` -> freeing swapchain & scanout DMA-BUFs).
    let removed_surface = {
        let Backend::Tty(ref mut tty) = state.backend else {
            return;
        };
        let Some(dev) = tty.devices.get_mut(&node) else {
            return;
        };
        let resolved_crtc = crtc_hint.or_else(|| {
            dev.surfaces
                .iter()
                .find_map(|(&c, s)| (s.connector == connector.handle()).then_some(c))
        });
        resolved_crtc.and_then(|c| dev.surfaces.shift_remove(&c))
    };

    let Some(surf_data) = removed_surface else {
        return;
    };
    let output_id = surf_data.output_id;
    let surf_render_node = surf_data.render_node;
    drop(surf_data);

    // 3. Deterministically close all `wlr-layer-shell` surfaces on this output (`01_ARCHITECTURE.md` §4.2 item 1),
    // release pre-allocated blur FBOs cleanly (0 VRAM leak), remove `OutputRuntime`, and schedule 5-second delayed `wl_output` global destruction (item 2).
    if let Some(mut removed_rt) = state.core.outputs.remove(output_id) {
        state.core.native.remove_output(output_id);
        let out_name = removed_rt.output.name();
        removed_rt
            .redraw_state
            .reset_to_idle(&state.core.loop_handle);
        if let Backend::Tty(ref mut tty) = state.backend {
            let rnode = surf_render_node.unwrap_or(tty.render_gpu);
            if let Ok(mut renderer) = tty.gpus.single_renderer(&rnode) {
                removed_rt
                    .blur_state
                    .destroy_with_renderer(renderer.as_mut());
            } else if let Ok(mut renderer) = tty.gpus.single_renderer(&tty.render_gpu) {
                removed_rt
                    .blur_state
                    .destroy_with_renderer(renderer.as_mut());
            }
        }
        state.cleanup_layers_for_output(&removed_rt.output);
        state.stop_capture_sessions_for_output(&removed_rt.output, output_id);
        state.mark_output_presented_while_locked(output_id);

        let global = removed_rt.global;
        state
            .core
            .display_handle
            .disable_global::<State>(global.clone());
        if let Backend::Tty(ref mut tty) = state.backend {
            tty.pending_disabled_globals.push(global.clone());
        }

        let global_for_timer = global;
        let _ = state.core.loop_handle.insert_source(
            Timer::from_duration(OUTPUT_GLOBAL_DESTROY_DELAY),
            move |_, (), state| {
                if let Backend::Tty(ref mut tty) = state.backend
                    && let Some(pos) = tty
                        .pending_disabled_globals
                        .iter()
                        .position(|g| *g == global_for_timer)
                {
                    let g = tty.pending_disabled_globals.swap_remove(pos);
                    state.core.display_handle.remove_global::<State>(g);
                }
                TimeoutAction::Drop
            },
        );

        tracing::info!(
            output = %out_name,
            remaining_outputs = state.core.outputs.len(),
            "Disconnected KMS display output; layer surfaces closed and texture cache purged"
        );
    }

    // 4. Zero-output-safe layout removal (`Layout::remove_output` parks workspaces in `detached_workspaces`).
    state
        .core
        .layout
        .apply(LayoutOp::RemoveOutput { id: output_id });

    // 5. Purge renderer texture caches and restore explicit modifiers on remaining outputs.
    if let Backend::Tty(ref mut tty) = state.backend {
        let _ = tty.gpus.cleanup_texture_cache();
        if let Some(dev) = tty.devices.get_mut(&node)
            && !dev.surfaces.is_empty()
        {
            let target_rnode = dev.render_node.unwrap_or(tty.render_gpu);
            if let Ok(mut renderer) = tty.gpus.single_renderer(&target_rnode) {
                let empty_elements: DrmOutputRenderElements<
                    TtyRenderer<'_>,
                    SooprRenderElement<TtyRenderer<'_>>,
                > = DrmOutputRenderElements::default();
                let _ = dev
                    .drm_output_manager
                    .lock()
                    .try_to_restore_modifiers(&mut renderer, &empty_elements);
            }
        }
        tty.any_output_awake = state.core.outputs.values().any(|rt| rt.dpms_on);
    }

    state.core.ipc.mark_outputs_dirty();
    state.core.ipc.mark_workspaces_dirty();
    state.sync_layout_and_focus();
}

/// Applies updated `[[output]]` mode, transform, scale, and position rules across all live KMS outputs.
pub fn apply_tty_output_configs(state: &mut State) {
    let targets: Vec<(DrmNode, crtc::Handle, OutputId, connector::Handle)> = {
        let Backend::Tty(ref tty) = state.backend else {
            return;
        };
        tty.devices
            .iter()
            .flat_map(|(&node, dev)| {
                dev.surfaces
                    .iter()
                    .map(move |(&crtc, s)| (node, crtc, s.output_id, s.connector))
            })
            .collect()
    };

    for (node, crtc, output_id, conn_handle) in targets {
        let Some(out_name) = state.core.outputs.get(output_id).map(|rt| rt.output.name()) else {
            continue;
        };
        let Some(cfg_entry) = find_matching_output_config(&state.core.config, &out_name).cloned()
        else {
            continue;
        };

        let new_transform = cfg_entry
            .parsed_transform()
            .map_or(Transform::Normal, map_output_transform);
        let new_scale = OutputScale::new(cfg_entry.scale).as_f64();
        let new_loc = cfg_entry.position.map(|[x, y]| (x, y).into());

        if let Some(out_rt) = state.core.outputs.get_mut(output_id) {
            out_rt.output.change_current_state(
                None,
                Some(new_transform),
                Some(Scale::Fractional(new_scale)),
                new_loc,
            );
            out_rt.damage_tracker = OutputDamageTracker::from_output(&out_rt.output);
        }

        let scale_milli = (new_scale * 1_000.0).round() as u32;
        let maybe_selected_mode = {
            let Backend::Tty(ref mut tty) = state.backend else {
                return;
            };
            let Some(dev) = tty.devices.get_mut(&node) else {
                continue;
            };
            if let Some(surf) = dev.surfaces.get_mut(&crtc)
                && surf.cursor_scale_milli != scale_milli
            {
                surf.cursor_scale_milli = scale_milli;
                surf.cursor_buffer =
                    create_default_cursor_buffer(new_scale, state.core.active_theme.is_dark);
            }
            let selector = cfg_entry
                .parsed_mode()
                .unwrap_or(OutputModeSelector::Preferred);
            dev.drm_output_manager
                .device()
                .get_connector(conn_handle, false)
                .ok()
                .and_then(|info| select_drm_mode(info.modes(), selector))
        };

        if let Some(drm_mode) = maybe_selected_mode {
            apply_drm_mode_on_output(state, node, crtc, output_id, drm_mode, None);
        } else if let Some(out_rt) = state.core.outputs.get(output_id)
            && let Some(cur_mode) = out_rt.output.current_mode()
        {
            let rect = compute_output_logical_rect(&out_rt.output, cur_mode, new_scale);
            state.core.layout.apply(LayoutOp::UpdateOutput {
                id: output_id,
                logical_rect: rect,
                scale: OutputScale::new(new_scale),
            });
            state.configure_lock_surface_for_output(output_id);
            state.refresh_output_capture_constraints(output_id);
        }
    }
}

fn apply_drm_mode_on_output(
    state: &mut State,
    node: DrmNode,
    crtc: crtc::Handle,
    output_id: OutputId,
    new_drm_mode: DrmMode,
    updated_modes: Option<&[DrmMode]>,
) {
    {
        let Backend::Tty(ref mut tty) = state.backend else {
            return;
        };
        let Some(dev) = tty.devices.get_mut(&node) else {
            return;
        };
        let Some(surf) = dev.surfaces.get_mut(&crtc) else {
            return;
        };
        let current_drm_mode = surf.drm_output.with_compositor(|c| c.pending_mode());
        if current_drm_mode != new_drm_mode {
            let target_rnode = surf.render_node.unwrap_or(tty.render_gpu);
            if let Ok(mut renderer) = tty.gpus.single_renderer(&target_rnode) {
                let empty_elements: DrmOutputRenderElements<
                    TtyRenderer<'_>,
                    SooprRenderElement<TtyRenderer<'_>>,
                > = DrmOutputRenderElements::default();
                if let Err(err) = dev.drm_output_manager.lock().use_mode(
                    &crtc,
                    new_drm_mode,
                    &mut renderer,
                    &empty_elements,
                ) {
                    tracing::warn!(?node, ?crtc, error = %err, "Failed to switch KMS mode");
                    return;
                }
            } else {
                return;
            }
        }
    }

    let wl_mode = WlMode::from(new_drm_mode);
    let maybe_update = state.core.outputs.get_mut(output_id).map(|out_rt| {
        if let Some(modes) = updated_modes {
            for m in modes {
                out_rt.output.add_mode(WlMode::from(*m));
            }
        }
        let frac = out_rt.output.current_scale().fractional_scale();
        out_rt
            .output
            .change_current_state(Some(wl_mode), None, None, None);

        (
            compute_output_logical_rect(&out_rt.output, wl_mode, frac),
            frac,
        )
    });

    if let Some((logical_rect, frac)) = maybe_update {
        state.core.layout.apply(LayoutOp::UpdateOutput {
            id: output_id,
            logical_rect,
            scale: OutputScale::new(frac),
        });
        state.rearrange_layers_for_output(output_id);
        state.configure_lock_surface_for_output(output_id);
        state.refresh_output_capture_constraints(output_id);
        state.core.ipc.mark_outputs_dirty();
        state.sync_layout_and_focus();
        schedule_tty_redraw(state, output_id);
    }
}

/// Schedules an end-of-tick atomic KMS render on `output_id` via [`RedrawState::queue_redraw`].
pub fn schedule_tty_redraw(state: &mut State, output_id: OutputId) {
    let Backend::Tty(ref tty) = state.backend else {
        return;
    };
    if !tty.session_active || tty.is_suspending {
        return;
    }

    let should_arm_idle = state.core.outputs.get_mut(output_id).is_some_and(|out_rt| {
        out_rt.dpms_on && out_rt.redraw_state.queue_redraw(&state.core.loop_handle)
    });

    if should_arm_idle {
        state.core.loop_handle.insert_idle(move |state| {
            render_tty_output(state, output_id);
        });
    }
}

/// Executes a single per-output KMS render + atomic page-flip submission (`01_ARCHITECTURE.md` §3.4).
pub fn render_tty_output(state: &mut State, output_id: OutputId) {
    if crate::greeter::hold_last_frame(state, output_id) {
        return;
    }
    state.core.clock.sync_live();
    let Some((refresh_mhz, dpms_on, is_queued, out_name)) =
        state.core.outputs.get(output_id).map(|rt| {
            let mhz = rt.output.current_mode().map_or(60_000_u64, |m| {
                u64::try_from(m.refresh.max(1_000)).unwrap_or(60_000)
            });
            (
                mhz,
                rt.dpms_on,
                matches!(rt.redraw_state, RedrawState::Queued),
                rt.output.name(),
            )
        })
    else {
        return;
    };

    if !is_queued {
        return;
    }
    if !dpms_on {
        if let Some(rt) = state.core.outputs.get_mut(output_id) {
            rt.redraw_state = RedrawState::Idle;
        }
        return;
    }

    let period = Duration::from_nanos(1_000_000_000_000 / refresh_mhz);
    let mono_now = Clock::<Monotonic>::new().now();
    let frame_target = Time::<Monotonic>::from(Duration::from(mono_now).saturating_add(period));

    // 1. `pre_repaint`: release due `wp-commit-timing-v1` barriers before sampling surfaces.
    pre_repaint_output(state, output_id, frame_target);

    let Backend::Tty(ref mut tty) = state.backend else {
        return;
    };
    if !tty.session_active || tty.is_suspending {
        if let Some(rt) = state.core.outputs.get_mut(output_id) {
            rt.redraw_state = RedrawState::Idle;
        }
        return;
    }

    let Some((node, crtc)) = tty.devices.iter().find_map(|(&n, dev)| {
        dev.surfaces
            .iter()
            .find_map(|(&c, s)| (s.output_id == output_id).then_some((n, c)))
    }) else {
        if let Some(rt) = state.core.outputs.get_mut(output_id) {
            rt.redraw_state = RedrawState::Idle;
        }
        return;
    };

    let core = &mut state.core;
    let vrr_policy = core.config.general.vrr;
    let disable_scanout = tty.disable_direct_scanout || core.config.night_light.active();
    let render_gpu = tty.render_gpu;

    let Some(dev) = tty.devices.get_mut(&node) else {
        return;
    };
    let Some(surf) = dev.surfaces.get_mut(&crtc) else {
        return;
    };

    let target_rnode = surf.render_node.unwrap_or(render_gpu);
    let swapchain_format = surf.drm_output.format();

    let renderer_res = if render_gpu == target_rnode {
        tty.gpus.single_renderer(&render_gpu)
    } else {
        tty.gpus
            .renderer(&render_gpu, &target_rnode, swapchain_format)
    };

    let mut renderer = match renderer_res {
        Ok(r) => r,
        Err(err) => {
            tracing::warn!(
                output = %out_name,
                error = %err,
                "MultiRenderer acquisition failed; skipping frame cleanly"
            );
            if let Some(rt) = core.outputs.get_mut(output_id) {
                rt.redraw_state = RedrawState::Idle;
            }
            return;
        }
    };

    let mut elements: SmallVec<[SooprRenderElement<TtyRenderer<'_>>; 64]> = SmallVec::new();
    core.capture
        .cursors
        .configure(core.config.theme.cursor_size, &core.active_theme);
    let cursor = core.capture.cursors.resolve(
        &core.cursor_status,
        f64::from(surf.cursor_scale_milli) / 1000.0,
        core.active_theme.is_dark,
        Some(&surf.cursor_buffer),
    );
    let scene_state = build_tty_output_render_elements(
        &mut renderer,
        core,
        output_id,
        cursor.as_ref(),
        &mut elements,
    );

    let clear_color = if core.session_lock.is_locked() {
        FAIL_CLOSED_LOCK_BACKDROP
    } else {
        core.theme_anim
            .backdrop
            .value_at(core.clock.animation_now())
    };

    let desired_vrr = evaluate_desired_vrr(vrr_policy, scene_state);
    let connector_handle = surf.connector;
    surf.vrr_active = surf.drm_output.with_compositor(|compositor| {
        sync_compositor_vrr(compositor, connector_handle, &out_name, desired_vrr)
    });

    let frame_flags = frame_flags_for_scene(
        scene_state,
        disable_scanout || core.shake.needs_redraw(core.clock.now()),
    );

    if let Some(rt) = core.outputs.get_mut(output_id)
        && std::mem::take(&mut rt.blur_state.full_damage_pending)
    {
        surf.drm_output.with_compositor(|c| c.reset_buffer_ages());
    }
    let render_res =
        surf.drm_output
            .render_frame(&mut renderer, elements.as_slice(), clear_color, frame_flags);

    let outcome = match render_res {
        Ok(frame_result) => {
            if frame_result.needs_sync()
                && let PrimaryPlaneElement::Swapchain(ref primary_sc) = frame_result.primary_element
            {
                let _ = primary_sc.sync.wait();
            }
            let is_zero_copy_primary = matches!(
                frame_result.primary_element,
                PrimaryPlaneElement::Element(_)
            );
            observe_direct_scanout_transition(
                &mut surf.direct_scanout_active,
                is_zero_copy_primary,
                &out_name,
                scene_state.fullscreen_window,
            );
            Ok((!frame_result.is_empty, frame_result.states))
        }
        Err(err) => {
            let swap_err = match err {
                RenderFrameError::PrepareFrame(fe) => SwapBuffersError::from(fe),
                RenderFrameError::RenderFrame(OutputDamageTrackerError::Rendering(re)) => {
                    SwapBuffersError::from(re)
                }
                RenderFrameError::RenderFrame(OutputDamageTrackerError::OutputNoMode(_)) => {
                    SwapBuffersError::TemporaryFailure(Box::new(io::Error::other(
                        "Output has no active mode",
                    )))
                }
            };
            Err(swap_err)
        }
    };

    // Drop transient render element handles before queuing or unlocking blockers.
    drop(elements);
    drop(renderer);

    let frame_time = core.clock.now();
    let feedback_ref = surf.dmabuf_feedback.as_ref();
    let scanout_win = scene_state
        .scanout_eligible
        .then_some(scene_state.fullscreen_window)
        .flatten();

    match outcome {
        Ok((has_changes, render_states)) => {
            let (mut pres_feedback, unblocked_clients) = post_render_output(
                core,
                output_id,
                Some(&render_states),
                feedback_ref,
                scanout_win,
                frame_time,
            );

            let mut lock_immediately_settled = false;
            if has_changes {
                match surf.drm_output.queue_frame(pres_feedback.take()) {
                    Ok(()) => {
                        if !surf.first_queued {
                            surf.first_queued = true;
                            tracing::info!(mono_us = crate::monotonic_us(), output = %out_name, "First KMS frame queued");
                        }
                        tty.ignore_bogus_vblank = false;
                        if let Some(rt) = core.outputs.get_mut(output_id) {
                            rt.redraw_state.mark_waiting_for_vblank();
                            if rt.has_active_animations {
                                rt.redraw_state.mark_animation_redraw_needed();
                            }
                        }
                    }
                    Err(FrameError::EmptyFrame) => {
                        lock_immediately_settled = true;
                        arm_estimated_vblank_timer(core, output_id, period);
                        if let Some(rt) = core.outputs.get_mut(output_id)
                            && rt.has_active_animations
                        {
                            rt.redraw_state.mark_animation_redraw_needed();
                        }
                    }
                    Err(err) => {
                        handle_kms_submit_error(
                            dev,
                            core,
                            output_id,
                            &out_name,
                            SwapBuffersError::from(err),
                            period,
                        );
                    }
                }
            } else {
                lock_immediately_settled = true;
                if let Some(mut discarded) = pres_feedback.take() {
                    discarded.discarded();
                }
                arm_estimated_vblank_timer(core, output_id, period);
                if let Some(rt) = core.outputs.get_mut(output_id)
                    && rt.has_active_animations
                {
                    rt.redraw_state.mark_animation_redraw_needed();
                }
            }

            flush_unblocked_clients(state, unblocked_clients);
            if lock_immediately_settled && state.is_session_locked() {
                state.mark_output_presented_while_locked(output_id);
            }
            if has_changes {
                state.notify_output_capture_damage(output_id);
            }
        }
        Err(swap_err) => {
            handle_kms_submit_error(dev, core, output_id, &out_name, swap_err, period);
        }
    }
}

fn arm_estimated_vblank_timer(
    core: &mut crate::state::CoreState,
    output_id: OutputId,
    period: Duration,
) {
    let Some(out_rt) = core.outputs.get_mut(output_id) else {
        return;
    };
    match core
        .loop_handle
        .insert_source(Timer::from_duration(period), move |_, (), state| {
            let needs_redraw = state
                .core
                .outputs
                .get_mut(output_id)
                .is_some_and(|rt| rt.redraw_state.on_vblank());
            if needs_redraw {
                state.core.loop_handle.insert_idle(move |state| {
                    render_tty_output(state, output_id);
                });
            }
            TimeoutAction::Drop
        }) {
        Ok(token) => out_rt.redraw_state.mark_waiting_for_estimated_vblank(token),
        Err(err) => {
            tracing::warn!(error = %err, "Failed to arm estimated VBlank pacing timer");
            out_rt.redraw_state = RedrawState::Idle;
        }
    }
}

fn handle_kms_submit_error(
    dev: &mut TtyDeviceBackend,
    core: &mut crate::state::CoreState,
    output_id: OutputId,
    out_name: &str,
    err: SwapBuffersError,
    retry_period: Duration,
) {
    match err {
        SwapBuffersError::AlreadySwapped => {
            if let Some(rt) = core.outputs.get_mut(output_id) {
                rt.redraw_state.mark_waiting_for_vblank();
            }
        }
        SwapBuffersError::TemporaryFailure(inner) => {
            let should_retry = match inner.downcast_ref::<DrmError>() {
                Some(DrmError::DeviceInactive) => false,
                Some(DrmError::Access(DrmAccessError { source, .. }))
                    if source.kind() == io::ErrorKind::PermissionDenied =>
                {
                    tracing::debug!(output = %out_name, "DRM PermissionDenied during VT/sleep transition; parking redraw");
                    false
                }
                _ => true,
            };
            if should_retry {
                arm_estimated_vblank_timer(core, output_id, retry_period);
            } else if let Some(rt) = core.outputs.get_mut(output_id) {
                rt.redraw_state = RedrawState::Idle;
            }
        }
        SwapBuffersError::ContextLost(inner) => {
            if matches!(
                inner.downcast_ref::<DrmError>(),
                Some(DrmError::TestFailed(_))
            ) {
                tracing::warn!(
                    output = %out_name,
                    "KMS atomic test failed (likely post-VT-switch CRTC state mismatch); resetting DRM device state"
                );
                if let Err(reset_err) = dev.drm_output_manager.device_mut().reset_state() {
                    tracing::error!(output = %out_name, error = %reset_err, "DRM reset_state failed");
                }
                arm_estimated_vblank_timer(core, output_id, retry_period);
            } else {
                tracing::error!(output = %out_name, error = %inner, "Recovering from KMS render/context error");
                if let Some(rt) = core.outputs.get_mut(output_id) {
                    rt.redraw_state = RedrawState::Idle;
                }
            }
        }
    }
}

/// Handles kernel `DrmEvent::VBlank` completions, guarding against stale post-resume VBlanks
/// (`01_ARCHITECTURE.md` §4.1 item 4) and delivering `wp-presentation-time` feedback.
fn on_drm_vblank(
    state: &mut State,
    node: DrmNode,
    crtc: crtc::Handle,
    metadata: Option<DrmEventMetadata>,
) {
    let (output_id, vrr_active) = {
        let Backend::Tty(ref tty) = state.backend else {
            return;
        };
        if tty.ignore_bogus_vblank {
            tracing::debug!("Ignoring stale post-resume VBlank");
            return;
        }
        let Some(surf) = tty.devices.get(&node).and_then(|d| d.surfaces.get(&crtc)) else {
            tracing::debug!(?node, ?crtc, "Ignoring VBlank for unknown CRTC");
            return;
        };
        (surf.output_id, surf.vrr_active)
    };

    let is_waiting = state
        .core
        .outputs
        .get(output_id)
        .is_some_and(|rt| matches!(rt.redraw_state, RedrawState::WaitingForVBlank { .. }));
    if !is_waiting {
        tracing::debug!("Ignoring stale post-resume VBlank");
        return;
    }

    let submitted = {
        let Backend::Tty(ref mut tty) = state.backend else {
            return;
        };
        tty.devices
            .get_mut(&node)
            .and_then(|d| d.surfaces.get_mut(&crtc))
            .map(|s| {
                let result = s.drm_output.frame_submitted();
                if !s.first_presented && s.first_queued && matches!(result, Ok(Some(_))) {
                    s.first_presented = true;
                    tracing::info!(mono_us = crate::monotonic_us(), ?node, ?crtc, ?output_id,
                        hardware_time = ?metadata.map(|m| m.time), "First KMS page flip completed");
                }
                result
            })
    };

    if let Some(Ok(Some(Some(mut feedback)))) = submitted
        && let Some(out_rt) = state.core.outputs.get(output_id)
    {
        let refresh_mhz = out_rt.output.current_mode().map_or(60_000_u64, |m| {
            u64::try_from(m.refresh.max(1_000)).unwrap_or(60_000)
        });
        let period = Duration::from_nanos(1_000_000_000_000 / refresh_mhz);
        let refresh = if vrr_active {
            Refresh::variable(period)
        } else {
            Refresh::fixed(period)
        };

        let hw_mono = metadata.and_then(|m| match m.time {
            DrmEventTime::Monotonic(tp) if !tp.is_zero() => Some((tp, m.sequence)),
            _ => None,
        });

        if let Some((tp, seq)) = hw_mono {
            let flags = wp_presentation_feedback::Kind::Vsync
                | wp_presentation_feedback::Kind::HwClock
                | wp_presentation_feedback::Kind::HwCompletion;
            feedback.presented(Time::<Monotonic>::from(tp), refresh, u64::from(seq), flags);
        } else {
            let seq = metadata.map_or(0, |m| u64::from(m.sequence));
            feedback.presented(
                Clock::<Monotonic>::new().now(),
                refresh,
                seq,
                fallback_presentation_flags(),
            );
        }
    }

    if state.is_session_locked() {
        state.mark_output_presented_while_locked(output_id);
    }

    let needs_next_redraw = state
        .core
        .outputs
        .get_mut(output_id)
        .is_some_and(|rt| rt.redraw_state.on_vblank());

    if needs_next_redraw {
        state.core.loop_handle.insert_idle(move |state| {
            render_tty_output(state, output_id);
        });
    }
}

/// Constructs separate `render_feedback` (`render_gpu`) and `scanout_feedback` (`drm_surface` card)
/// `linux-dmabuf` tranche tables, always retaining alpha formats (`Argb8888` / `Abgr8888`) so
/// transparent terminals work on VirGL and hybrid GPUs (`01_ARCHITECTURE.md` §4.3).
fn build_surface_dmabuf_feedback(
    render_gpu: DrmNode,
    dev_render_node: Option<DrmNode>,
    gpus: &mut GpuManager<TtyGbmBackend>,
    surface: &DrmSurface,
) -> Option<SurfaceDmabufFeedback> {
    let primary_formats = {
        let renderer = gpus.single_renderer(&render_gpu).ok()?;
        renderer.dmabuf_formats()
    };

    let target_formats = if let Some(rnode) = dev_render_node {
        let renderer = gpus.single_renderer(&rnode).ok()?;
        renderer.dmabuf_formats()
    } else {
        FormatSet::default()
    };

    let primary_plane_formats = &surface.plane_info().formats;
    let scanout_formats = primary_plane_formats
        .intersection(&target_formats)
        .copied()
        .collect::<FormatSet>();

    let builder = DmabufFeedbackBuilder::new(render_gpu.dev_id(), primary_formats);

    let render_feedback = if let Some(rnode) = dev_render_node
        && rnode != render_gpu
    {
        builder
            .clone()
            .add_preference_tranche(
                rnode.dev_id(),
                zwp_linux_dmabuf_feedback_v1::TrancheFlags::Sampling,
                target_formats.clone(),
                3_u32..=6,
            )
            .build()
            .ok()?
    } else {
        builder.clone().build().ok()?
    };

    let scanout_dev_id = surface
        .device_fd()
        .dev_id()
        .ok()
        .or_else(|| dev_render_node.map(|n| n.dev_id()))?;

    let mut scanout_builder = builder;
    if scanout_formats.iter().next().is_some() {
        scanout_builder = scanout_builder.add_preference_tranche(
            scanout_dev_id,
            zwp_linux_dmabuf_feedback_v1::TrancheFlags::Scanout,
            scanout_formats,
            4_u32..=6,
        );
    }
    if let Some(rnode) = dev_render_node
        && rnode != render_gpu
    {
        scanout_builder = scanout_builder.add_preference_tranche(
            rnode.dev_id(),
            zwp_linux_dmabuf_feedback_v1::TrancheFlags::Sampling,
            target_formats,
            4_u32..=6,
        );
    }
    let scanout_feedback = scanout_builder.build().ok()?;

    Some(SurfaceDmabufFeedback {
        render_feedback,
        scanout_feedback,
    })
}

// Keep using Smithay for connector scanning and the native EDID parser for
// identification. Missing properties and unreadable blobs use the existing fallback.
fn connector_edid(
    device: &DrmDevice,
    conn: connector::Handle,
) -> Option<libdisplay_info::info::Info> {
    let blob = device
        .get_properties(conn)
        .ok()?
        .into_iter()
        .find_map(|(handle, value)| {
            let prop = device.get_property(handle).ok()?;
            if prop.name().to_bytes() == b"EDID" {
                prop.value_type().convert_value(value).as_blob()
            } else {
                None
            }
        })?;
    let bytes = device.get_property_blob(blob).ok()?;
    libdisplay_info::info::Info::parse_edid(&bytes).ok()
}

fn query_connector_non_desktop(drm_device: &DrmDevice, conn: connector::Handle) -> bool {
    drm_device
        .get_properties(conn)
        .ok()
        .and_then(|props| {
            let (info, value) = props
                .into_iter()
                .filter_map(|(handle, val)| Some((drm_device.get_property(handle).ok()?, val)))
                .find(|(info, _)| info.name().to_str() == Ok("non-desktop"))?;
            info.value_type().convert_value(value).as_boolean()
        })
        .unwrap_or(false)
}

fn find_matching_output_config<'a>(
    config: &'a SooprConfig,
    output_name: &str,
) -> Option<&'a OutputConfigEntry> {
    config
        .output
        .iter()
        .rev()
        .find(|o| o.match_name == output_name)
        .or_else(|| config.output.iter().rev().find(|o| o.match_name == "*"))
}

fn compute_next_auto_output_x(state: &State) -> i32 {
    state
        .core
        .layout
        .monitors
        .values()
        .map(|m| (m.logical_rect.x + m.logical_rect.width).round() as i32)
        .max()
        .unwrap_or(0)
}

#[must_use]
pub fn compute_output_logical_rect(
    output: &Output,
    mode: WlMode,
    scale_factor: f64,
) -> LogicalRect {
    let safe_scale = OutputScale::new(scale_factor).as_f64();
    let loc = output.current_location().to_f64();
    let size = output
        .current_transform()
        .transform_size(mode.size)
        .to_f64()
        .to_logical(safe_scale);
    LogicalRect::new(loc.x, loc.y, size.w, size.h)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use smithay::utils::Transform;
    use soopr_config::{OutputModeSelector, OutputTransformSpec};

    use super::{
        ModeCandidate, map_output_transform, resolve_render_drm_node, select_mode_index,
        should_reconstruct_drm_scanner,
    };

    #[test]
    fn mode_selection_matches_preferred_resolution_and_high_refresh_rate() {
        let modes = [
            ModeCandidate {
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
                is_preferred: false,
            },
            ModeCandidate {
                width: 2560,
                height: 1440,
                refresh_mhz: 144_000,
                is_preferred: true,
            },
            ModeCandidate {
                width: 2560,
                height: 1440,
                refresh_mhz: 239_970,
                is_preferred: false,
            },
        ];

        assert_eq!(
            select_mode_index(&modes, OutputModeSelector::Preferred),
            Some(1)
        );
        assert_eq!(
            select_mode_index(
                &modes,
                OutputModeSelector::Resolution {
                    width: 2560,
                    height: 1440
                }
            ),
            Some(2),
            "resolution-only selector should choose highest refresh rate at that resolution"
        );
        assert_eq!(
            select_mode_index(
                &modes,
                OutputModeSelector::ResolutionRefresh {
                    width: 2560,
                    height: 1440,
                    refresh_mhz: 240_000
                }
            ),
            Some(2),
            "240Hz selector must match 239.97Hz EDID timing"
        );
        // Unknown resolution falls back safely to preferred mode instead of failing output init.
        assert_eq!(
            select_mode_index(
                &modes,
                OutputModeSelector::Resolution {
                    width: 3840,
                    height: 2160
                }
            ),
            Some(1)
        );
    }

    #[test]
    fn crtc_leak_detector_triggers_only_when_hardware_crtcs_suffice() {
        assert!(should_reconstruct_drm_scanner(1, 2, 4));
        assert!(should_reconstruct_drm_scanner(1, 3, 3));
        // More monitors connected than physical CRTCs (e.g., 5 monitors on 4-CRTC GPU) is NOT a leak.
        assert!(!should_reconstruct_drm_scanner(1, 5, 4));
        // All connected monitors mapped -> no reconstruction.
        assert!(!should_reconstruct_drm_scanner(0, 2, 4));
    }

    #[test]
    fn transform_mapping_covers_all_eight_orientations() {
        assert_eq!(
            map_output_transform(OutputTransformSpec::Normal),
            Transform::Normal
        );
        assert_eq!(
            map_output_transform(OutputTransformSpec::Rotate90),
            Transform::_90
        );
        assert_eq!(
            map_output_transform(OutputTransformSpec::Rotate180),
            Transform::_180
        );
        assert_eq!(
            map_output_transform(OutputTransformSpec::Rotate270),
            Transform::_270
        );
        assert_eq!(
            map_output_transform(OutputTransformSpec::Flipped),
            Transform::Flipped
        );
        assert_eq!(
            map_output_transform(OutputTransformSpec::Flipped90),
            Transform::Flipped90
        );
        assert_eq!(
            map_output_transform(OutputTransformSpec::Flipped180),
            Transform::Flipped180
        );
        assert_eq!(
            map_output_transform(OutputTransformSpec::Flipped270),
            Transform::Flipped270
        );
    }

    #[test]
    fn invalid_configured_render_drm_device_falls_back_cleanly() {
        let resolved = resolve_render_drm_node(
            Some("/dev/dri/by-path/nonexistent-pci-9999-render"),
            Some(Path::new("/dev/dri/nonexistent-card99")),
            &[],
        );
        assert!(resolved.is_none());
    }
}
