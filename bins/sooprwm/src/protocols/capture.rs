//! Dual Screen-Capture & Portal ScreenCast Protocols (`04_IMPLEMENTATION_PLAN.md` M5b):
//! 1. **`ext-image-capture-source-v1` + `ext-image-copy-capture-v1`** (`ImageCaptureSourceHandler`,
//!    `OutputCaptureSourceHandler`, `ToplevelCaptureSourceHandler`, `ImageCopyCaptureHandler`):
//!    powers `xdg-desktop-portal-generic` & OBS Studio PipeWire ScreenCast (output, window, and
//!    pointer-cursor sessions) with zero `libpipewire` linkage inside `sooprwm`.
//! 2. **Standalone `wlr-screencopy-unstable-v1` (v3)** (`GlobalDispatch2` + `Dispatch2` on local
//!    UserData types so it composes cleanly with `smithay::delegate_dispatch2!(State)`): powers
//!    `grim`, `slurp`, `wf-recorder`, `hyprlock` background blur capture, and
//!    `xdg-desktop-portal-wlr` with exact `wl_output` rotation `Transform` handling across all 8
//!    orientations (including $90^\circ$ portrait monitors and nested Winit).
//!
//! **Security Guarantees:**
//! - All 4 capture globals (`ext_output_image_capture_source_manager_v1`,
//!   `ext_foreign_toplevel_image_capture_source_manager_v1`, `ext_image_copy_capture_manager_v1`,
//!   and `zwlr_screencopy_manager_v1`) are gated by [`client_is_trusted`] (`wp-security-context-v1`).
//! - While `ext-session-lock-v1` is active (`State::is_session_locked()`), output capture renders
//!   ONLY the locked scene (`LockSurface` or fail-closed dark backdrop), and toplevel window
//!   capture renders solid opaque blackout (`FAIL_CLOSED_LOCK_BACKDROP`) with zero pixel leakage.

use std::{ptr, sync::Mutex, time::Duration};

use indexmap::IndexMap;
use smithay::{
    backend::{
        allocator::{Buffer as AllocBuffer, Fourcc, Modifier, dmabuf::Dmabuf, format::FormatSet},
        drm::DrmNode,
        egl::EGLDevice,
        renderer::{
            Bind, BufferType, Color32F, ErasedContextId, ExportMem, Frame as RendererFrame,
            Offscreen, Renderer, Texture, buffer_type,
            damage::OutputDamageTracker,
            element::{
                Kind, memory::MemoryRenderBufferRenderElement,
                surface::render_elements_from_surface_tree,
            },
            gles::{GlesRenderer, GlesTexture},
        },
    },
    desktop::PopupManager,
    input::pointer::{CursorImageAttributes, CursorImageStatus},
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols_wlr::screencopy::v1::server::{
            zwlr_screencopy_frame_v1::{
                self, Error as WlrFrameError, Flags as WlrFrameFlags, ZwlrScreencopyFrameV1,
            },
            zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
        },
        wayland_server::{
            Client, DataInit, DisplayHandle, New, Resource,
            backend::{ClientId, GlobalId},
            protocol::{wl_buffer::WlBuffer, wl_output::WlOutput, wl_pointer::WlPointer, wl_shm},
        },
    },
    utils::{
        Buffer as BufferCoord, Clock, IsAlive, Logical, Monotonic, Physical, Point, Rectangle,
        Scale, Size, Transform,
    },
    wayland::{
        Dispatch2, GlobalDispatch2, compositor,
        dmabuf::get_dmabuf,
        foreign_toplevel_list::{ForeignToplevelHandle, ForeignToplevelWeakHandle},
        image_capture_source::{
            ImageCaptureSource, ImageCaptureSourceHandler, OutputCaptureSourceHandler,
            OutputCaptureSourceState, ToplevelCaptureSourceHandler, ToplevelCaptureSourceState,
        },
        image_copy_capture::{
            BufferConstraints, CaptureFailureReason, CursorSession, CursorSessionRef,
            DmabufConstraints, Frame as ExtCaptureFrame, FrameRef as ExtCaptureFrameRef,
            ImageCopyCaptureHandler, ImageCopyCaptureState, Session as ExtCaptureSession,
            SessionRef as ExtCaptureSessionRef,
        },
        shm::{with_buffer_contents, with_buffer_contents_mut},
    },
};
use soopr_core::id::{OutputId, WindowId};

use crate::{
    backend::Backend,
    protocols::{sandbox::client_is_trusted, session::FAIL_CLOSED_LOCK_BACKDROP},
    render::{
        SooprRenderElement, build_output_render_elements_for_capture, shaders::GlesRenderBackend,
        window_geometry_offset, window_geometry_rect,
    },
    state::{CoreState, State},
};

const WLR_SCREENCOPY_MANAGER_VERSION: u32 = 3;
const CURSOR_CAPTURE_BUFFER_DIM: i32 = 64;

const SUPPORTED_CAPTURE_SHM_FORMATS: [wl_shm::Format; 4] = [
    wl_shm::Format::Argb8888,
    wl_shm::Format::Xrgb8888,
    wl_shm::Format::Abgr8888,
    wl_shm::Format::Xbgr8888,
];

const SUPPORTED_CAPTURE_FOURCCS: [Fourcc; 4] = [
    Fourcc::Argb8888,
    Fourcc::Xrgb8888,
    Fourcc::Abgr8888,
    Fourcc::Xbgr8888,
];

/// Source target stored inside [`ImageCaptureSource::user_data()`].
#[derive(Debug, Clone)]
pub enum CaptureSourceKind {
    Output(WeakOutput),
    Toplevel {
        window_id: WindowId,
        toplevel: ForeignToplevelWeakHandle,
    },
}

/// Active `ext_image_copy_capture_session_v1` tracked by [`CaptureRuntimeState`].
#[derive(Debug)]
pub struct TrackedExtCaptureSession {
    pub session: ExtCaptureSession,
    pub target: CaptureSourceKind,
    pub last_size: Size<i32, BufferCoord>,
    pub first_frame_sent: bool,
    pub dirty: bool,
    pub parked_frame: Option<ExtCaptureFrame>,
}

/// Active `ext_image_copy_capture_cursor_session_v1` tracked by [`CaptureRuntimeState`].
#[derive(Debug)]
pub struct TrackedExtCursorSession {
    pub session: CursorSession,
    pub target: CaptureSourceKind,
    pub first_frame_sent: bool,
    pub dirty: bool,
    pub parked_frame: Option<ExtCaptureFrame>,
}

/// Compositor-wide runtime capture session & reusable offscreen SHM staging pool.
#[derive(Default)]
pub struct CaptureRuntimeState {
    pub cursors: crate::render::CursorCache,
    pub ext_sessions: Vec<TrackedExtCaptureSession>,
    pub ext_cursor_sessions: Vec<TrackedExtCursorSession>,
    /// Reusable offscreen `Fourcc::Abgr8888` (`GL_RGBA8`) staging texture avoiding per-frame
    /// `glGenTextures` allocations during 60/120 FPS SHM capture (`Architectural Invariant #7`).
    staging_texture: Option<(ErasedContextId, Size<i32, BufferCoord>, GlesTexture)>,
}

impl std::fmt::Debug for CaptureRuntimeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureRuntimeState")
            .field("ext_sessions", &self.ext_sessions.len())
            .field("ext_cursor_sessions", &self.ext_cursor_sessions.len())
            .finish_non_exhaustive()
    }
}

// ============================================================================
// Standalone `wlr-screencopy-unstable-v1` (version 3) via `GlobalDispatch2` / `Dispatch2`
// ============================================================================

/// Global user-data for `zwlr_screencopy_manager_v1` implementing [`GlobalDispatch2`].
#[derive(Debug, Default)]
pub struct WlrScreencopyGlobalData;

/// Instance user-data for `zwlr_screencopy_manager_v1` implementing [`Dispatch2`].
#[derive(Debug, Default)]
pub struct WlrScreencopyManagerUserData;

#[derive(Debug, Clone)]
struct WlrFrameSpec {
    output: WeakOutput,
    overlay_cursor: bool,
    /// Region in the output's raw `mode.size` buffer space (`BufferCoord`).
    buf_rect: Rectangle<i32, BufferCoord>,
}

#[derive(Debug)]
struct WlrFrameInner {
    spec: Option<WlrFrameSpec>,
    used: bool,
}

/// Instance user-data for `zwlr_screencopy_frame_v1` implementing [`Dispatch2`].
#[derive(Debug)]
pub struct WlrScreencopyFrameUserData {
    inner: Mutex<WlrFrameInner>,
}

#[derive(Debug)]
struct PendingWlrDamageFrame {
    frame: ZwlrScreencopyFrameV1,
    spec: WlrFrameSpec,
    buffer: WlBuffer,
}

/// State for `wlr-screencopy-unstable-v1` (v3) stored inside `WaylandProtocolStates`.
#[derive(Debug)]
pub struct WlrScreencopyManagerState {
    #[expect(
        dead_code,
        reason = "Retains zwlr_screencopy_manager_v1 GlobalId for Display lifetime"
    )]
    global: GlobalId,
    pending_damage_frames: Vec<PendingWlrDamageFrame>,
    deadline_armed: bool,
    /// Tracks per-output whether new damage has occurred since the last `copy_with_damage` frame.
    /// Absent key means no `copy_with_damage` has completed yet (first frame fires immediately).
    output_damage_dirty: IndexMap<OutputId, bool>,
}

impl WlrScreencopyManagerState {
    #[must_use]
    pub fn new(display_handle: &DisplayHandle) -> Self {
        let global = display_handle.create_global::<State, ZwlrScreencopyManagerV1, _>(
            WLR_SCREENCOPY_MANAGER_VERSION,
            WlrScreencopyGlobalData,
        );
        Self {
            global,
            pending_damage_frames: Vec::new(),
            deadline_armed: false,
            output_damage_dirty: IndexMap::new(),
        }
    }
}

impl GlobalDispatch2<ZwlrScreencopyManagerV1, State> for WlrScreencopyGlobalData {
    fn can_view(&self, client: &Client) -> bool {
        client_is_trusted(client)
    }

    fn bind(
        &self,
        _state: &mut State,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, WlrScreencopyManagerUserData);
    }
}

impl Dispatch2<ZwlrScreencopyManagerV1, State> for WlrScreencopyManagerUserData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        _resource: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            zwlr_screencopy_manager_v1::Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => {
                state.init_wlr_screencopy_frame(
                    data_init,
                    frame,
                    overlay_cursor != 0,
                    &output,
                    None,
                );
            }
            zwlr_screencopy_manager_v1::Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => {
                let region = Rectangle::<i32, Logical>::new((x, y).into(), (width, height).into());
                state.init_wlr_screencopy_frame(
                    data_init,
                    frame,
                    overlay_cursor != 0,
                    &output,
                    Some(region),
                );
            }
            zwlr_screencopy_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch2<ZwlrScreencopyFrameV1, State> for WlrScreencopyFrameUserData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        resource: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            zwlr_screencopy_frame_v1::Request::Copy { buffer } => {
                let Some(spec) = self.claim_spec_once(resource) else {
                    return;
                };
                if let Err(msg) = validate_wlr_client_buffer(&buffer, spec.buf_rect.size) {
                    resource.post_error(WlrFrameError::InvalidBuffer, msg);
                    return;
                }
                state.execute_wlr_screencopy_frame(resource, &spec, &buffer, false);
            }
            zwlr_screencopy_frame_v1::Request::CopyWithDamage { buffer } => {
                let Some(spec) = self.claim_spec_once(resource) else {
                    return;
                };
                if let Err(msg) = validate_wlr_client_buffer(&buffer, spec.buf_rect.size) {
                    resource.post_error(WlrFrameError::InvalidBuffer, msg);
                    return;
                }
                state.enqueue_or_execute_wlr_damage_frame(resource, spec, buffer);
            }
            zwlr_screencopy_frame_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(&self, state: &mut State, _client: ClientId, resource: &ZwlrScreencopyFrameV1) {
        state
            .core
            .protocols
            .wlr_screencopy_state
            .pending_damage_frames
            .retain(|p| p.frame != *resource);
    }
}

impl WlrScreencopyFrameUserData {
    fn claim_spec_once(&self, resource: &ZwlrScreencopyFrameV1) -> Option<WlrFrameSpec> {
        let Ok(mut guard) = self.inner.lock() else {
            resource.failed();
            return None;
        };
        if guard.used {
            resource.post_error(
                WlrFrameError::AlreadyUsed,
                "zwlr_screencopy_frame_v1 already used for a copy request",
            );
            return None;
        }
        guard.used = true;
        guard.spec.clone()
    }
}

// ============================================================================
// Smithay `ext-image-capture-source-v1` & `ext-image-copy-capture-v1` Handlers
// ============================================================================

impl ImageCaptureSourceHandler for State {
    fn source_destroyed(&mut self, _source: ImageCaptureSource) {}
}

impl OutputCaptureSourceHandler for State {
    fn output_capture_source_state(&mut self) -> &mut OutputCaptureSourceState {
        &mut self.core.protocols.output_capture_source_state
    }

    fn output_source_created(&mut self, source: ImageCaptureSource, output: &Output) {
        let weak = output.downgrade();
        source
            .user_data()
            .insert_if_missing(|| CaptureSourceKind::Output(weak));
    }
}

impl ToplevelCaptureSourceHandler for State {
    fn toplevel_capture_source_state(&mut self) -> &mut ToplevelCaptureSourceState {
        &mut self.core.protocols.toplevel_capture_source_state
    }

    fn toplevel_source_created(
        &mut self,
        source: ImageCaptureSource,
        toplevel: ForeignToplevelHandle,
    ) {
        let maybe_win_id = toplevel.user_data().get::<WindowId>().copied().or_else(|| {
            let target_ident = toplevel.identifier();
            self.core.windows.iter().find_map(|(id, w)| {
                w.foreign_toplevel_handle
                    .as_ref()
                    .is_some_and(|h| h.identifier() == target_ident)
                    .then_some(id)
            })
        });

        if let Some(window_id) = maybe_win_id {
            let weak_tl = toplevel.downgrade();
            source
                .user_data()
                .insert_if_missing(|| CaptureSourceKind::Toplevel {
                    window_id,
                    toplevel: weak_tl,
                });
        }
    }
}

impl ImageCopyCaptureHandler for State {
    fn image_copy_capture_state(&mut self) -> &mut ImageCopyCaptureState {
        &mut self.core.protocols.image_copy_capture_state
    }

    fn capture_constraints(&mut self, source: &ImageCaptureSource) -> Option<BufferConstraints> {
        let kind = source.user_data().get::<CaptureSourceKind>()?.clone();
        self.compute_ext_capture_constraints(&kind)
    }

    fn cursor_capture_constraints(
        &mut self,
        source: &ImageCaptureSource,
        _pointer: &WlPointer,
    ) -> Option<BufferConstraints> {
        let kind = source.user_data().get::<CaptureSourceKind>()?;
        // Validate source is still alive.
        match kind {
            CaptureSourceKind::Output(weak) => {
                let _ = weak.upgrade()?;
            }
            CaptureSourceKind::Toplevel {
                window_id,
                toplevel,
            } => {
                let _ = toplevel.upgrade()?;
                let win = self.core.windows.get(*window_id)?;
                if !win.is_mapped || !win.toplevel.alive() {
                    return None;
                }
            }
        }
        Some(BufferConstraints {
            size: Size::from((CURSOR_CAPTURE_BUFFER_DIM, CURSOR_CAPTURE_BUFFER_DIM)),
            shm: SUPPORTED_CAPTURE_SHM_FORMATS.to_vec(),
            dma: None,
        })
    }

    fn new_session(&mut self, session: ExtCaptureSession) {
        self.core.protocols.image_copy_capture_state.cleanup();
        let Some(target) = session
            .source()
            .user_data()
            .get::<CaptureSourceKind>()
            .cloned()
        else {
            session.stop();
            return;
        };
        let last_size = session
            .current_constraints()
            .map_or_else(|| Size::from((1, 1)), |c| c.size);
        self.core
            .capture
            .ext_sessions
            .push(TrackedExtCaptureSession {
                session,
                target,
                last_size,
                first_frame_sent: false,
                dirty: true,
                parked_frame: None,
            });
    }

    fn new_cursor_session(&mut self, session: CursorSession) {
        self.core.protocols.image_copy_capture_state.cleanup();
        let Some(target) = session
            .source()
            .user_data()
            .get::<CaptureSourceKind>()
            .cloned()
        else {
            session.stop();
            return;
        };
        self.sync_single_cursor_session_metadata(&session, &target);
        self.core
            .capture
            .ext_cursor_sessions
            .push(TrackedExtCursorSession {
                session,
                target,
                first_frame_sent: false,
                dirty: true,
                parked_frame: None,
            });
    }

    fn frame(&mut self, session_ref: &ExtCaptureSessionRef, frame: ExtCaptureFrame) {
        let Some(idx) = self
            .core
            .capture
            .ext_sessions
            .iter()
            .position(|s| s.session == *session_ref)
        else {
            frame.fail(CaptureFailureReason::Stopped);
            return;
        };

        let should_capture_now = self
            .core
            .capture
            .ext_sessions
            .get(idx)
            .is_some_and(|s| !s.first_frame_sent || s.dirty);

        if should_capture_now {
            self.execute_ext_session_frame_by_index(idx, frame);
        } else if let Some(entry) = self.core.capture.ext_sessions.get_mut(idx) {
            entry.parked_frame = Some(frame);
        }
    }

    fn cursor_frame(&mut self, session_ref: &CursorSessionRef, frame: ExtCaptureFrame) {
        let Some(idx) = self
            .core
            .capture
            .ext_cursor_sessions
            .iter()
            .position(|s| s.session == *session_ref)
        else {
            frame.fail(CaptureFailureReason::Stopped);
            return;
        };

        let should_capture_now = self
            .core
            .capture
            .ext_cursor_sessions
            .get(idx)
            .is_some_and(|s| !s.first_frame_sent || s.dirty);

        if should_capture_now {
            self.execute_ext_cursor_frame_by_index(idx, frame);
        } else if let Some(entry) = self.core.capture.ext_cursor_sessions.get_mut(idx) {
            entry.parked_frame = Some(frame);
        }
    }

    fn frame_aborted(&mut self, frame_ref: ExtCaptureFrameRef) {
        for entry in &mut self.core.capture.ext_sessions {
            if entry
                .parked_frame
                .as_ref()
                .is_some_and(|parked| *parked == frame_ref)
            {
                entry.parked_frame = None;
            }
        }
        for entry in &mut self.core.capture.ext_cursor_sessions {
            if entry
                .parked_frame
                .as_ref()
                .is_some_and(|parked| *parked == frame_ref)
            {
                entry.parked_frame = None;
            }
        }
    }

    fn session_destroyed(&mut self, session_ref: ExtCaptureSessionRef) {
        self.core
            .capture
            .ext_sessions
            .retain(|s| s.session != session_ref && s.session.alive());
        self.core.protocols.image_copy_capture_state.cleanup();
    }

    fn cursor_session_destroyed(&mut self, session_ref: CursorSessionRef) {
        self.core
            .capture
            .ext_cursor_sessions
            .retain(|s| s.session != session_ref && s.session.alive());
        self.core.protocols.image_copy_capture_state.cleanup();
    }
}

// ============================================================================
// Coordinate Math, Constraint Calculation & GPU Capture Execution
// ============================================================================

/// Maps an output-local logical rectangle (`zwlr_screencopy_manager_v1.capture_output_region`,
/// matching `xdg_output.logical_size`) into the output's raw hardware `mode_size` buffer space,
/// handling fractional scale and all 8 Wayland output rotation/flip `Transform`s accurately.
#[must_use]
pub fn compute_wlr_region_buffer_rect(
    mode_size: Size<i32, Physical>,
    output_transform: Transform,
    fractional_scale: f64,
    logical_region: Option<Rectangle<i32, Logical>>,
) -> Option<Rectangle<i32, BufferCoord>> {
    if mode_size.w <= 0 || mode_size.h <= 0 {
        return None;
    }
    let Some(req_log) = logical_region else {
        return Some(Rectangle::from_size(Size::from((mode_size.w, mode_size.h))));
    };
    if req_log.size.w <= 0 || req_log.size.h <= 0 {
        return None;
    }

    let safe_scale = if fractional_scale.is_finite() && fractional_scale > 0.0 {
        fractional_scale
    } else {
        1.0
    };
    let output_phys_size = output_transform.transform_size(mode_size);
    let output_logical_size = output_phys_size
        .to_f64()
        .to_logical(safe_scale)
        .to_i32_round();
    let output_logical_bounds = Rectangle::from_size(output_logical_size);

    let clipped_log = req_log.intersection(output_logical_bounds)?;
    if clipped_log.size.w <= 0 || clipped_log.size.h <= 0 {
        return None;
    }

    let upright_phys = clipped_log
        .to_f64()
        .to_physical_precise_round::<_, i32>(Scale::from(safe_scale));
    let upright_bounds = Rectangle::from_size(output_phys_size);
    let clamped_upright = upright_phys.intersection(upright_bounds)?;
    if clamped_upright.size.w <= 0 || clamped_upright.size.h <= 0 {
        return None;
    }

    let raw_phys = output_transform
        .invert()
        .transform_rect_in(clamped_upright, &output_phys_size);
    let raw_bounds = Rectangle::from_size(mode_size);
    let clamped_raw = raw_phys.intersection(raw_bounds)?;
    if clamped_raw.size.w <= 0 || clamped_raw.size.h <= 0 {
        return None;
    }

    Some(Rectangle::new(
        (clamped_raw.loc.x, clamped_raw.loc.y).into(),
        (clamped_raw.size.w, clamped_raw.size.h).into(),
    ))
}

/// Validates a client `WlBuffer` against expected `(width, height)` for `wlr-screencopy-v1`.
fn validate_wlr_client_buffer(
    buffer: &WlBuffer,
    expected_size: Size<i32, BufferCoord>,
) -> Result<(), &'static str> {
    if expected_size.w <= 0 || expected_size.h <= 0 {
        return Err("invalid capture target dimensions");
    }
    match buffer_type(buffer) {
        Some(BufferType::Shm) => with_buffer_contents(buffer, |_, pool_len, data| {
            if data.width != expected_size.w || data.height != expected_size.h {
                return Err("wl_shm buffer width/height mismatch");
            }
            if !SUPPORTED_CAPTURE_SHM_FORMATS.contains(&data.format) {
                return Err("unsupported wl_shm pixel format");
            }
            let min_stride = expected_size.w.checked_mul(4).ok_or("stride overflow")?;
            if data.stride < min_stride || data.offset < 0 {
                return Err("invalid wl_shm stride or negative offset");
            }
            let offset = usize::try_from(data.offset).map_err(|_| "invalid offset")?;
            let stride = usize::try_from(data.stride).map_err(|_| "invalid stride")?;
            let h_minus_1 = usize::try_from(expected_size.h - 1).unwrap_or(0);
            let row_bytes = usize::try_from(min_stride).map_err(|_| "invalid row bytes")?;
            let needed = offset
                .checked_add(h_minus_1.checked_mul(stride).ok_or("pool size overflow")?)
                .and_then(|v| v.checked_add(row_bytes))
                .ok_or("pool size overflow")?;
            if needed > pool_len {
                return Err("wl_shm pool smaller than required capture footprint");
            }
            Ok(())
        })
        .map_err(|_| "failed to inspect wl_shm buffer")?,
        Some(BufferType::Dma) => {
            let dmabuf = get_dmabuf(buffer).map_err(|_| "failed to extract dmabuf")?;
            let sz = dmabuf.size();
            if sz.w != expected_size.w || sz.h != expected_size.h {
                return Err("dmabuf width/height mismatch");
            }
            if !SUPPORTED_CAPTURE_FOURCCS.contains(&dmabuf.format().code) {
                return Err("unsupported dmabuf fourcc format");
            }
            Ok(())
        }
        _ => Err("unsupported wl_buffer backing type"),
    }
}

/// Copies tightly-packed `Abgr8888` (`[R, G, B, A]`) source pixels into a raw shared-memory pool
/// pointer using raw pointer writes (avoiding `&mut [u8]` aliasing UB on client-mapped `wl_shm`
/// pools) with stride support and R/B channel swizzling for `Argb8888` / `Xrgb8888`.
///
/// # Safety
/// `pool_ptr` must be valid for writes across `0..pool_len` for the duration of this call.
#[expect(
    clippy::too_many_arguments,
    reason = "Raw SIGBUS-safe wl_shm destination pointer, pool length, offset, stride, and pixel format"
)]
pub unsafe fn copy_abgr8888_to_shm_raw(
    src_rgba: &[u8],
    width: i32,
    height: i32,
    pool_ptr: *mut u8,
    pool_len: usize,
    offset: i32,
    stride: i32,
    dst_format: wl_shm::Format,
) -> Result<(), String> {
    if width <= 0 || height <= 0 || offset < 0 || pool_ptr.is_null() {
        return Err(String::from(
            "invalid shm destination dimensions or null pointer",
        ));
    }
    let w = usize::try_from(width).map_err(|_| String::from("invalid width"))?;
    let h = usize::try_from(height).map_err(|_| String::from("invalid height"))?;
    let row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| String::from("row byte size overflow"))?;
    let src_needed = row_bytes
        .checked_mul(h)
        .ok_or_else(|| String::from("source byte size overflow"))?;
    if src_rgba.len() < src_needed {
        return Err(String::from("source pixel buffer shorter than expected"));
    }

    let dst_offset = usize::try_from(offset).map_err(|_| String::from("invalid offset"))?;
    let dst_stride = usize::try_from(stride).map_err(|_| String::from("invalid stride"))?;
    if dst_stride < row_bytes {
        return Err(String::from("destination stride smaller than width * 4"));
    }

    let last_row_offset = dst_offset
        .checked_add(
            h.saturating_sub(1)
                .checked_mul(dst_stride)
                .ok_or_else(|| String::from("stride overflow"))?,
        )
        .and_then(|v| v.checked_add(row_bytes))
        .ok_or_else(|| String::from("pool bounds overflow"))?;
    if last_row_offset > pool_len {
        return Err(String::from("destination shm pool too small"));
    }

    for y in 0..h {
        let src_start = y * row_bytes;
        let Some(src_row) = src_rgba.get(src_start..src_start + row_bytes) else {
            return Err(String::from("source row out of bounds"));
        };
        let dst_row_byte_off = dst_offset + y * dst_stride;

        // SAFETY: `dst_row_byte_off + row_bytes <= last_row_offset <= pool_len` verified above.
        unsafe {
            let dst_row_ptr = pool_ptr.add(dst_row_byte_off);
            match dst_format {
                wl_shm::Format::Abgr8888 => {
                    ptr::copy_nonoverlapping(src_row.as_ptr(), dst_row_ptr, row_bytes);
                }
                wl_shm::Format::Xbgr8888 => {
                    for (px_idx, &[r, g, b, _]) in src_row.as_chunks::<4>().0.iter().enumerate() {
                        let p = dst_row_ptr.add(px_idx * 4);
                        p.write(r);
                        p.add(1).write(g);
                        p.add(2).write(b);
                        p.add(3).write(0xFF);
                    }
                }
                wl_shm::Format::Argb8888 => {
                    for (px_idx, &[r, g, b, a]) in src_row.as_chunks::<4>().0.iter().enumerate() {
                        let p = dst_row_ptr.add(px_idx * 4);
                        p.write(b);
                        p.add(1).write(g);
                        p.add(2).write(r);
                        p.add(3).write(a);
                    }
                }
                wl_shm::Format::Xrgb8888 => {
                    for (px_idx, &[r, g, b, _]) in src_row.as_chunks::<4>().0.iter().enumerate() {
                        let p = dst_row_ptr.add(px_idx * 4);
                        p.write(b);
                        p.add(1).write(g);
                        p.add(2).write(r);
                        p.add(3).write(0xFF);
                    }
                }
                _ => return Err(String::from("unsupported wl_shm format")),
            }
        }
    }

    Ok(())
}

impl State {
    fn query_backend_dmabuf_capture_constraints(&mut self) -> Option<DmabufConstraints> {
        let (node, format_set): (DrmNode, FormatSet) = match &mut self.backend {
            Backend::Winit(wb) => {
                let renderer = wb.graphics.renderer();
                let node = EGLDevice::device_for_display(renderer.egl_context().display())
                    .ok()
                    .and_then(|d| d.try_get_render_node().ok().flatten())?;
                let set = Bind::<Dmabuf>::supported_formats(renderer)?;
                (node, set)
            }
            Backend::Tty(tty) => {
                let node = tty.render_gpu;
                let renderer = tty.gpus.single_renderer(&node).ok()?;
                let set = Bind::<Dmabuf>::supported_formats(renderer.as_ref())?;
                (node, set)
            }
            #[cfg(test)]
            Backend::Headless => return None,
        };

        let mut formats: Vec<(Fourcc, Vec<Modifier>)> = Vec::new();
        for &code in &SUPPORTED_CAPTURE_FOURCCS {
            let mods: Vec<Modifier> = format_set
                .iter()
                .filter(|f| f.code == code && f.modifier != Modifier::Invalid)
                .map(|f| f.modifier)
                .collect();
            if !mods.is_empty() {
                formats.push((code, mods));
            }
        }
        if formats.is_empty() {
            return None;
        }
        Some(DmabufConstraints { node, formats })
    }

    fn compute_ext_capture_constraints(
        &mut self,
        target: &CaptureSourceKind,
    ) -> Option<BufferConstraints> {
        let size = match target {
            CaptureSourceKind::Output(weak_out) => {
                let output = weak_out.upgrade()?;
                let mode = output.current_mode()?;
                if mode.size.w <= 0 || mode.size.h <= 0 {
                    return None;
                }
                Size::from((mode.size.w, mode.size.h))
            }
            CaptureSourceKind::Toplevel {
                window_id,
                toplevel,
            } => {
                let _ = toplevel.upgrade()?;
                let (size, _) = self.compute_toplevel_capture_size_and_scale(*window_id)?;
                size
            }
        };

        let dma = self.query_backend_dmabuf_capture_constraints();
        Some(BufferConstraints {
            size,
            shm: SUPPORTED_CAPTURE_SHM_FORMATS.to_vec(),
            dma,
        })
    }

    fn compute_toplevel_capture_size_and_scale(
        &self,
        window_id: WindowId,
    ) -> Option<(Size<i32, BufferCoord>, f64)> {
        let win = self.core.windows.get(window_id)?;
        if !win.is_mapped || !win.toplevel.alive() {
            return None;
        }
        let scale = win
            .workspace
            .and_then(|ws_id| {
                self.core.layout.monitors.iter().find_map(|(out_id, mon)| {
                    (mon.active_workspace == ws_id
                        || self.core.layout.active_special_workspace == Some(ws_id))
                    .then_some(*out_id)
                })
            })
            .and_then(|out_id| self.core.outputs.get(out_id))
            .map_or(1.0, |rt| rt.output.current_scale().fractional_scale());

        let wl_surf = win.toplevel.wl_surface();
        let (log_w, log_h) = if let Some(geo) = window_geometry_rect(wl_surf)
            && geo.size.w > 0
            && geo.size.h > 0
        {
            (f64::from(geo.size.w), f64::from(geo.size.h))
        } else {
            (
                win.render_rect.width.max(1.0),
                win.render_rect.height.max(1.0),
            )
        };

        let phys_w = ((log_w * scale).round() as i32).max(1);
        let phys_h = ((log_h * scale).round() as i32).max(1);
        Some((Size::from((phys_w, phys_h)), scale))
    }

    fn init_wlr_screencopy_frame(
        &mut self,
        data_init: &mut DataInit<'_, State>,
        frame_new: New<ZwlrScreencopyFrameV1>,
        overlay_cursor: bool,
        wl_output: &WlOutput,
        logical_region: Option<Rectangle<i32, Logical>>,
    ) {
        let resolved = Output::from_resource(wl_output).and_then(|output| {
            let exists = self.core.outputs.values().any(|rt| rt.output == output);
            if !exists {
                return None;
            }
            let mode = output.current_mode()?;
            let transform = output.current_transform();
            let scale = output.current_scale().fractional_scale();
            let buf_rect =
                compute_wlr_region_buffer_rect(mode.size, transform, scale, logical_region)?;
            Some(WlrFrameSpec {
                output: output.downgrade(),
                overlay_cursor,
                buf_rect,
            })
        });

        let Some(spec) = resolved else {
            let obj = data_init.init(
                frame_new,
                WlrScreencopyFrameUserData {
                    inner: Mutex::new(WlrFrameInner {
                        spec: None,
                        used: false,
                    }),
                },
            );
            obj.failed();
            return;
        };

        let width = u32::try_from(spec.buf_rect.size.w.max(1)).unwrap_or(1);
        let height = u32::try_from(spec.buf_rect.size.h.max(1)).unwrap_or(1);
        let stride = width.saturating_mul(4);
        let dmabuf_fourcc = self
            .query_backend_dmabuf_capture_constraints()
            .and_then(|dma| dma.formats.first().map(|(code, _)| *code));

        let obj = data_init.init(
            frame_new,
            WlrScreencopyFrameUserData {
                inner: Mutex::new(WlrFrameInner {
                    spec: Some(spec),
                    used: false,
                }),
            },
        );

        obj.buffer(wl_shm::Format::Argb8888, width, height, stride);
        if obj.version() >= zwlr_screencopy_frame_v1::EVT_LINUX_DMABUF_SINCE
            && let Some(code) = dmabuf_fourcc
        {
            obj.linux_dmabuf(code as u32, width, height);
        }
        if obj.version() >= zwlr_screencopy_frame_v1::EVT_BUFFER_DONE_SINCE {
            obj.buffer_done();
        }
    }

    fn enqueue_or_execute_wlr_damage_frame(
        &mut self,
        frame_obj: &ZwlrScreencopyFrameV1,
        spec: WlrFrameSpec,
        buffer: WlBuffer,
    ) {
        let Some(output) = spec.output.upgrade() else {
            frame_obj.failed();
            return;
        };
        let Some(output_id) = self
            .core
            .outputs
            .iter()
            .find_map(|(id, rt)| (rt.output == output).then_some(id))
        else {
            frame_obj.failed();
            return;
        };

        let is_dirty = self
            .core
            .protocols
            .wlr_screencopy_state
            .output_damage_dirty
            .get(&output_id)
            .copied()
            .unwrap_or(true);

        if is_dirty {
            self.core
                .protocols
                .wlr_screencopy_state
                .output_damage_dirty
                .insert(output_id, false);
            self.execute_wlr_screencopy_frame(frame_obj, &spec, &buffer, true);
        } else {
            self.core
                .protocols
                .wlr_screencopy_state
                .pending_damage_frames
                .push(PendingWlrDamageFrame {
                    frame: frame_obj.clone(),
                    spec,
                    buffer,
                });
            self.arm_copy_deadline();
        }
    }

    // Coalesce parked copies. Real damage may drain the queue earlier. Never
    // schedule a KMS commit or wake unrelated image-copy sessions on timeout.
    fn arm_copy_deadline(&mut self) {
        use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
        let manager = &mut self.core.protocols.wlr_screencopy_state;
        if manager.deadline_armed || manager.pending_damage_frames.is_empty() {
            return;
        }
        manager.deadline_armed = true;
        if self
            .core
            .loop_handle
            .insert_source(
                Timer::from_duration(Duration::from_millis(33)),
                |_, (), state| {
                    state.finish_static_copies();
                    TimeoutAction::Drop
                },
            )
            .is_err()
        {
            self.finish_static_copies();
        }
    }

    fn finish_static_copies(&mut self) {
        let manager = &mut self.core.protocols.wlr_screencopy_state;
        manager.deadline_armed = false;
        for item in std::mem::take(&mut manager.pending_damage_frames) {
            self.execute_wlr_screencopy_frame(&item.frame, &item.spec, &item.buffer, true);
        }
    }

    fn execute_wlr_screencopy_frame(
        &mut self,
        frame_obj: &ZwlrScreencopyFrameV1,
        spec: &WlrFrameSpec,
        buffer: &WlBuffer,
        report_damage: bool,
    ) {
        if !frame_obj.is_alive() {
            return;
        }
        let Some(output) = spec.output.upgrade() else {
            frame_obj.failed();
            return;
        };
        let Some(output_id) = self
            .core
            .outputs
            .iter()
            .find_map(|(id, rt)| (rt.output == output).then_some(id))
        else {
            frame_obj.failed();
            return;
        };

        let copy_res = self.capture_output_region_to_buffer(
            output_id,
            spec.buf_rect,
            spec.overlay_cursor,
            buffer,
        );

        match copy_res {
            Ok(_) => {
                frame_obj.flags(WlrFrameFlags::empty());
                if report_damage
                    && frame_obj.version() >= zwlr_screencopy_frame_v1::EVT_DAMAGE_SINCE
                {
                    let w = u32::try_from(spec.buf_rect.size.w.max(1)).unwrap_or(1);
                    let h = u32::try_from(spec.buf_rect.size.h.max(1)).unwrap_or(1);
                    frame_obj.damage(0, 0, w, h);
                }
                let now = Duration::from(Clock::<Monotonic>::new().now());
                let secs = now.as_secs();
                let tv_sec_hi = (secs >> 32) as u32;
                let tv_sec_lo = (secs & 0xFFFF_FFFF) as u32;
                let tv_nsec = now.subsec_nanos();
                frame_obj.ready(tv_sec_hi, tv_sec_lo, tv_nsec);
            }
            Err(err) => {
                tracing::warn!(error = %err, "wlr-screencopy-v1 frame capture failed");
                frame_obj.failed();
            }
        }
    }

    fn execute_ext_session_frame_by_index(&mut self, idx: usize, frame: ExtCaptureFrame) {
        let Some((target, draw_cursor, last_size)) = self
            .core
            .capture
            .ext_sessions
            .get(idx)
            .map(|s| (s.target.clone(), s.session.draw_cursor(), s.last_size))
        else {
            frame.fail(CaptureFailureReason::Stopped);
            return;
        };

        let buffer = frame.buffer();
        match target {
            CaptureSourceKind::Output(weak_out) => {
                let Some(output) = weak_out.upgrade() else {
                    if idx < self.core.capture.ext_sessions.len() {
                        let removed = self.core.capture.ext_sessions.swap_remove(idx);
                        removed.session.stop();
                    }
                    frame.fail(CaptureFailureReason::Stopped);
                    return;
                };
                let Some(output_id) = self
                    .core
                    .outputs
                    .iter()
                    .find_map(|(id, rt)| (rt.output == output).then_some(id))
                else {
                    if idx < self.core.capture.ext_sessions.len() {
                        let removed = self.core.capture.ext_sessions.swap_remove(idx);
                        removed.session.stop();
                    }
                    frame.fail(CaptureFailureReason::Stopped);
                    return;
                };
                let Some(mode) = output.current_mode() else {
                    frame.fail(CaptureFailureReason::Unknown);
                    return;
                };
                let cur_size = Size::from((mode.size.w, mode.size.h));
                if cur_size != last_size {
                    if let Some(new_constraints) =
                        self.compute_ext_capture_constraints(&CaptureSourceKind::Output(weak_out))
                        && let Some(entry) = self.core.capture.ext_sessions.get_mut(idx)
                    {
                        entry.session.update_constraints(new_constraints);
                        entry.last_size = cur_size;
                    }
                    frame.fail(CaptureFailureReason::BufferConstraints);
                    return;
                }

                let full_rect = Rectangle::from_size(cur_size);
                match self.capture_output_region_to_buffer(
                    output_id,
                    full_rect,
                    draw_cursor,
                    &buffer,
                ) {
                    Ok(output_transform) => {
                        if let Some(entry) = self.core.capture.ext_sessions.get_mut(idx) {
                            entry.first_frame_sent = true;
                            entry.dirty = false;
                        }
                        let now = Duration::from(Clock::<Monotonic>::new().now());
                        frame.success(output_transform, Some(vec![full_rect]), now);
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "ext-image-copy-capture output frame failed");
                        frame.fail(CaptureFailureReason::Unknown);
                    }
                }
            }
            CaptureSourceKind::Toplevel {
                window_id,
                toplevel,
            } => {
                if toplevel.upgrade().is_none() || !self.core.windows.contains_key(window_id) {
                    if idx < self.core.capture.ext_sessions.len() {
                        let removed = self.core.capture.ext_sessions.swap_remove(idx);
                        removed.session.stop();
                    }
                    frame.fail(CaptureFailureReason::Stopped);
                    return;
                }
                let Some((cur_size, scale)) =
                    self.compute_toplevel_capture_size_and_scale(window_id)
                else {
                    if idx < self.core.capture.ext_sessions.len() {
                        let removed = self.core.capture.ext_sessions.swap_remove(idx);
                        removed.session.stop();
                    }
                    frame.fail(CaptureFailureReason::Stopped);
                    return;
                };

                if cur_size != last_size {
                    if let Some(new_constraints) =
                        self.compute_ext_capture_constraints(&CaptureSourceKind::Toplevel {
                            window_id,
                            toplevel,
                        })
                        && let Some(entry) = self.core.capture.ext_sessions.get_mut(idx)
                    {
                        entry.session.update_constraints(new_constraints);
                        entry.last_size = cur_size;
                    }
                    frame.fail(CaptureFailureReason::BufferConstraints);
                    return;
                }

                let full_rect = Rectangle::from_size(cur_size);
                match self.capture_toplevel_to_buffer(
                    window_id,
                    cur_size,
                    scale,
                    draw_cursor,
                    &buffer,
                ) {
                    Ok(()) => {
                        if let Some(entry) = self.core.capture.ext_sessions.get_mut(idx) {
                            entry.first_frame_sent = true;
                            entry.dirty = false;
                        }
                        let now = Duration::from(Clock::<Monotonic>::new().now());
                        frame.success(Transform::Normal, Some(vec![full_rect]), now);
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "ext-image-copy-capture toplevel frame failed");
                        frame.fail(CaptureFailureReason::Unknown);
                    }
                }
            }
        }
    }

    fn execute_ext_cursor_frame_by_index(&mut self, idx: usize, frame: ExtCaptureFrame) {
        let Some(target) = self
            .core
            .capture
            .ext_cursor_sessions
            .get(idx)
            .map(|s| s.target.clone())
        else {
            frame.fail(CaptureFailureReason::Stopped);
            return;
        };

        if let Some(entry) = self.core.capture.ext_cursor_sessions.get(idx) {
            self.sync_single_cursor_session_metadata(&entry.session, &target);
        }

        let buffer = frame.buffer();
        let dim = Size::from((CURSOR_CAPTURE_BUFFER_DIM, CURSOR_CAPTURE_BUFFER_DIM));
        match self.capture_cursor_to_buffer(dim, &buffer) {
            Ok(()) => {
                if let Some(entry) = self.core.capture.ext_cursor_sessions.get_mut(idx) {
                    entry.first_frame_sent = true;
                    entry.dirty = false;
                }
                let now = Duration::from(Clock::<Monotonic>::new().now());
                frame.success(
                    Transform::Normal,
                    Some(vec![Rectangle::from_size(dim)]),
                    now,
                );
            }
            Err(err) => {
                tracing::warn!(error = %err, "ext-image-copy-capture cursor frame failed");
                frame.fail(CaptureFailureReason::Unknown);
            }
        }
    }

    fn sync_single_cursor_session_metadata(
        &self,
        cursor_session: &CursorSession,
        target: &CaptureSourceKind,
    ) {
        let hotspot = match &self.core.cursor_status {
            CursorImageStatus::Surface(surf) if surf.alive() => {
                compositor::with_states(surf, |states| {
                    states
                        .data_map
                        .get::<Mutex<CursorImageAttributes>>()
                        .and_then(|m| m.lock().ok())
                        .map(|attrs| Point::from((attrs.hotspot.x, attrs.hotspot.y)))
                        .unwrap_or_else(|| Point::from((0, 0)))
                })
            }
            CursorImageStatus::Named(_) => {
                let hot = self
                    .core
                    .capture
                    .cursors
                    .resolve(
                        &self.core.cursor_status,
                        1.0,
                        self.core.active_theme.is_dark,
                        None,
                    )
                    .map(|buf| buf.hotspot)
                    .unwrap_or_default();
                Point::from((hot.x, hot.y))
            }
            _ => Point::from((0, 0)),
        };
        cursor_session.set_cursor_hotspot(hotspot);

        let ptr = self.core.pointer.current_location();
        let pos_in_source: Option<Point<i32, BufferCoord>> = match target {
            CaptureSourceKind::Output(weak_out) => weak_out.upgrade().and_then(|output| {
                let out_id = self
                    .core
                    .outputs
                    .iter()
                    .find_map(|(id, rt)| (rt.output == output).then_some(id))?;
                let mon = self.core.layout.monitors.get(&out_id)?;
                if !mon.logical_rect.contains_point(ptr.x, ptr.y) {
                    return None;
                }
                let scale = output.current_scale().fractional_scale();
                let bx = ((ptr.x - mon.logical_rect.x) * scale).round() as i32;
                let by = ((ptr.y - mon.logical_rect.y) * scale).round() as i32;
                Some(Point::from((bx, by)))
            }),
            CaptureSourceKind::Toplevel { window_id, .. } => {
                if self.is_session_locked() {
                    None
                } else {
                    self.core.windows.get(*window_id).and_then(|win| {
                        if !win.is_mapped || !win.render_rect.contains_point(ptr.x, ptr.y) {
                            return None;
                        }
                        let (_, scale) =
                            self.compute_toplevel_capture_size_and_scale(*window_id)?;
                        let bx = ((ptr.x - win.render_rect.x) * scale).round() as i32;
                        let by = ((ptr.y - win.render_rect.y) * scale).round() as i32;
                        Some(Point::from((bx, by)))
                    })
                }
            }
        };
        cursor_session.set_cursor_pos(pos_in_source);
    }

    fn capture_output_region_to_buffer(
        &mut self,
        output_id: OutputId,
        buf_rect: Rectangle<i32, BufferCoord>,
        include_cursor: bool,
        dst_buffer: &WlBuffer,
    ) -> Result<Transform, String> {
        let core = &mut self.core;
        match &mut self.backend {
            Backend::Winit(wb) => render_output_capture_generic(
                wb.graphics.renderer(),
                core,
                output_id,
                buf_rect,
                include_cursor,
                dst_buffer,
            ),
            Backend::Tty(tty) => {
                let render_gpu = tty.render_gpu;
                let mut renderer = tty
                    .gpus
                    .single_renderer(&render_gpu)
                    .map_err(|e| format!("failed to acquire TTY MultiRenderer for capture: {e}"))?;
                render_output_capture_generic(
                    &mut renderer,
                    core,
                    output_id,
                    buf_rect,
                    include_cursor,
                    dst_buffer,
                )
            }
            #[cfg(test)]
            Backend::Headless => Err(String::from("headless test backend has no GPU renderer")),
        }
    }

    fn capture_toplevel_to_buffer(
        &mut self,
        window_id: WindowId,
        target_size: Size<i32, BufferCoord>,
        scale: f64,
        include_cursor: bool,
        dst_buffer: &WlBuffer,
    ) -> Result<(), String> {
        let core = &mut self.core;
        match &mut self.backend {
            Backend::Winit(wb) => render_toplevel_capture_generic(
                wb.graphics.renderer(),
                core,
                window_id,
                target_size,
                scale,
                include_cursor,
                dst_buffer,
            ),
            Backend::Tty(tty) => {
                let render_gpu = tty.render_gpu;
                let mut renderer = tty.gpus.single_renderer(&render_gpu).map_err(|e| {
                    format!("failed to acquire TTY MultiRenderer for toplevel capture: {e}")
                })?;
                render_toplevel_capture_generic(
                    &mut renderer,
                    core,
                    window_id,
                    target_size,
                    scale,
                    include_cursor,
                    dst_buffer,
                )
            }
            #[cfg(test)]
            Backend::Headless => Err(String::from("headless test backend has no GPU renderer")),
        }
    }

    fn capture_cursor_to_buffer(
        &mut self,
        target_size: Size<i32, BufferCoord>,
        dst_buffer: &WlBuffer,
    ) -> Result<(), String> {
        let core = &mut self.core;
        match &mut self.backend {
            Backend::Winit(wb) => {
                render_cursor_capture_generic(wb.graphics.renderer(), core, target_size, dst_buffer)
            }
            Backend::Tty(tty) => {
                let render_gpu = tty.render_gpu;
                let mut renderer = tty.gpus.single_renderer(&render_gpu).map_err(|e| {
                    format!("failed to acquire TTY MultiRenderer for cursor capture: {e}")
                })?;
                render_cursor_capture_generic(&mut renderer, core, target_size, dst_buffer)
            }
            #[cfg(test)]
            Backend::Headless => Err(String::from("headless test backend has no GPU renderer")),
        }
    }

    // ========================================================================
    // Lifecycle & Damage Notification Hooks Called Across Compositor Subsystems
    // ========================================================================

    /// Marks all capture streams dirty (e.g., on session lock/unlock transitions) and fulfills
    /// any parked `copy_with_damage` or `ext-image-copy-capture` frames immediately.
    pub fn notify_all_captures_dirty(&mut self) {
        let out_ids: Vec<OutputId> = self.core.outputs.keys().collect();
        for oid in out_ids {
            self.notify_output_capture_damage(oid);
        }
        let win_ids: Vec<WindowId> = self.core.windows.keys().collect();
        for wid in win_ids {
            self.notify_window_capture_damage(wid);
        }
    }

    /// Marks `output_id` dirty for active capture streams and fulfills any parked frames waiting
    /// on output damage.
    pub fn notify_output_capture_damage(&mut self, output_id: OutputId) {
        self.core
            .protocols
            .wlr_screencopy_state
            .output_damage_dirty
            .insert(output_id, true);

        let Some(output) = self.core.outputs.get(output_id).map(|rt| rt.output.clone()) else {
            return;
        };

        // 1. Drain any parked `zwlr_screencopy_frame_v1.copy_with_damage` frames targeting `output`.
        let mut remaining_wlr = Vec::new();
        let mut ready_wlr = Vec::new();
        for pending in self
            .core
            .protocols
            .wlr_screencopy_state
            .pending_damage_frames
            .drain(..)
        {
            if !pending.frame.is_alive() {
                continue;
            }
            if pending.spec.output.upgrade().as_ref() == Some(&output) {
                ready_wlr.push(pending);
            } else {
                remaining_wlr.push(pending);
            }
        }
        self.core
            .protocols
            .wlr_screencopy_state
            .pending_damage_frames = remaining_wlr;

        if !ready_wlr.is_empty() {
            self.core
                .protocols
                .wlr_screencopy_state
                .output_damage_dirty
                .insert(output_id, false);
            for item in ready_wlr {
                self.execute_wlr_screencopy_frame(&item.frame, &item.spec, &item.buffer, true);
            }
        }

        // 2. Wake any parked `ext-image-copy-capture` sessions targeting `output`.
        let mut indices_to_run: Vec<usize> = Vec::new();
        for (idx, entry) in self.core.capture.ext_sessions.iter_mut().enumerate() {
            if let CaptureSourceKind::Output(ref weak_out) = entry.target
                && weak_out.upgrade().as_ref() == Some(&output)
            {
                entry.dirty = true;
                if entry.parked_frame.is_some() {
                    indices_to_run.push(idx);
                }
            }
        }
        for idx in indices_to_run.into_iter().rev() {
            let parked = self
                .core
                .capture
                .ext_sessions
                .get_mut(idx)
                .and_then(|e| e.parked_frame.take());
            if let Some(frame) = parked {
                self.execute_ext_session_frame_by_index(idx, frame);
            }
        }
    }

    /// Marks `window_id` dirty for active toplevel capture sessions (and its hosting output's
    /// output-capture sessions), fulfilling parked toplevel capture frames.
    pub fn notify_window_capture_damage(&mut self, window_id: WindowId) {
        let mut indices_to_run: Vec<usize> = Vec::new();
        for (idx, entry) in self.core.capture.ext_sessions.iter_mut().enumerate() {
            if let CaptureSourceKind::Toplevel {
                window_id: target_wid,
                ..
            } = entry.target
                && target_wid == window_id
            {
                entry.dirty = true;
                if entry.parked_frame.is_some() {
                    indices_to_run.push(idx);
                }
            }
        }
        for idx in indices_to_run.into_iter().rev() {
            let parked = self
                .core
                .capture
                .ext_sessions
                .get_mut(idx)
                .and_then(|e| e.parked_frame.take());
            if let Some(frame) = parked {
                self.execute_ext_session_frame_by_index(idx, frame);
            }
        }
    }

    /// Updates cursor positions on active cursor sessions and wakes `draw_cursor` / cursor sessions
    /// whenever the pointer moves or changes cursor image.
    pub fn notify_cursor_capture_activity(&mut self) {
        if self.core.capture.ext_cursor_sessions.is_empty()
            && !self
                .core
                .capture
                .ext_sessions
                .iter()
                .any(|s| s.session.draw_cursor())
        {
            return;
        }

        let targets: Vec<CaptureSourceKind> = self
            .core
            .capture
            .ext_cursor_sessions
            .iter()
            .map(|s| s.target.clone())
            .collect();
        for (idx, target) in targets.into_iter().enumerate() {
            if let Some(entry) = self.core.capture.ext_cursor_sessions.get(idx) {
                self.sync_single_cursor_session_metadata(&entry.session, &target);
            }
        }

        let mut cursor_indices: Vec<usize> = Vec::new();
        for (idx, entry) in self.core.capture.ext_cursor_sessions.iter_mut().enumerate() {
            entry.dirty = true;
            if entry.parked_frame.is_some() {
                cursor_indices.push(idx);
            }
        }
        for idx in cursor_indices.into_iter().rev() {
            let parked = self
                .core
                .capture
                .ext_cursor_sessions
                .get_mut(idx)
                .and_then(|e| e.parked_frame.take());
            if let Some(frame) = parked {
                self.execute_ext_cursor_frame_by_index(idx, frame);
            }
        }

        let mut session_indices: Vec<usize> = Vec::new();
        for (idx, entry) in self.core.capture.ext_sessions.iter_mut().enumerate() {
            if entry.session.draw_cursor() {
                entry.dirty = true;
                if entry.parked_frame.is_some() {
                    session_indices.push(idx);
                }
            }
        }
        for idx in session_indices.into_iter().rev() {
            let parked = self
                .core
                .capture
                .ext_sessions
                .get_mut(idx)
                .and_then(|e| e.parked_frame.take());
            if let Some(frame) = parked {
                self.execute_ext_session_frame_by_index(idx, frame);
            }
        }
    }

    /// Updates `BufferConstraints` on any active `ext-image-copy-capture` sessions targeting
    /// `output_id` after an output mode/transform change.
    pub fn refresh_output_capture_constraints(&mut self, output_id: OutputId) {
        let Some(output) = self.core.outputs.get(output_id).map(|rt| rt.output.clone()) else {
            return;
        };
        let Some(new_constraints) =
            self.compute_ext_capture_constraints(&CaptureSourceKind::Output(output.downgrade()))
        else {
            return;
        };

        for entry in &mut self.core.capture.ext_sessions {
            if let CaptureSourceKind::Output(ref weak_out) = entry.target
                && weak_out.upgrade().as_ref() == Some(&output)
                && entry.last_size != new_constraints.size
            {
                entry.session.update_constraints(new_constraints.clone());
                entry.last_size = new_constraints.size;
                entry.dirty = true;
                if let Some(parked) = entry.parked_frame.take() {
                    parked.fail(CaptureFailureReason::BufferConstraints);
                }
            }
        }
    }

    /// Stops all capture sessions and fails any parked `wlr-screencopy` frames targeting `output`
    /// when a monitor is unplugged (`01_ARCHITECTURE.md` §4.2).
    pub fn stop_capture_sessions_for_output(&mut self, output: &Output, output_id: OutputId) {
        self.core
            .protocols
            .wlr_screencopy_state
            .output_damage_dirty
            .swap_remove(&output_id);

        let mut kept_wlr = Vec::new();
        for pending in self
            .core
            .protocols
            .wlr_screencopy_state
            .pending_damage_frames
            .drain(..)
        {
            if pending.spec.output.upgrade().as_ref() == Some(output) {
                if pending.frame.is_alive() {
                    pending.frame.failed();
                }
            } else if pending.frame.is_alive() {
                kept_wlr.push(pending);
            }
        }
        self.core
            .protocols
            .wlr_screencopy_state
            .pending_damage_frames = kept_wlr;

        let mut kept_ext = Vec::new();
        for mut entry in self.core.capture.ext_sessions.drain(..) {
            let matches_output = matches!(
                &entry.target,
                CaptureSourceKind::Output(w) if w.upgrade().as_ref() == Some(output)
            );
            if matches_output {
                if let Some(parked) = entry.parked_frame.take() {
                    parked.fail(CaptureFailureReason::Stopped);
                }
                entry.session.stop();
            } else {
                kept_ext.push(entry);
            }
        }
        self.core.capture.ext_sessions = kept_ext;

        let mut kept_cursor = Vec::new();
        for mut entry in self.core.capture.ext_cursor_sessions.drain(..) {
            let matches_output = matches!(
                &entry.target,
                CaptureSourceKind::Output(w) if w.upgrade().as_ref() == Some(output)
            );
            if matches_output {
                if let Some(parked) = entry.parked_frame.take() {
                    parked.fail(CaptureFailureReason::Stopped);
                }
                entry.session.stop();
            } else {
                kept_cursor.push(entry);
            }
        }
        self.core.capture.ext_cursor_sessions = kept_cursor;
        self.core.protocols.image_copy_capture_state.cleanup();
    }

    /// Stops all `ext-image-copy-capture` sessions targeting `window_id` when the toplevel unmaps
    /// or is destroyed.
    pub fn stop_capture_sessions_for_window(&mut self, window_id: WindowId) {
        let mut kept_ext = Vec::new();
        for mut entry in self.core.capture.ext_sessions.drain(..) {
            let matches_win = matches!(
                &entry.target,
                CaptureSourceKind::Toplevel { window_id: wid, .. } if *wid == window_id
            );
            if matches_win {
                if let Some(parked) = entry.parked_frame.take() {
                    parked.fail(CaptureFailureReason::Stopped);
                }
                entry.session.stop();
            } else {
                kept_ext.push(entry);
            }
        }
        self.core.capture.ext_sessions = kept_ext;

        let mut kept_cursor = Vec::new();
        for mut entry in self.core.capture.ext_cursor_sessions.drain(..) {
            let matches_win = matches!(
                &entry.target,
                CaptureSourceKind::Toplevel { window_id: wid, .. } if *wid == window_id
            );
            if matches_win {
                if let Some(parked) = entry.parked_frame.take() {
                    parked.fail(CaptureFailureReason::Stopped);
                }
                entry.session.stop();
            } else {
                kept_cursor.push(entry);
            }
        }
        self.core.capture.ext_cursor_sessions = kept_cursor;
        self.core.protocols.image_copy_capture_state.cleanup();
    }
}

// ============================================================================
// Generic Renderer Pipeline (Winit `GlesRenderer` & Bare-Metal TTY `MultiRenderer`)
// ============================================================================

fn ensure_staging_gles_texture(
    gles: &mut GlesRenderer,
    cache: &mut Option<(ErasedContextId, Size<i32, BufferCoord>, GlesTexture)>,
    required_size: Size<i32, BufferCoord>,
) -> Result<GlesTexture, String> {
    let ctx_id = Renderer::context_id(gles).erased();
    if let Some((cached_ctx, cached_size, tex)) = cache
        && *cached_ctx == ctx_id
        && *cached_size == required_size
    {
        return Ok(tex.clone());
    }
    let tex = Offscreen::<GlesTexture>::create_buffer(gles, Fourcc::Abgr8888, required_size)
        .map_err(|e| format!("failed to create offscreen capture GlesTexture: {e}"))?;
    *cache = Some((ctx_id, required_size, tex.clone()));
    Ok(tex)
}

fn render_output_capture_generic<R>(
    renderer: &mut R,
    core: &mut CoreState,
    output_id: OutputId,
    buf_rect: Rectangle<i32, BufferCoord>,
    include_cursor: bool,
    dst_buffer: &WlBuffer,
) -> Result<Transform, String>
where
    R: GlesRenderBackend + Bind<GlesTexture> + Bind<Dmabuf> + ExportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let Some((mode_size, output_transform, frac_scale, dpms_on)) =
        core.outputs.get(output_id).and_then(|rt| {
            let mode = rt.output.current_mode()?;
            Some((
                mode.size,
                rt.output.current_transform(),
                rt.output.current_scale().fractional_scale(),
                rt.dpms_on,
            ))
        })
    else {
        return Err(String::from("output unavailable or missing active mode"));
    };

    let mut elements: Vec<SooprRenderElement<R>> = Vec::with_capacity(64);
    let cursor = if include_cursor {
        core.capture.cursors.resolve(
            &core.cursor_status,
            frac_scale,
            core.active_theme.is_dark,
            None,
        )
    } else {
        None
    };
    build_output_render_elements_for_capture(
        renderer,
        core,
        output_id,
        include_cursor,
        cursor.as_ref(),
        &mut elements,
    );

    let clear_color: [f32; 4] = if !dpms_on {
        [0.0, 0.0, 0.0, 1.0]
    } else if core.session_lock.is_locked() {
        FAIL_CLOSED_LOCK_BACKDROP
    } else {
        core.theme_anim.backdrop.value_at(core.clock.now())
    };

    let full_buf_size = Size::<i32, BufferCoord>::from((mode_size.w, mode_size.h));
    let is_full_output =
        buf_rect.loc.x == 0 && buf_rect.loc.y == 0 && buf_rect.size == full_buf_size;

    render_elements_into_client_buffer(
        renderer,
        &mut core.capture.staging_texture,
        &elements,
        mode_size,
        Scale::from(frac_scale),
        output_transform,
        clear_color,
        buf_rect,
        is_full_output,
        dst_buffer,
    )?;

    Ok(output_transform)
}

fn render_toplevel_capture_generic<R>(
    renderer: &mut R,
    core: &mut CoreState,
    window_id: WindowId,
    target_size: Size<i32, BufferCoord>,
    scale: f64,
    include_cursor: bool,
    dst_buffer: &WlBuffer,
) -> Result<(), String>
where
    R: GlesRenderBackend + Bind<GlesTexture> + Bind<Dmabuf> + ExportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let phys_size = Size::<i32, Physical>::from((target_size.w, target_size.h));
    let scale_vec = Scale::from(scale);
    let full_rect = Rectangle::from_size(target_size);

    // CRITICAL SECURITY CONTRACT: While `ext-session-lock-v1` is active, NEVER render a desktop
    // window's surface tree into a capture buffer; emit solid fail-closed blackout instead!
    if core.session_lock.is_locked() {
        let empty: [SooprRenderElement<R>; 0] = [];
        return render_elements_into_client_buffer(
            renderer,
            &mut core.capture.staging_texture,
            &empty,
            phys_size,
            scale_vec,
            Transform::Normal,
            FAIL_CLOSED_LOCK_BACKDROP,
            full_rect,
            true,
            dst_buffer,
        );
    }

    let Some((wl_surface, win_rect)) = core.windows.get(window_id).and_then(|win| {
        (win.is_mapped && win.toplevel.alive())
            .then(|| (win.toplevel.wl_surface().clone(), win.render_rect))
    }) else {
        return Err(String::from("toplevel unmapped or destroyed"));
    };

    let mut elements: Vec<SooprRenderElement<R>> = Vec::with_capacity(24);
    if include_cursor {
        let ptr = core.pointer.current_location();
        if win_rect.contains_point(ptr.x, ptr.y) {
            let local_ptr = Point::<f64, Logical>::from((ptr.x - win_rect.x, ptr.y - win_rect.y));
            match &core.cursor_status {
                CursorImageStatus::Surface(cursor_surf) if cursor_surf.alive() => {
                    let hotspot = compositor::with_states(cursor_surf, |states| {
                        states
                            .data_map
                            .get::<Mutex<CursorImageAttributes>>()
                            .and_then(|m| m.lock().ok())
                            .map(|attrs| attrs.hotspot)
                            .unwrap_or_default()
                    });
                    let cursor_phys: Point<i32, Physical> =
                        (local_ptr - hotspot.to_f64()).to_physical_precise_round(scale_vec);
                    let cursor_elems: Vec<SooprRenderElement<R>> =
                        render_elements_from_surface_tree(
                            renderer,
                            cursor_surf,
                            cursor_phys,
                            scale_vec,
                            1.0,
                            Kind::Cursor,
                        );
                    elements.extend(cursor_elems);
                }
                CursorImageStatus::Named(_) => {
                    let cursor_buf = core
                        .capture
                        .cursors
                        .resolve(&core.cursor_status, scale, core.active_theme.is_dark, None)
                        .ok_or("missing named cursor")?;
                    let cursor_phys: Point<i32, Physical> =
                        local_ptr.to_physical_precise_round(scale_vec);
                    if let Ok(mem_elem) = MemoryRenderBufferRenderElement::from_buffer(
                        renderer,
                        (cursor_phys - cursor_buf.hotspot).to_f64(),
                        &cursor_buf.buffer,
                        Some(1.0),
                        None,
                        None,
                        Kind::Cursor,
                    ) {
                        elements.push(SooprRenderElement::from(mem_elem));
                    }
                }
                _ => {}
            }
        }
    }

    let win_geo_off = window_geometry_offset(&wl_surface);
    let popups: Vec<_> = PopupManager::popups_for_surface(&wl_surface).collect();
    for (popup, popup_rel_loc) in popups.into_iter().rev() {
        if !popup.alive() {
            continue;
        }
        let pgeo = popup.geometry();
        let ploc = Point::<f64, Logical>::from((
            f64::from(popup_rel_loc.x - pgeo.loc.x),
            f64::from(popup_rel_loc.y - pgeo.loc.y),
        ));
        let pphys: Point<i32, Physical> = ploc.to_physical_precise_round(scale_vec);
        let pelems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
            renderer,
            popup.wl_surface(),
            pphys,
            scale_vec,
            1.0,
            Kind::Unspecified,
        );
        elements.extend(pelems);
    }

    let root_phys: Point<i32, Physical> =
        Point::<f64, Logical>::from((-f64::from(win_geo_off.x), -f64::from(win_geo_off.y)))
            .to_physical_precise_round(scale_vec);
    let win_elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
        renderer,
        &wl_surface,
        root_phys,
        scale_vec,
        1.0,
        Kind::Unspecified,
    );
    elements.extend(win_elems);

    render_elements_into_client_buffer(
        renderer,
        &mut core.capture.staging_texture,
        &elements,
        phys_size,
        scale_vec,
        Transform::Normal,
        [0.0, 0.0, 0.0, 0.0],
        full_rect,
        true,
        dst_buffer,
    )
}

fn render_cursor_capture_generic<R>(
    renderer: &mut R,
    core: &mut CoreState,
    target_size: Size<i32, BufferCoord>,
    dst_buffer: &WlBuffer,
) -> Result<(), String>
where
    R: GlesRenderBackend + Bind<GlesTexture> + Bind<Dmabuf> + ExportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let phys_size = Size::<i32, Physical>::from((target_size.w, target_size.h));
    let scale_vec = Scale::from(1.0);
    let mut elements: Vec<SooprRenderElement<R>> = Vec::with_capacity(4);

    match &core.cursor_status {
        CursorImageStatus::Surface(cursor_surf) if cursor_surf.alive() => {
            let cursor_elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
                renderer,
                cursor_surf,
                Point::from((0, 0)),
                scale_vec,
                1.0,
                Kind::Cursor,
            );
            elements.extend(cursor_elems);
        }
        CursorImageStatus::Named(_) => {
            let cursor_buf = core
                .capture
                .cursors
                .resolve(&core.cursor_status, 1.0, core.active_theme.is_dark, None)
                .ok_or("missing named cursor")?;
            if let Ok(mem_elem) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                Point::from((0.0, 0.0)),
                &cursor_buf.buffer,
                Some(1.0),
                None,
                None,
                Kind::Cursor,
            ) {
                elements.push(SooprRenderElement::from(mem_elem));
            }
        }
        CursorImageStatus::Hidden | CursorImageStatus::Surface(_) => {}
    }

    let full_rect = Rectangle::from_size(target_size);
    render_elements_into_client_buffer(
        renderer,
        &mut core.capture.staging_texture,
        &elements,
        phys_size,
        scale_vec,
        Transform::Normal,
        [0.0, 0.0, 0.0, 0.0],
        full_rect,
        true,
        dst_buffer,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Unified GPU render + SHM/DMA-BUF export path shared across output, region, toplevel, and cursor captures"
)]
fn render_elements_into_client_buffer<R>(
    renderer: &mut R,
    staging_cache: &mut Option<(ErasedContextId, Size<i32, BufferCoord>, GlesTexture)>,
    elements: &[SooprRenderElement<R>],
    scene_phys_size: Size<i32, Physical>,
    scene_scale: Scale<f64>,
    scene_transform: Transform,
    clear_color: [f32; 4],
    buf_rect: Rectangle<i32, BufferCoord>,
    is_full_scene: bool,
    dst_buffer: &WlBuffer,
) -> Result<(), String>
where
    R: GlesRenderBackend + Bind<GlesTexture> + Bind<Dmabuf> + ExportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let mut tracker = OutputDamageTracker::new(scene_phys_size, scene_scale, scene_transform);

    match buffer_type(dst_buffer) {
        Some(BufferType::Dma) => {
            let mut dmabuf = get_dmabuf(dst_buffer)
                .map_err(|e| format!("failed to extract client dmabuf: {e}"))?
                .clone();

            if is_full_scene {
                let mut fb = renderer
                    .bind(&mut dmabuf)
                    .map_err(|e| format!("failed to bind client dmabuf for capture: {e}"))?;
                let res = tracker
                    .render_output(renderer, &mut fb, 0, elements, clear_color)
                    .map_err(|e| format!("failed to render scene into client dmabuf: {e}"))?;
                let _ = res.sync.wait();
                Ok(())
            } else {
                // Sub-region capture into DMA-BUF (`capture_output_region` v3): render full scene
                // into reusable staging texture so live Dual Kawase blur has full FBO context,
                // then blit `buf_rect` into the client's smaller DMA-BUF!
                let full_buf_sz = Size::from((scene_phys_size.w, scene_phys_size.h));
                let mut staging_tex = ensure_staging_gles_texture(
                    renderer.as_gles_renderer(),
                    staging_cache,
                    full_buf_sz,
                )?;
                {
                    let mut staging_fb = renderer
                        .bind(&mut staging_tex)
                        .map_err(|e| format!("failed to bind staging texture: {e}"))?;
                    let res = tracker
                        .render_output(renderer, &mut staging_fb, 0, elements, clear_color)
                        .map_err(|e| format!("failed to render staging scene: {e}"))?;
                    let _ = res.sync.wait();
                }

                let dst_phys_sz = Size::<i32, Physical>::from((buf_rect.size.w, buf_rect.size.h));
                let dst_rect = Rectangle::from_size(dst_phys_sz);
                let mut dma_fb = renderer
                    .bind(&mut dmabuf)
                    .map_err(|e| format!("failed to bind region client dmabuf: {e}"))?;
                let mut frame = renderer
                    .render(&mut dma_fb, dst_phys_sz, Transform::Normal)
                    .map_err(|e| format!("failed to start dmabuf region blit frame: {e}"))?;
                frame
                    .clear(Color32F::from([0.0, 0.0, 0.0, 1.0]), &[dst_rect])
                    .map_err(|e| format!("failed to clear dmabuf region: {e}"))?;
                R::with_gles_frame(&mut frame, |gf| {
                    gf.render_texture_from_to(
                        &staging_tex,
                        buf_rect.to_f64(),
                        dst_rect,
                        &[dst_rect],
                        &[dst_rect],
                        Transform::Normal,
                        1.0,
                        None,
                        &[],
                    )
                })
                .map_err(|e| format!("failed to blit region to client dmabuf: {e}"))?;
                let sync = frame
                    .finish()
                    .map_err(|e| format!("failed to finish dmabuf region frame: {e}"))?;
                let _ = sync.wait();
                Ok(())
            }
        }
        Some(BufferType::Shm) => {
            let full_buf_sz = Size::from((scene_phys_size.w, scene_phys_size.h));
            let mut staging_tex = ensure_staging_gles_texture(
                renderer.as_gles_renderer(),
                staging_cache,
                full_buf_sz,
            )?;
            let mapping = {
                let mut staging_fb = renderer
                    .bind(&mut staging_tex)
                    .map_err(|e| format!("failed to bind staging capture texture: {e}"))?;
                let res = tracker
                    .render_output(renderer, &mut staging_fb, 0, elements, clear_color)
                    .map_err(|e| format!("failed to render scene into staging texture: {e}"))?;
                let _ = res.sync.wait();
                renderer
                    .copy_framebuffer(&staging_fb, buf_rect, Fourcc::Abgr8888)
                    .map_err(|e| format!("failed to read pixels from staging FBO: {e}"))?
            };

            let src_bytes = renderer
                .map_texture(&mapping)
                .map_err(|e| format!("failed to map downloaded PBO pixels: {e}"))?;

            with_buffer_contents_mut(dst_buffer, |pool_ptr, pool_len, buf_data| {
                // SAFETY: `pool_ptr` is valid across `0..pool_len` within this Smithay SIGBUS-guarded closure.
                unsafe {
                    copy_abgr8888_to_shm_raw(
                        src_bytes,
                        buf_rect.size.w,
                        buf_rect.size.h,
                        pool_ptr,
                        pool_len,
                        buf_data.offset,
                        buf_data.stride,
                        buf_data.format,
                    )
                }
            })
            .map_err(|e| format!("failed to access mutable client wl_shm buffer: {e}"))?
        }
        _ => Err(String::from(
            "unsupported client wl_buffer type for capture",
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        sync::Arc,
    };

    use smithay::{
        reexports::wayland_server::protocol::wl_shm,
        utils::{Logical, Physical, Rectangle, Size, Transform},
        wayland::security_context::SecurityContext,
    };

    use super::{compute_wlr_region_buffer_rect, copy_abgr8888_to_shm_raw};
    use crate::state::{ClientState, State};

    #[test]
    fn wlr_region_mapping_handles_normal_90_deg_portrait_and_winit_flipped180() {
        let mode_size = Size::<i32, Physical>::from((1920, 1080));

        // 1. Full output capture (`logical_region = None`) always equals raw `mode.size`.
        assert_eq!(
            compute_wlr_region_buffer_rect(mode_size, Transform::_90, 1.0, None),
            Some(Rectangle::from_size(Size::from((1920, 1080))))
        );

        // 2. 90-degree rotated portrait output (`logical_size = 1080x1920`, `mode_size = 1920x1080`):
        // Top-left `300x200` logical crop `(0, 0, 300, 200)` maps to `(0, 1080 - 300) = (0, 780)` of size `200x300` in raw buffer!
        let crop_90 = compute_wlr_region_buffer_rect(
            mode_size,
            Transform::_90,
            1.0,
            Some(Rectangle::<i32, Logical>::new(
                (0, 0).into(),
                (300, 200).into(),
            )),
        );
        assert_eq!(
            crop_90,
            Some(Rectangle::new((0, 780).into(), (200, 300).into()))
        );

        // Verify roundtrip back through `Transform::_90.transform_rect_in(..., &(1920, 1080))` recovers `(0, 0, 300, 200)`!
        if let Some(buf_r) = crop_90 {
            let as_phys = Rectangle::<i32, Physical>::new(
                (buf_r.loc.x, buf_r.loc.y).into(),
                (buf_r.size.w, buf_r.size.h).into(),
            );
            let upright = Transform::_90.transform_rect_in(as_phys, &mode_size);
            assert_eq!(upright, Rectangle::new((0, 0).into(), (300, 200).into()));
        }

        // 3. Winit `Transform::Flipped180` (`1280x720`): logical `(10, 20, 300, 200)` maps to `(10, 500, 300, 200)`.
        let winit_mode = Size::<i32, Physical>::from((1280, 720));
        let crop_winit = compute_wlr_region_buffer_rect(
            winit_mode,
            Transform::Flipped180,
            1.0,
            Some(Rectangle::<i32, Logical>::new(
                (10, 20).into(),
                (300, 200).into(),
            )),
        );
        assert_eq!(
            crop_winit,
            Some(Rectangle::new((10, 500).into(), (300, 200).into()))
        );

        // 4. Out-of-bounds or zero-sized region returns `None` safely (no panic).
        assert_eq!(
            compute_wlr_region_buffer_rect(
                mode_size,
                Transform::Normal,
                1.5,
                Some(Rectangle::<i32, Logical>::new(
                    (5000, 5000).into(),
                    (100, 100).into()
                ))
            ),
            None
        );
        assert_eq!(
            compute_wlr_region_buffer_rect(
                mode_size,
                Transform::Normal,
                1.0,
                Some(Rectangle::<i32, Logical>::new(
                    (0, 0).into(),
                    (0, 100).into()
                ))
            ),
            None
        );
    }

    #[test]
    fn shm_raw_copy_swizzles_rgba_to_argb_xrgb_and_honors_padded_stride() -> Result<(), String> {
        // 2x2 source in `Abgr8888` (`[R, G, B, A]` bytes):
        let src: [u8; 16] = [
            10, 20, 30, 40, 50, 60, 70, 80, // row 0
            90, 100, 110, 120, 130, 140, 150, 160, // row 1
        ];
        // Destination with 8-byte offset and 12-byte padded stride (`width * 4 = 8` + 4 pad bytes):
        let mut dst = vec![0xAA_u8; 8 + 12 + 8];

        // SAFETY: `dst` is uniquely owned here and valid across `0..dst.len()`.
        unsafe {
            copy_abgr8888_to_shm_raw(
                &src,
                2,
                2,
                dst.as_mut_ptr(),
                dst.len(),
                8,
                12,
                wl_shm::Format::Argb8888,
            )?;
        }

        // Row 0 at offset 8..16 (`[B, G, R, A]`):
        assert_eq!(dst.get(8..16), Some(&[30, 20, 10, 40, 70, 60, 50, 80][..]));
        // Padding at 16..20 untouched:
        assert_eq!(dst.get(16..20), Some(&[0xAA, 0xAA, 0xAA, 0xAA][..]));
        // Row 1 at offset 20..28 (`[B, G, R, A]`):
        assert_eq!(
            dst.get(20..28),
            Some(&[110, 100, 90, 120, 150, 140, 130, 160][..])
        );

        // `Xrgb8888` forces alpha byte to `0xFF`:
        // SAFETY: `dst` valid across `0..dst.len()`.
        unsafe {
            copy_abgr8888_to_shm_raw(
                &src,
                2,
                2,
                dst.as_mut_ptr(),
                dst.len(),
                8,
                12,
                wl_shm::Format::Xrgb8888,
            )?;
        }
        assert_eq!(
            dst.get(8..16),
            Some(&[30, 20, 10, 0xFF, 70, 60, 50, 0xFF][..])
        );

        // Out-of-bounds pool length must return `Err` cleanly without writing.
        // SAFETY: `dst` valid across `0..10`.
        let oob = unsafe {
            copy_abgr8888_to_shm_raw(
                &src,
                2,
                2,
                dst.as_mut_ptr(),
                10,
                8,
                12,
                wl_shm::Format::Abgr8888,
            )
        };
        assert!(oob.is_err());
        Ok(())
    }

    /// Parses `wl_registry.global(name, interface, version)` events from raw Wayland wire bytes.
    fn parse_registry_globals(buf: &[u8]) -> Vec<(String, u32)> {
        let mut globals = Vec::new();
        let mut pos = 0_usize;
        while pos + 8 <= buf.len() {
            let Some(obj_bytes) = buf.get(pos..pos + 4) else {
                break;
            };
            let Some(hdr_bytes) = buf.get(pos + 4..pos + 8) else {
                break;
            };
            let obj_id = u32::from_ne_bytes(obj_bytes.try_into().unwrap_or([0; 4]));
            let hdr = u32::from_ne_bytes(hdr_bytes.try_into().unwrap_or([0; 4]));
            let size = (hdr >> 16) as usize;
            let opcode = hdr & 0xFFFF;
            if size < 8 || pos + size > buf.len() {
                break;
            }
            // `wl_registry` (id = 2), event opcode 0 = `global(name: uint, interface: string, version: uint)`
            if obj_id == 2
                && opcode == 0
                && size >= 20
                && let Some(slen_bytes) = buf.get(pos + 12..pos + 16)
            {
                let slen = u32::from_ne_bytes(slen_bytes.try_into().unwrap_or([0; 4])) as usize;
                let padded = (slen + 3) & !3;
                let str_start = pos + 16;
                let str_end = str_start + slen.saturating_sub(1);
                let ver_off = str_start + padded;
                if str_end <= pos + size
                    && ver_off + 4 <= pos + size
                    && let (Some(s_bytes), Some(v_bytes)) =
                        (buf.get(str_start..str_end), buf.get(ver_off..ver_off + 4))
                {
                    let iface = String::from_utf8_lossy(s_bytes).into_owned();
                    let version = u32::from_ne_bytes(v_bytes.try_into().unwrap_or([0; 4]));
                    globals.push((iface, version));
                }
            }
            pos += size;
        }
        globals
    }

    #[test]
    fn m5b_privileged_globals_visible_to_trusted_and_blocked_from_sandboxed_clients()
    -> Result<(), String> {
        let (_evt_loop, mut display, mut state) = State::new_headless_for_test()?;
        let mut dh = display.handle();

        // Connect 1 trusted client and 1 sandboxed (`wp-security-context-v1`) client.
        let (trusted_srv, mut trusted_peer) = UnixStream::pair().map_err(|e| e.to_string())?;
        trusted_peer
            .set_nonblocking(true)
            .map_err(|e| e.to_string())?;
        let creator_client = dh
            .insert_client(trusted_srv, Arc::new(ClientState::default()))
            .map_err(|e| e.to_string())?;

        let (sandbox_srv, mut sandbox_peer) = UnixStream::pair().map_err(|e| e.to_string())?;
        sandbox_peer
            .set_nonblocking(true)
            .map_err(|e| e.to_string())?;
        let _sandbox_client = dh
            .insert_client(
                sandbox_srv,
                Arc::new(ClientState {
                    security_context: Some(SecurityContext {
                        sandbox_engine: Some(String::from("org.flatpak")),
                        app_id: Some(String::from("org.example.Untrusted")),
                        instance_id: Some(String::from("99")),
                        creator_client_id: creator_client.id(),
                    }),
                    ..ClientState::default()
                }),
            )
            .map_err(|e| e.to_string())?;

        // Send `wl_display.get_registry(new_id = 2)` (12 bytes) from both clients!
        let get_registry_pkt = [
            1_u32.to_ne_bytes(),
            ((12_u32 << 16) | 1_u32).to_ne_bytes(),
            2_u32.to_ne_bytes(),
        ]
        .concat();

        trusted_peer
            .write_all(&get_registry_pkt)
            .map_err(|e| e.to_string())?;
        sandbox_peer
            .write_all(&get_registry_pkt)
            .map_err(|e| e.to_string())?;

        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        let mut trusted_buf = vec![0_u8; 16_384];
        let tn = trusted_peer
            .read(&mut trusted_buf)
            .map_err(|e| e.to_string())?;
        let trusted_globals = parse_registry_globals(trusted_buf.get(..tn).unwrap_or(&[]));

        let mut sandbox_buf = vec![0_u8; 16_384];
        let sn = sandbox_peer
            .read(&mut sandbox_buf)
            .map_err(|e| e.to_string())?;
        let sandbox_globals = parse_registry_globals(sandbox_buf.get(..sn).unwrap_or(&[]));

        let has_global = |list: &[(String, u32)], name: &str, ver: u32| -> bool {
            list.iter().any(|(n, v)| n == name && *v == ver)
        };
        let has_any_ver =
            |list: &[(String, u32)], name: &str| -> bool { list.iter().any(|(n, _)| n == name) };

        // Trusted client sees all M5b globals at exact protocol versions:
        assert!(has_global(
            &trusted_globals,
            "ext_session_lock_manager_v1",
            1
        ));
        assert!(has_global(&trusted_globals, "ext_idle_notifier_v1", 2));
        assert!(has_global(
            &trusted_globals,
            "zwp_idle_inhibit_manager_v1",
            1
        ));
        assert!(has_global(
            &trusted_globals,
            "ext_output_image_capture_source_manager_v1",
            1
        ));
        assert!(has_global(
            &trusted_globals,
            "ext_foreign_toplevel_image_capture_source_manager_v1",
            1
        ));
        assert!(has_global(
            &trusted_globals,
            "ext_image_copy_capture_manager_v1",
            1
        ));
        assert!(has_global(
            &trusted_globals,
            "zwlr_screencopy_manager_v1",
            3
        ));

        // Sandboxed (`wp-security-context-v1`) client is 100% blocked from all 5 privileged lock & capture globals:
        assert!(!has_any_ver(
            &sandbox_globals,
            "ext_session_lock_manager_v1"
        ));
        assert!(!has_any_ver(
            &sandbox_globals,
            "ext_output_image_capture_source_manager_v1"
        ));
        assert!(!has_any_ver(
            &sandbox_globals,
            "ext_foreign_toplevel_image_capture_source_manager_v1"
        ));
        assert!(!has_any_ver(
            &sandbox_globals,
            "ext_image_copy_capture_manager_v1"
        ));
        assert!(!has_any_ver(&sandbox_globals, "zwlr_screencopy_manager_v1"));

        // While unprivileged idle-notify / idle-inhibit remain accessible to regular apps:
        assert!(has_global(&sandbox_globals, "ext_idle_notifier_v1", 2));
        assert!(has_global(
            &sandbox_globals,
            "zwp_idle_inhibit_manager_v1",
            1
        ));
        Ok(())
    }

    fn find_global_id_in_wire(buf: &[u8], target_iface: &str) -> Option<u32> {
        let mut pos = 0_usize;
        while pos + 8 <= buf.len() {
            let obj_id = u32::from_ne_bytes(buf.get(pos..pos + 4)?.try_into().ok()?);
            let hdr = u32::from_ne_bytes(buf.get(pos + 4..pos + 8)?.try_into().ok()?);
            let size = (hdr >> 16) as usize;
            let opcode = hdr & 0xFFFF;
            if size < 8 || pos + size > buf.len() {
                break;
            }
            if obj_id == 2 && opcode == 0 && size >= 20 {
                let global_name = u32::from_ne_bytes(buf.get(pos + 8..pos + 12)?.try_into().ok()?);
                let slen =
                    u32::from_ne_bytes(buf.get(pos + 12..pos + 16)?.try_into().ok()?) as usize;
                let str_start = pos + 16;
                let str_end = str_start + slen.saturating_sub(1);
                if str_end <= pos + size
                    && let Some(s_bytes) = buf.get(str_start..str_end)
                    && std::str::from_utf8(s_bytes).ok() == Some(target_iface)
                {
                    return Some(global_name);
                }
            }
            pos += size;
        }
        None
    }

    #[test]
    fn wlr_screencopy_v3_wire_advertises_rotated_region_dimensions_and_buffer_done()
    -> Result<(), String> {
        use smithay::{
            backend::renderer::{damage::OutputDamageTracker, element::solid::SolidColorBuffer},
            output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
        };
        use soopr_core::{
            animation::AnimTrack,
            geometry::{LogicalRect, OutputScale},
            layout::LayoutOp,
        };

        use crate::{
            backend::RedrawState, render::blur::OutputBlurState, render::init_output_scratch,
            state::OutputRuntime,
        };

        let (mut events, mut display, mut state) = State::new_headless_for_test()?;

        // Register a 90-degree rotated portrait output (`mode = 1920x1080`, `Transform::_90` -> logical `1080x1920`).
        let output = Output::new(
            String::from("DP-1"),
            PhysicalProperties {
                size: (600, 340).into(),
                subpixel: Subpixel::Unknown,
                make: String::from("Test"),
                model: String::from("Portrait90"),
                serial_number: String::from("90"),
            },
        );
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        let global = output.create_global::<State>(&state.core.display_handle);
        output.change_current_state(
            Some(mode),
            Some(Transform::_90),
            Some(Scale::Fractional(1.0)),
            Some((0, 0).into()),
        );
        let dt = OutputDamageTracker::from_output(&output);
        let (render_elements_scratch, windows_scratch) = init_output_scratch();
        let out_id = state.core.outputs.insert(OutputRuntime {
            output,
            global,
            damage_tracker: dt,
            redraw_state: RedrawState::Idle,
            dpms_on: true,
            lock_surface: None,
            lock_backdrop_buffer: SolidColorBuffer::default(),
            special_dim_buffer: SolidColorBuffer::default(),
            render_elements_scratch,
            windows_scratch,
            outgoing_windows_scratch: Vec::new(),
            blur_state: OutputBlurState::default(),
            workspace_anim: None,
            special_dim_anim: AnimTrack::settled(0.0),
            has_active_animations: false,
            xray_throttle_timer_armed: false,
        });
        state.core.layout.apply(LayoutOp::AddOutput {
            id: out_id,
            logical_rect: LogicalRect::new(0.0, 0.0, 1080.0, 1920.0),
            scale: OutputScale::new(1.0),
        });

        let mut dh = display.handle();
        let (srv, mut peer) = UnixStream::pair().map_err(|e| e.to_string())?;
        peer.set_nonblocking(true).map_err(|e| e.to_string())?;
        dh.insert_client(srv, Arc::new(ClientState::default()))
            .map_err(|e| e.to_string())?;

        let get_reg = [
            1_u32.to_ne_bytes(),
            ((12_u32 << 16) | 1_u32).to_ne_bytes(),
            2_u32.to_ne_bytes(),
        ]
        .concat();
        peer.write_all(&get_reg).map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        let mut reg_buf = vec![0_u8; 16_384];
        let rn = peer.read(&mut reg_buf).map_err(|e| e.to_string())?;
        let reg_slice = reg_buf.get(..rn).unwrap_or(&[]);
        let out_global = find_global_id_in_wire(reg_slice, "wl_output")
            .ok_or_else(|| String::from("wl_output global missing"))?;
        let sc_global = find_global_id_in_wire(reg_slice, "zwlr_screencopy_manager_v1")
            .ok_or_else(|| String::from("zwlr_screencopy_manager_v1 global missing"))?;

        // Bind `wl_output` (id = 3, v4) + `zwlr_screencopy_manager_v1` (id = 4, v3)
        // + call `capture_output_region(frame = 5, overlay_cursor = 0, output = 3, x = 0, y = 0, w = 300, h = 200)`.
        let mut req = Vec::with_capacity(128);
        req.extend_from_slice(&2_u32.to_ne_bytes());
        req.extend_from_slice(&(36_u32 << 16).to_ne_bytes());
        req.extend_from_slice(&out_global.to_ne_bytes());
        req.extend_from_slice(&10_u32.to_ne_bytes());
        req.extend_from_slice(b"wl_output\0\0\0");
        req.extend_from_slice(&4_u32.to_ne_bytes());
        req.extend_from_slice(&3_u32.to_ne_bytes());

        req.extend_from_slice(&2_u32.to_ne_bytes());
        req.extend_from_slice(&(52_u32 << 16).to_ne_bytes());
        req.extend_from_slice(&sc_global.to_ne_bytes());
        req.extend_from_slice(&27_u32.to_ne_bytes());
        req.extend_from_slice(b"zwlr_screencopy_manager_v1\0\0");
        req.extend_from_slice(&3_u32.to_ne_bytes());
        req.extend_from_slice(&4_u32.to_ne_bytes());

        req.extend_from_slice(&4_u32.to_ne_bytes());
        req.extend_from_slice(&((36_u32 << 16) | 1_u32).to_ne_bytes());
        req.extend_from_slice(&5_u32.to_ne_bytes());
        req.extend_from_slice(&0_i32.to_ne_bytes());
        req.extend_from_slice(&3_u32.to_ne_bytes());
        req.extend_from_slice(&0_i32.to_ne_bytes());
        req.extend_from_slice(&0_i32.to_ne_bytes());
        req.extend_from_slice(&300_i32.to_ne_bytes());
        req.extend_from_slice(&200_i32.to_ne_bytes());

        peer.write_all(&req).map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        display.flush_clients().map_err(|e| e.to_string())?;

        let mut resp = vec![0_u8; 4096];
        let n = peer.read(&mut resp).map_err(|e| e.to_string())?;
        let slice = resp.get(..n).unwrap_or(&[]);

        let mut saw_buffer = None;
        let mut saw_buffer_done = false;
        let mut pos = 0_usize;
        while pos + 8 <= slice.len() {
            let Some(obj_b) = slice.get(pos..pos + 4) else {
                break;
            };
            let Some(hdr_b) = slice.get(pos + 4..pos + 8) else {
                break;
            };
            let obj_id = u32::from_ne_bytes(obj_b.try_into().unwrap_or([0; 4]));
            let hdr = u32::from_ne_bytes(hdr_b.try_into().unwrap_or([0; 4]));
            let size = (hdr >> 16) as usize;
            let opcode = hdr & 0xFFFF;
            if size < 8 || pos + size > slice.len() {
                break;
            }
            if obj_id == 5
                && opcode == 0
                && size == 24
                && let (Some(fb), Some(wb), Some(hb), Some(sb)) = (
                    slice.get(pos + 8..pos + 12),
                    slice.get(pos + 12..pos + 16),
                    slice.get(pos + 16..pos + 20),
                    slice.get(pos + 20..pos + 24),
                )
            {
                let fmt = u32::from_ne_bytes(fb.try_into().unwrap_or([0; 4]));
                let w = u32::from_ne_bytes(wb.try_into().unwrap_or([0; 4]));
                let h = u32::from_ne_bytes(hb.try_into().unwrap_or([0; 4]));
                let s = u32::from_ne_bytes(sb.try_into().unwrap_or([0; 4]));
                saw_buffer = Some((fmt, w, h, s));
            } else if obj_id == 5 && opcode == 6 {
                saw_buffer_done = true;
            }
            pos += size;
        }

        // Logical `300x200` on 90-degree rotated output advertises swapped raw buffer `200x300` (stride 800)!
        assert_eq!(saw_buffer, Some((0, 200, 300, 800)));
        assert!(saw_buffer_done);

        // Park a second request against the unchanged output using real SHM.
        // Headless has no renderer, so expect terminal failed rather than ready.
        use rustix::{
            fs::{MemfdFlags, ftruncate, memfd_create},
            net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg},
        };
        use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd, time::Duration};
        let shm = find_global_id_in_wire(reg_slice, "wl_shm").ok_or("missing shm")?;
        let fd = memfd_create("capture", MemfdFlags::CLOEXEC).map_err(|e| e.to_string())?;
        ftruncate(&fd, 240000).map_err(|e| e.to_string())?;
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        let fds = [fd.as_fd()];
        assert!(ancillary.push(SendAncillaryMessage::ScmRights(&fds)));
        let mut msg = Vec::new();
        for word in [2u32, 32 << 16, shm, 7] {
            msg.extend(word.to_ne_bytes());
        }
        msg.extend(b"wl_shm  ");
        for word in [
            1u32,
            6,
            6,
            16 << 16,
            7,
            240000,
            7,
            32 << 16,
            8,
            0,
            200,
            300,
            800,
            0,
            5,
            (12 << 16) | 2,
            8,
        ] {
            msg.extend(word.to_ne_bytes());
        }
        state
            .core
            .protocols
            .wlr_screencopy_state
            .output_damage_dirty
            .insert(out_id, false);
        sendmsg(
            &peer,
            &[IoSlice::new(&msg)],
            &mut ancillary,
            SendFlags::empty(),
        )
        .map_err(|e| e.to_string())?;
        display
            .dispatch_clients(&mut state)
            .map_err(|e| e.to_string())?;
        assert!(state.core.protocols.wlr_screencopy_state.deadline_armed);
        events
            .dispatch(Duration::from_millis(120), &mut state)
            .map_err(|e| e.to_string())?;
        state.arm_copy_deadline();
        let manager = &state.core.protocols.wlr_screencopy_state;
        assert!(!manager.deadline_armed && manager.pending_damage_frames.is_empty());
        assert!(matches!(
            state.core.outputs.get(out_id).map(|o| &o.redraw_state),
            Some(RedrawState::Idle)
        ));
        display.flush_clients().map_err(|e| e.to_string())?;
        let n = peer.read(&mut resp).map_err(|e| e.to_string())?;
        let failed = [5u32.to_ne_bytes(), ((8u32 << 16) | 3).to_ne_bytes()].concat();
        assert!(
            resp.get(..n)
                .unwrap_or_default()
                .windows(8)
                .any(|msg| msg == failed)
        );
        Ok(())
    }
}
