pub mod blur;
pub mod border;
pub mod rounded;
pub mod shaders;
pub mod shadow;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use ahash::AHashMap;
use slotmap::{SecondaryMap, SparseSecondaryMap};
use smallvec::SmallVec;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ErasedContextId, Renderer, Texture,
            element::{
                Element, Id, Kind, RenderElementStates, default_primary_scanout_output_compare,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                solid::SolidColorRenderElement,
                surface::{
                    WaylandSurfaceRenderElement, WaylandSurfaceTexture,
                    render_elements_from_surface_tree,
                },
                texture::TextureRenderElement,
                utils::RescaleRenderElement,
            },
            gles::GlesRenderer,
            utils::CommitCounter,
        },
    },
    desktop::{
        LayerSurface as DesktopLayerSurface, PopupManager, layer_map_for_output,
        utils::{
            OutputPresentationFeedback, send_dmabuf_feedback_surface_tree,
            send_frames_surface_tree, surface_presentation_feedback_flags_from_states,
            surface_primary_scanout_output, take_presentation_feedback_surface_tree,
            update_surface_primary_scanout_output, with_surfaces_surface_tree,
        },
    },
    input::pointer::{CursorIcon, CursorImageAttributes, CursorImageStatus},
    reexports::{
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{Client, Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    },
    utils::{
        IsAlive, Logical, Monotonic, Physical, Point, Rectangle, Scale, Size, Time, Transform,
    },
    wayland::{
        commit_timing::{CommitTimerBarrierStateUserData, Timestamp},
        compositor::{self, CompositorHandler, SurfaceAttributes},
        dmabuf::DmabufFeedback,
        fifo::FifoBarrierCachedState,
        fractional_scale,
        shell::{
            wlr_layer::{KeyboardInteractivity, Layer as WlrLayer},
            xdg::SurfaceCachedState,
        },
    },
};
use soopr_config::{BlurConfig, ShadowConfig, truncate_match_subject};
use soopr_core::{
    animation::{ThemeAnimPalette, WindowAnimTrack},
    geometry::{LogicalRect, OutputScale, snap_border_width},
    id::{OutputId, WindowId, WorkspaceId},
    layout::{PositionedWindow, WindowPlacement},
    rules::{BlurMode, DynamicRuleOverrides, RuleEngine},
};

use crate::{
    protocols::{
        compositor::resolve_surface_blur_region,
        layer::{
            TrackedLayerSurface, render_element_from_fast_shm_layer,
            surface_has_standard_or_fast_buffer,
        },
        session::{FAIL_CLOSED_LOCK_BACKDROP, surface_has_committed_buffer},
    },
    render::{
        blur::{
            BlurMaskSurfaceInfo, CachedBlurElementIds, LiveBlurElement, PyramidGpuHandles,
            XrayBlurElement, XrayRebuildPolicy, clamp_blur_passes, compute_blur_expand_radius_phys,
            outset_rect_clamped,
        },
        border::{BorderElement, BorderParams},
        rounded::{
            ClippedInner, ClippedSurfaceElement, ClosingSnapshotElement, capture_surface_snapshot,
            compute_clipped_surface_uniforms,
        },
        shaders::{CompiledShaders, GlesRenderBackend},
        shadow::{ShadowElement, ShadowParams},
    },
    state::{ClosingWindowVisual, CoreState, OutputRuntime, State, WindowCore, WindowVisualState},
};

smithay::backend::renderer::element::render_elements! {
    pub SooprRenderElement<R> where R: GlesRenderBackend;
    Surface = WaylandSurfaceRenderElement<R>,
    RescaledSurface = RescaleRenderElement<WaylandSurfaceRenderElement<R>>,
    Clipped = ClippedSurfaceElement<R>,
    Closing = ClosingSnapshotElement,
    Border = BorderElement,
    Shadow = ShadowElement,
    XrayBlur = XrayBlurElement,
    LiveBlur = LiveBlurElement,
    Texture = TextureRenderElement<R::TextureId>,
    Memory = MemoryRenderBufferRenderElement<R>,
    Solid = SolidColorRenderElement,
}

impl<R: Renderer> std::fmt::Debug for SooprRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Surface(el) => f.debug_tuple("Surface").field(el).finish(),
            Self::RescaledSurface(el) => f.debug_tuple("RescaledSurface").field(el).finish(),
            Self::Clipped(el) => f.debug_tuple("Clipped").field(el).finish(),
            Self::Closing(el) => f.debug_tuple("Closing").field(el).finish(),
            Self::Border(el) => f.debug_tuple("Border").field(el).finish(),
            Self::Shadow(el) => f.debug_tuple("Shadow").field(el).finish(),
            Self::XrayBlur(el) => f.debug_tuple("XrayBlur").field(el).finish(),
            Self::LiveBlur(el) => f.debug_tuple("LiveBlur").field(el).finish(),
            Self::Texture(el) => f.debug_tuple("Texture").field(el).finish(),
            Self::Memory(el) => f.debug_tuple("Memory").field(el).finish(),
            Self::Solid(el) => f.debug_tuple("Solid").field(el).finish(),
            Self::_GenericCatcher(el) => f.debug_tuple("_GenericCatcher").field(el).finish(),
        }
    }
}

/// Per-output `linux-dmabuf` feedback pair separating general GLES sampling from primary-plane scanout.
#[derive(Debug, Clone)]
pub struct SurfaceDmabufFeedback {
    pub render_feedback: DmabufFeedback,
    pub scanout_feedback: DmabufFeedback,
}

/// Summary of fullscreen direct-scanout & VRR eligibility observed while building an output scene.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectScanoutSceneState {
    pub fullscreen_window: Option<WindowId>,
    pub fullscreen_is_focused: bool,
    pub rule_vrr_override: Option<bool>,
    pub scanout_eligible: bool,
}

/// Signals expired `wp-commit-timing-v1` barriers on all surfaces mapped on `output_id` ahead of
/// repaint, strictly dropping `LayerMap` and `SurfaceData` guards before calling `blocker_cleared`
/// (`Architectural Invariant #3`).
pub fn pre_repaint_output(state: &mut State, output_id: OutputId, frame_target: Time<Monotonic>) {
    let deadline = Timestamp::from(frame_target);
    let Some(output_handle) = state
        .core
        .outputs
        .get(output_id)
        .map(|rt| rt.output.clone())
    else {
        return;
    };

    let mut root_surfaces: SmallVec<[WlSurface; 32]> = SmallVec::new();

    if let CursorImageStatus::Surface(ref s) = state.core.cursor_status
        && s.alive()
    {
        root_surfaces.push(s.clone());
    }
    if let Some(ref icon) = state.core.dnd_icon
        && icon.alive()
    {
        root_surfaces.push(icon.clone());
    }

    if let Some(lock_surf) = state
        .core
        .outputs
        .get(output_id)
        .and_then(|rt| rt.lock_surface.as_ref())
        && lock_surf.alive()
    {
        let ls = lock_surf.wl_surface();
        root_surfaces.push(ls.clone());
        for (popup, _) in PopupManager::popups_for_surface(ls) {
            if popup.alive() {
                root_surfaces.push(popup.wl_surface().clone());
            }
        }
    }

    {
        let map = layer_map_for_output(&output_handle);
        for layer in map.layers() {
            if layer.alive() {
                root_surfaces.push(layer.wl_surface().clone());
                for (popup, _) in PopupManager::popups_for_surface(layer.wl_surface()) {
                    if popup.alive() {
                        root_surfaces.push(popup.wl_surface().clone());
                    }
                }
            }
        }
        drop(map);
    }

    for (_, win) in &state.core.windows {
        if win.is_mapped && win.toplevel.alive() {
            let ws_surf = win.toplevel.wl_surface();
            root_surfaces.push(ws_surf.clone());
            for (popup, _) in PopupManager::popups_for_surface(ws_surf) {
                if popup.alive() {
                    root_surfaces.push(popup.wl_surface().clone());
                }
            }
        }
    }

    let mut unblocked_clients: SmallVec<[Client; 16]> = SmallVec::new();
    for root in &root_surfaces {
        with_surfaces_surface_tree(root, |surf, states| {
            let signaled = states
                .data_map
                .get::<CommitTimerBarrierStateUserData>()
                .and_then(|m| m.lock().ok())
                .is_some_and(|mut timer_state| timer_state.signal_until(deadline));
            if signaled && let Some(client) = surf.client() {
                push_unique_client(&mut unblocked_clients, client);
            }
        });
    }

    flush_unblocked_clients(state, unblocked_clients);
}

/// Notifies `CompositorClientState::blocker_cleared` for all clients whose `wp-commit-timing-v1` or
/// `wp-fifo-v1` barriers were released, after all surface/layer locks have been dropped.
pub fn flush_unblocked_clients(state: &mut State, clients: SmallVec<[Client; 16]>) {
    if clients.is_empty() {
        return;
    }
    let dh = state.core.display_handle.clone();
    for client in clients {
        state
            .client_compositor_state(&client)
            .blocker_cleared(state, &dh);
    }
}

fn push_unique_client(list: &mut SmallVec<[Client; 16]>, client: Client) {
    if !list.iter().any(|c| c.id() == client.id()) {
        list.push(client);
    }
}

/// Rebuilds the front-to-back render element list for `output_id` in-place using pre-allocated
/// scratch vectors (`Architectural Invariant #6: Zero Heap Allocation in Render Hot-Path`),
/// expanding live blur damage rects prior to `OutputDamageTracker::render_output` (`Smithay#1363`).
pub fn build_output_render_elements(
    renderer: &mut GlesRenderer,
    core: &mut CoreState,
    output_id: OutputId,
) -> DirectScanoutSceneState {
    // Temporarily move the pre-allocated scratch Vec out of `OutputRuntime` so the generic builder
    // can populate it in-place without reallocating.
    let Some(rt) = core.outputs.get_mut(output_id) else {
        return DirectScanoutSceneState::default();
    };
    let mut scratch = std::mem::take(&mut rt.render_elements_scratch);
    scratch.clear();

    let mut sink = VecElementSink(&mut scratch);
    let scene_state = build_output_render_elements_generic(
        renderer, core, output_id, true, false, None, &mut sink,
    );

    if let Some(out_rt) = core.outputs.get_mut(output_id) {
        out_rt.render_elements_scratch = scratch;
    }
    scene_state
}

/// Builds the front-to-back render element list for a bare-metal KMS/TTY output using a stack-backed
/// `SmallVec` (`Architectural Invariant #6`) and an optional hardware cursor `MemoryRenderBuffer`,
/// expanding live blur damage rects prior to `OutputDamageTracker::render_output` (`Smithay#1363`).
pub fn build_tty_output_render_elements<R>(
    renderer: &mut R,
    core: &mut CoreState,
    output_id: OutputId,
    named_cursor_buffer: Option<&CursorBuffer>,
    out: &mut SmallVec<[SooprRenderElement<R>; 64]>,
) -> DirectScanoutSceneState
where
    R: GlesRenderBackend,
    R::TextureId: Texture + Clone + Send + 'static,
{
    out.clear();
    let mut sink = SmallVecElementSink(out);
    build_output_render_elements_generic(
        renderer,
        core,
        output_id,
        true,
        false,
        named_cursor_buffer,
        &mut sink,
    )
}

/// Builds the front-to-back render element list for an offscreen/DMA-BUF screen capture pass
/// (`wlr-screencopy-v1` / `ext-image-copy-capture-v1`), honoring `include_cursor` and fail-closed
/// `ext-session-lock-v1` isolation without mutating the hardware output's incremental blur damage tracker.
pub fn build_output_render_elements_for_capture<R>(
    renderer: &mut R,
    core: &mut CoreState,
    output_id: OutputId,
    include_cursor: bool,
    named_cursor_buffer: Option<&CursorBuffer>,
    out: &mut Vec<SooprRenderElement<R>>,
) where
    R: GlesRenderBackend,
    R::TextureId: Texture + Clone + Send + 'static,
{
    out.clear();
    let mut sink = VecElementSink(out);
    let _ = build_output_render_elements_generic(
        renderer,
        core,
        output_id,
        include_cursor,
        true,
        named_cursor_buffer,
        &mut sink,
    );
}

trait ElementSink<E> {
    fn len(&self) -> usize;
    fn push(&mut self, elem: E);
    fn extend(&mut self, iter: impl IntoIterator<Item = E>);
}

struct VecElementSink<'a, E>(&'a mut Vec<E>);

impl<E> ElementSink<E> for VecElementSink<'_, E> {
    #[inline]
    fn len(&self) -> usize {
        self.0.len()
    }
    #[inline]
    fn push(&mut self, elem: E) {
        self.0.push(elem);
    }
    #[inline]
    fn extend(&mut self, iter: impl IntoIterator<Item = E>) {
        self.0.extend(iter);
    }
}

struct SmallVecElementSink<'a, E>(&'a mut SmallVec<[E; 64]>);

impl<E> ElementSink<E> for SmallVecElementSink<'_, E> {
    #[inline]
    fn len(&self) -> usize {
        self.0.len()
    }
    #[inline]
    fn push(&mut self, elem: E) {
        self.0.push(elem);
    }
    #[inline]
    fn extend(&mut self, iter: impl IntoIterator<Item = E>) {
        self.0.extend(iter);
    }
}

struct SceneRenderCtx {
    ctx_id: ErasedContextId,
    now: Duration,
    scale: Scale<f64>,
    frac_scale: f64,
    output_loc: Point<f64, Logical>,
    output_phys_geo: Rectangle<i32, Physical>,
    snapped_border: f64,
    border_angle_deg: f64,
    default_corner_radius: f64,
    shadow_cfg: ShadowConfig,
    blur_cfg: BlurConfig,
    blur_passes: u8,
    blur_fbo_depth: u8,
    xray_policy: XrayRebuildPolicy,
    xray_available: bool,
    xray_commit: CommitCounter,
    sampled_theme: ThemeAnimPalette,
    theme_anim_running: bool,
    shaders: Option<CompiledShaders>,
    pyramid: Option<Arc<PyramidGpuHandles>>,
}

impl SceneRenderCtx {
    // Report every sampled pixel to Smithay, including the filter footprint.
    fn capture_bounds(&self, rect: Rectangle<i32, Physical>) -> Rectangle<i32, Physical> {
        let radius = compute_blur_expand_radius_phys(
            self.blur_cfg.offset,
            self.blur_fbo_depth,
            self.frac_scale,
        );
        outset_rect_clamped(rect, radius, self.output_phys_geo)
    }
}

fn build_output_render_elements_generic<R>(
    renderer: &mut R,
    core: &mut CoreState,
    output_id: OutputId,
    include_cursor: bool,
    for_capture: bool,
    named_cursor_buffer: Option<&CursorBuffer>,
    sink: &mut impl ElementSink<SooprRenderElement<R>>,
) -> DirectScanoutSceneState
where
    R: GlesRenderBackend,
    R::TextureId: Texture + Clone + Send + 'static,
{
    if let CursorImageStatus::Surface(ref surf) = core.cursor_status
        && !surf.alive()
    {
        core.cursor_status = CursorImageStatus::default_named();
    }
    if let Some(ref icon) = core.dnd_icon
        && !icon.alive()
    {
        core.dnd_icon = None;
    }

    core.clock.sync_live();
    let now = core.clock.now();
    let mut any_anim_active = !core.theme_anim.is_complete_at(now);
    let sampled_theme = core.theme_anim.tick(now);
    let theme_anim_running = any_anim_active;

    let shaders = core
        .shaders
        .get_or_compile(renderer.as_gles_renderer())
        .ok()
        .cloned();
    let ctx_id = renderer.gles_context_id();

    let is_special_open = core.layout.is_special_active_on_output(output_id);
    let active_regular_ws = core
        .layout
        .monitors
        .get(&output_id)
        .map(|m| m.active_workspace);
    let active_special_ws = is_special_open
        .then_some(core.layout.active_special_workspace)
        .flatten();

    let Some(output_handle) = core.outputs.get(output_id).map(|rt| rt.output.clone()) else {
        return DirectScanoutSceneState::default();
    };

    // Snapshot mapped `(DesktopLayerSurface, local_origin)` pairs per layer and immediately drop
    // `LayerMap` guard (`Architectural Invariant #3`).
    let (overlay_layers, top_layers, bottom_layers, background_layers) = {
        let map = layer_map_for_output(&output_handle);
        let collect_level = |lvl: WlrLayer| -> Vec<(DesktopLayerSurface, Point<i32, Logical>)> {
            map.layers_on(lvl)
                .rev()
                .map(|l| {
                    let loc = map
                        .layer_geometry(l)
                        .map(|g| g.loc - l.geometry().loc)
                        .unwrap_or_default();
                    (l.clone(), loc)
                })
                .collect()
        };
        let ov = collect_level(WlrLayer::Overlay);
        let tp = collect_level(WlrLayer::Top);
        let bt = collect_level(WlrLayer::Bottom);
        let bg = collect_level(WlrLayer::Background);
        drop(map);
        (ov, tp, bt, bg)
    };

    let mode_size = output_handle
        .current_mode()
        .map_or_else(|| Size::from((1920, 1080)), |m| m.size);
    let output_transform = output_handle.current_transform();
    let output_phys_size = output_transform.transform_size(mode_size);
    let output_phys_geo = Rectangle::from_size(output_phys_size);
    let frac_scale = output_handle.current_scale().fractional_scale();
    let scale = Scale::from(frac_scale);
    let output_scale = OutputScale::new(frac_scale);
    let output_loc = output_handle.current_location().to_f64();

    let blur_cfg = core.config.decoration.blur.clone();
    let (blur_passes, blur_fbo_depth) =
        clamp_blur_passes(u32::from(blur_cfg.passes), mode_size.w, mode_size.h);

    let _ = core.session_lock.refresh_liveness(&core.loop_handle);
    let session_is_locked = core.session_lock.is_locked();

    let pointer_loc = core.pointer.current_location();
    let pointer_on_this_output = core.layout.monitors.get(&output_id).is_some_and(|mon| {
        pointer_loc.x >= mon.logical_rect.x
            && pointer_loc.x < mon.logical_rect.x + mon.logical_rect.width
            && pointer_loc.y >= mon.logical_rect.y
            && pointer_loc.y < mon.logical_rect.y + mon.logical_rect.height
    });

    let Some(out_rt) = core.outputs.get_mut(output_id) else {
        return DirectScanoutSceneState::default();
    };

    if !out_rt.dpms_on {
        if !for_capture {
            out_rt.has_active_animations = false;
        }
        return DirectScanoutSceneState::default();
    }

    // 1. Frontmost: Hardware cursor element (`Kind::Cursor` -> KMS hardware cursor plane).
    if include_cursor {
        match &core.cursor_status {
            CursorImageStatus::Surface(cursor_surf) => {
                let hotspot = compositor::with_states(cursor_surf, |states| {
                    states
                        .data_map
                        .get::<Mutex<CursorImageAttributes>>()
                        .and_then(|m| m.lock().ok())
                        .map(|attrs| attrs.hotspot)
                        .unwrap_or_default()
                });
                let cursor_phys: Point<i32, Physical> =
                    (pointer_loc - hotspot.to_f64() - output_loc).to_physical_precise_round(scale);
                let cursor_elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
                    renderer,
                    cursor_surf,
                    cursor_phys,
                    scale,
                    1.0,
                    Kind::Cursor,
                );
                sink.extend(cursor_elems);
            }
            CursorImageStatus::Named(_) if pointer_on_this_output => {
                if let Some(cursor_buf) = named_cursor_buffer {
                    let cursor_phys: Point<i32, Physical> =
                        (pointer_loc - output_loc).to_physical_precise_round(scale);
                    if let Ok(mem_elem) = MemoryRenderBufferRenderElement::from_buffer(
                        renderer,
                        (cursor_phys - cursor_buf.hotspot).to_f64(),
                        &cursor_buf.buffer,
                        Some(1.0),
                        None,
                        None,
                        Kind::Cursor,
                    ) {
                        sink.push(SooprRenderElement::from(mem_elem));
                    }
                }
            }
            CursorImageStatus::Named(_) | CursorImageStatus::Hidden => {}
        }
    }

    // M5b Fail-Closed `ext-session-lock-v1` Isolation:
    // While locked (including `PendingConfirmation` and `Defunct` after a lockscreen crash), render
    // ONLY the active `LockSurface` (if alive and mapped) over a full-output opaque blackout buffer.
    // Zero normal windows, popups, non-lock layer-shell surfaces, closing snapshots, or scanout!
    if session_is_locked {
        if let Some(ref ls) = out_rt.lock_surface
            && (!ls.alive() || !core.session_lock.matches_lock(ls.ext_session_lock()))
        {
            out_rt.lock_surface = None;
        }

        if let Some(ref lock_surf) = out_rt.lock_surface
            && surface_has_committed_buffer(lock_surf.wl_surface())
        {
            let popups: Vec<_> = PopupManager::popups_for_surface(lock_surf.wl_surface()).collect();
            for (popup, popup_rel_loc) in popups.into_iter().rev() {
                if !popup.alive() {
                    continue;
                }
                let pgeo = popup.geometry();
                let ploc = Point::<f64, Logical>::from((
                    f64::from(popup_rel_loc.x - pgeo.loc.x),
                    f64::from(popup_rel_loc.y - pgeo.loc.y),
                ));
                let pphys: Point<i32, Physical> = ploc.to_physical_precise_round(scale);
                let pelems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
                    renderer,
                    popup.wl_surface(),
                    pphys,
                    scale,
                    1.0,
                    Kind::Unspecified,
                );
                sink.extend(pelems);
            }

            let lock_elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
                renderer,
                lock_surf.wl_surface(),
                Point::from((0, 0)),
                scale,
                1.0,
                Kind::Unspecified,
            );
            sink.extend(lock_elems);
        }

        let log_sz: Size<i32, Logical> = output_phys_size
            .to_f64()
            .to_logical(frac_scale)
            .to_i32_ceil();
        let bg_w = log_sz.w.max(1);
        let bg_h = log_sz.h.max(1);
        out_rt
            .lock_backdrop_buffer
            .update(Size::from((bg_w, bg_h)), FAIL_CLOSED_LOCK_BACKDROP);
        let backdrop_elem = SolidColorRenderElement::from_buffer(
            &out_rt.lock_backdrop_buffer,
            Point::<i32, Physical>::from((0, 0)),
            scale,
            1.0,
            Kind::Unspecified,
        );
        sink.push(SooprRenderElement::from(backdrop_elem));

        if !for_capture {
            out_rt.has_active_animations = false;
        }
        return DirectScanoutSceneState::default();
    }

    // Tick per-output workspace slide and scratchpad dim tracks.
    let slide_info = if let Some(mut anim) = out_rt.workspace_anim.take() {
        if anim.is_complete_at(now) {
            None
        } else {
            let sampled = anim.tick(now);
            let outgoing_ws = anim.outgoing_workspace;
            out_rt.workspace_anim = Some(anim);
            any_anim_active = true;
            Some((outgoing_ws, sampled))
        }
    } else {
        None
    };

    let current_dim_alpha = out_rt.special_dim_anim.tick(now).clamp(0.0, 0.95);
    if !out_rt.special_dim_anim.is_complete_at(now) {
        any_anim_active = true;
    }

    core.layout
        .visible_windows_for_output_into(output_id, &mut out_rt.windows_scratch);
    if let Some((outgoing_ws, _)) = slide_info {
        core.layout.regular_workspace_windows_for_output_into(
            output_id,
            outgoing_ws,
            &mut out_rt.outgoing_windows_scratch,
        );
    } else {
        out_rt.outgoing_windows_scratch.clear();
    }

    let has_fullscreen = out_rt.windows_scratch.iter().any(|w| {
        !w.is_in_special_workspace && matches!(w.placement, WindowPlacement::Fullscreen { .. })
    });

    // Rebuild cached Xray wallpaper blur only when background changed or invalid (0 FBOs/frame otherwise).
    let (xray_policy, pyramid) = if blur_cfg.enabled {
        let mut policy = XrayRebuildPolicy::Disable;
        if let Some(ref sh) = shaders {
            policy = out_rt.blur_state.maybe_rebuild_xray(
                renderer,
                &sh.kawase_raw,
                &background_layers,
                sampled_theme.backdrop,
                &blur_cfg,
                mode_size,
                output_transform,
                scale,
                now,
            );
        }
        let pyr = out_rt
            .blur_state
            .ensure_pyramid(renderer.as_gles_renderer(), mode_size)
            .ok();
        (policy, pyr)
    } else {
        (XrayRebuildPolicy::Disable, None)
    };
    let xray_available = out_rt.blur_state.xray_has_valid_cache && pyramid.is_some();
    let xray_commit = out_rt.blur_state.xray_commit;

    let ctx = SceneRenderCtx {
        ctx_id,
        now,
        scale,
        frac_scale,
        output_loc,
        output_phys_geo,
        snapped_border: snap_border_width(core.layout.params.border_width, output_scale),
        border_angle_deg: core.config.effective_border_angle_deg(),
        default_corner_radius: core.config.decoration.corner_radius.max(0.0),
        shadow_cfg: core.config.decoration.shadow,
        blur_cfg,
        blur_passes,
        blur_fbo_depth,
        xray_policy,
        xray_available,
        xray_commit,
        sampled_theme,
        theme_anim_running,
        shaders,
        pyramid,
    };

    // 2. Drag-and-drop icon surface (when active — occludes fullscreen direct scanout).
    let mut non_cursor_occluder_above = false;
    if let Some(ref dnd_surf) = core.dnd_icon {
        let dnd_phys: Point<i32, Physical> =
            (pointer_loc - output_loc).to_physical_precise_round(scale);
        let dnd_elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
            renderer,
            dnd_surf,
            dnd_phys,
            scale,
            1.0,
            Kind::Unspecified,
        );
        if !dnd_elems.is_empty() {
            non_cursor_occluder_above = true;
        }
        sink.extend(dnd_elems);
    }

    // 3. `Layer::Overlay` surfaces & popups (always above fullscreen, e.g., Fuzzel/OSD).
    let count_before_top_layers = sink.len();
    push_layer_list_elements(
        renderer,
        &overlay_layers,
        &core.rules,
        &mut core.tracked_layers,
        &mut core.popup_blur_ids,
        &ctx,
        false,
        false,
        sink,
    );

    // 4. `Layer::Top` surfaces & popups (Waybar hides behind fullscreen windows per `02_WM_SPEC.md` §2.4,
    // while `Exclusive` launchers on `Layer::Top` remain visible above fullscreen).
    push_layer_list_elements(
        renderer,
        &top_layers,
        &core.rules,
        &mut core.tracked_layers,
        &mut core.popup_blur_ids,
        &ctx,
        has_fullscreen,
        false,
        sink,
    );
    if sink.len() > count_before_top_layers {
        non_cursor_occluder_above = true;
    }

    // 5. Special / Scratchpad overlay workspace (when open or fading out) + `dim_special` backdrop!
    if is_special_open || current_dim_alpha > 0.001 {
        non_cursor_occluder_above = true;
    }
    if is_special_open {
        push_group_popups(
            renderer,
            &core.windows,
            &mut core.popup_blur_ids,
            &out_rt.windows_scratch,
            true,
            (0.0, 0.0),
            1.0,
            &ctx,
            sink,
        );
        let _ = push_group_windows(
            renderer,
            &mut core.windows,
            &mut core.anim_tracks,
            &mut core.window_visuals,
            &core.rule_overrides,
            &core.blur_regions,
            &out_rt.windows_scratch,
            true,
            true,
            (0.0, 0.0),
            1.0,
            false,
            &mut any_anim_active,
            &ctx,
            sink,
        );
        if let Some(spec_ws) = active_special_ws {
            push_closing_windows_for_workspace(
                &mut core.closing_windows,
                spec_ws,
                (0.0, 0.0),
                1.0,
                &mut any_anim_active,
                &ctx,
                sink,
            );
        }
    }
    if current_dim_alpha > 0.001
        && let Some(mon) = core.layout.monitors.get(&output_id)
    {
        let dim_w = (mon.logical_rect.width.round() as i32).max(1);
        let dim_h = (mon.logical_rect.height.round() as i32).max(1);
        out_rt.special_dim_buffer.update(
            Size::from((dim_w, dim_h)),
            [0.0, 0.0, 0.0, current_dim_alpha],
        );
        let dim_elem = SolidColorRenderElement::from_buffer(
            &out_rt.special_dim_buffer,
            Point::<i32, Physical>::from((0, 0)),
            scale,
            1.0,
            Kind::Unspecified,
        );
        sink.push(SooprRenderElement::from(dim_elem));
    }

    // 6. Regular workspace popups, live windows, closing windows, & sliding outgoing workspace.
    let (in_offset, in_alpha) = match slide_info {
        Some((_, s)) => ((s.incoming_dx, s.incoming_dy), s.incoming_alpha),
        None => ((0.0, 0.0), 1.0),
    };

    let count_before_reg_popups = sink.len();
    push_group_popups(
        renderer,
        &core.windows,
        &mut core.popup_blur_ids,
        &out_rt.windows_scratch,
        false,
        in_offset,
        in_alpha,
        &ctx,
        sink,
    );
    if sink.len() > count_before_reg_popups {
        non_cursor_occluder_above = true;
    }

    let mut scanout_state = push_group_windows(
        renderer,
        &mut core.windows,
        &mut core.anim_tracks,
        &mut core.window_visuals,
        &core.rule_overrides,
        &core.blur_regions,
        &out_rt.windows_scratch,
        false,
        non_cursor_occluder_above || slide_info.is_some(),
        in_offset,
        in_alpha,
        false,
        &mut any_anim_active,
        &ctx,
        sink,
    );

    if let Some(reg_ws) = active_regular_ws {
        push_closing_windows_for_workspace(
            &mut core.closing_windows,
            reg_ws,
            in_offset,
            in_alpha,
            &mut any_anim_active,
            &ctx,
            sink,
        );
    }

    if let Some((outgoing_ws, s)) = slide_info {
        let out_offset = (s.outgoing_dx, s.outgoing_dy);
        let _ = push_group_windows(
            renderer,
            &mut core.windows,
            &mut core.anim_tracks,
            &mut core.window_visuals,
            &core.rule_overrides,
            &core.blur_regions,
            &out_rt.outgoing_windows_scratch,
            false,
            true,
            out_offset,
            s.outgoing_alpha,
            true,
            &mut any_anim_active,
            &ctx,
            sink,
        );
        push_closing_windows_for_workspace(
            &mut core.closing_windows,
            outgoing_ws,
            out_offset,
            s.outgoing_alpha,
            &mut any_anim_active,
            &ctx,
            sink,
        );
    }

    // Prune completed closing window animations once their final frame passes.
    core.closing_windows
        .retain(|c| !c.track.is_complete_at(now));
    if !core.closing_windows.is_empty() {
        any_anim_active = true;
    }

    if any_anim_active {
        scanout_state.scanout_eligible = false;
    }

    // 7. `Layer::Bottom` & `Layer::Background` (skipped when occluded by settled Fullscreen scanout).
    if !(has_fullscreen && scanout_state.scanout_eligible) {
        push_layer_list_elements(
            renderer,
            &bottom_layers,
            &core.rules,
            &mut core.tracked_layers,
            &mut core.popup_blur_ids,
            &ctx,
            false,
            false,
            sink,
        );
        push_layer_list_elements(
            renderer,
            &background_layers,
            &core.rules,
            &mut core.tracked_layers,
            &mut core.popup_blur_ids,
            &ctx,
            false,
            true,
            sink,
        );
    }

    if !for_capture && let Some(rt) = core.outputs.get_mut(output_id) {
        rt.has_active_animations = any_anim_active;
    }

    scanout_state
}

#[expect(
    clippy::too_many_arguments,
    reason = "Internal render helper operating across disjoint layer/rule/blur tables"
)]
fn push_layer_list_elements<R>(
    renderer: &mut R,
    layers: &[(DesktopLayerSurface, Point<i32, Logical>)],
    rules: &RuleEngine,
    tracked_layers: &mut AHashMap<ObjectId, TrackedLayerSurface>,
    popup_blur_ids: &mut AHashMap<ObjectId, CachedBlurElementIds>,
    ctx: &SceneRenderCtx,
    only_exclusive: bool,
    is_background_layer: bool,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: GlesRenderBackend,
    R::TextureId: Texture + Clone + Send + 'static,
{
    for (layer, local_loc) in layers {
        if !layer.alive() || !surface_has_standard_or_fast_buffer(layer.wl_surface()) {
            continue;
        }
        if only_exclusive
            && layer.cached_state().keyboard_interactivity != KeyboardInteractivity::Exclusive
        {
            continue;
        }
        let layer_loc = local_loc.to_f64();
        let popups: Vec<_> = PopupManager::popups_for_surface(layer.wl_surface()).collect();
        for (popup, popup_rel_loc) in popups.into_iter().rev() {
            if !popup.alive() {
                continue;
            }
            let popup_geo = popup.geometry();
            let popup_logical = Point::<f64, Logical>::from((
                layer_loc.x + f64::from(popup_rel_loc.x - popup_geo.loc.x),
                layer_loc.y + f64::from(popup_rel_loc.y - popup_geo.loc.y),
            ));
            let popup_phys: Point<i32, Physical> =
                popup_logical.to_physical_precise_round(ctx.scale);
            let popup_elems: Vec<WaylandSurfaceRenderElement<R>> =
                render_elements_from_surface_tree(
                    renderer,
                    popup.wl_surface(),
                    popup_phys,
                    ctx.scale,
                    1.0,
                    Kind::Unspecified,
                );
            let bounds = Rectangle::new((0, 0).into(), (8192, 8192).into());
            let blur_rects = resolve_surface_blur_region(popup.wl_surface(), bounds);
            let blur_origin_logical = Point::<f64, Logical>::from((
                layer_loc.x + f64::from(popup_rel_loc.x),
                layer_loc.y + f64::from(popup_rel_loc.y),
            ));
            let blur_ids = popup_blur_ids.entry(popup.wl_surface().id()).or_default();
            for el in popup_elems {
                out.push(SooprRenderElement::from(el));
            }
            if let Some(rects) = blur_rects {
                push_blur_regions_for_rects(
                    &rects,
                    blur_ids,
                    blur_origin_logical,
                    (1.0, 1.0),
                    Rectangle::new(popup_phys, Size::from((8192, 8192))),
                    0.0,
                    1.0,
                    None,
                    ctx,
                    out,
                );
            }
        }
    }

    for (layer, local_loc) in layers {
        if !layer.alive() || !surface_has_standard_or_fast_buffer(layer.wl_surface()) {
            continue;
        }
        if only_exclusive
            && layer.cached_state().keyboard_interactivity != KeyboardInteractivity::Exclusive
        {
            continue;
        }
        let layer_loc = local_loc.to_f64();
        let layer_phys: Point<i32, Physical> = layer_loc.to_physical_precise_round(ctx.scale);
        let dyn_layer = rules.evaluate_layer(truncate_match_subject(layer.namespace()));

        if is_background_layer
            && let Some(tex_elem) = render_element_from_fast_shm_layer::<R::TextureId>(
                layer.wl_surface(),
                layer_phys,
                1.0,
            )
        {
            out.push(SooprRenderElement::from(tex_elem));
            continue;
        }

        let elems: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
            renderer,
            layer.wl_surface(),
            layer_phys,
            ctx.scale,
            1.0,
            Kind::Unspecified,
        );
        if elems.is_empty() {
            continue;
        }

        let layer_geo = layer.geometry();
        let corner_radius = dyn_layer.geometry_corner_radius.unwrap_or(0.0).max(0.0);
        let root_id = Id::from_wayland_resource(layer.wl_surface());
        let mask_info = dyn_layer.ignore_alpha.and_then(|ignore_alpha| {
            let root_el = elems
                .iter()
                .find(|e| e.id() == &root_id)
                .or_else(|| elems.last())?;
            let WaylandSurfaceTexture::Texture(ref tex_id) = *root_el.texture() else {
                return None;
            };
            let gles_tex = renderer.extract_gles_texture(tex_id)?;
            Some((
                BlurMaskSurfaceInfo {
                    texture: gles_tex,
                    src: root_el.src(),
                    dst: root_el.geometry(ctx.scale),
                    transform: root_el.transform(),
                    ignore_alpha,
                },
                root_el.current_commit(),
            ))
        });

        let root_geo_size = elems
            .iter()
            .find(|e| e.id() == &root_id)
            .map(|e| e.view().dst)
            .unwrap_or_else(|| layer_geo.size);
        let eff_size = Size::from((
            if layer_geo.size.w > 0 {
                layer_geo.size.w
            } else {
                root_geo_size.w.max(1)
            },
            if layer_geo.size.h > 0 {
                layer_geo.size.h
            } else {
                root_geo_size.h.max(1)
            },
        ));
        let eff_rect_local = LogicalRect::new(
            layer_loc.x + f64::from(layer_geo.loc.x),
            layer_loc.y + f64::from(layer_geo.loc.y),
            f64::from(eff_size.w),
            f64::from(eff_size.h),
        );

        let needs_clip = !is_background_layer && corner_radius > 0.0;
        for el in elems {
            if needs_clip && let Some(ref sh) = ctx.shaders {
                let el_geo = el.geometry(ctx.scale);
                let delta = el_geo.loc - layer_phys;
                let sub_off = (
                    f64::from(delta.x) / ctx.frac_scale,
                    f64::from(delta.y) / ctx.frac_scale,
                );
                let view = el.view();
                let buf_log = el.buffer_size();
                let uniforms = compute_clipped_surface_uniforms(
                    (f64::from(eff_size.w), f64::from(eff_size.h)),
                    (f64::from(buf_log.w), f64::from(buf_log.h)),
                    view.src,
                    (f64::from(view.dst.w), f64::from(view.dst.h)),
                    (f64::from(layer_geo.loc.x), f64::from(layer_geo.loc.y)),
                    sub_off,
                    (1.0, 1.0),
                    el.transform(),
                    corner_radius,
                    ctx.frac_scale,
                );
                let clip_local = LogicalRect::new(
                    f64::from(layer_geo.loc.x) - sub_off.0,
                    f64::from(layer_geo.loc.y) - sub_off.1,
                    f64::from(eff_size.w),
                    f64::from(eff_size.h),
                );
                out.push(SooprRenderElement::from(ClippedSurfaceElement::new(
                    ClippedInner::Surface(el),
                    sh.clipped_surface.clone(),
                    uniforms,
                    corner_radius,
                    clip_local,
                )));
            } else {
                out.push(SooprRenderElement::from(el));
            }
        }

        if is_background_layer || !ctx.blur_cfg.enabled {
            continue;
        }

        let Some(tracked) = tracked_layers.get_mut(&layer.wl_surface().id()) else {
            continue;
        };
        let layer_phys_bounds = Rectangle::<f64, Logical>::new(
            (eff_rect_local.x, eff_rect_local.y).into(),
            (
                eff_rect_local.width.max(1.0),
                eff_rect_local.height.max(1.0),
            )
                .into(),
        )
        .to_physical_precise_round::<_, i32>(ctx.scale);

        let bg_bounds = Rectangle::new((0, 0).into(), eff_size);
        let corner_radius_phys = (corner_radius * ctx.frac_scale).max(0.0) as f32;
        if !matches!(dyn_layer.blur, Some(BlurMode::Xray | BlurMode::None))
            && let Some(rects) = resolve_surface_blur_region(layer.wl_surface(), bg_bounds)
        {
            push_blur_regions_for_rects(
                &rects,
                &mut tracked.blur_ids,
                Point::from((eff_rect_local.x, eff_rect_local.y)),
                (1.0, 1.0),
                layer_phys_bounds,
                corner_radius_phys,
                1.0,
                mask_info.as_ref(),
                ctx,
                out,
            );
        } else if let Some(blur_mode) = dyn_layer.blur {
            push_full_box_blur(
                blur_mode,
                &mut tracked.blur_ids,
                layer_phys_bounds,
                corner_radius_phys,
                1.0,
                mask_info.map(MaskInput::from),
                ctx,
                out,
            );
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Popups share coordinate transform and blur-region pipeline across regular/special passes"
)]
fn push_group_popups<R>(
    renderer: &mut R,
    windows: &slotmap::SlotMap<WindowId, WindowCore>,
    popup_blur_ids: &mut AHashMap<ObjectId, CachedBlurElementIds>,
    visible: &[PositionedWindow<WindowId>],
    special_pass: bool,
    ws_offset: (f64, f64),
    ws_alpha: f32,
    ctx: &SceneRenderCtx,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: GlesRenderBackend,
    R::TextureId: Texture + Clone + Send + 'static,
{
    if ws_alpha <= 0.001 {
        return;
    }
    for item in visible {
        if item.is_in_special_workspace != special_pass {
            continue;
        }
        let Some(win) = windows.get(item.window) else {
            continue;
        };
        if !win.is_mapped || !win.toplevel.alive() {
            continue;
        }
        let wl_surface = win.toplevel.wl_surface();
        let popups: Vec<_> = PopupManager::popups_for_surface(wl_surface).collect();
        for (popup, popup_rel_loc) in popups.into_iter().rev() {
            if !popup.alive() {
                continue;
            }
            let popup_geo = popup.geometry();
            let popup_logical = Point::<f64, Logical>::from((
                item.render_rect.x + ws_offset.0 + f64::from(popup_rel_loc.x - popup_geo.loc.x),
                item.render_rect.y + ws_offset.1 + f64::from(popup_rel_loc.y - popup_geo.loc.y),
            ));
            let popup_phys: Point<i32, Physical> =
                (popup_logical - ctx.output_loc).to_physical_precise_round(ctx.scale);
            let popup_elems: Vec<WaylandSurfaceRenderElement<R>> =
                render_elements_from_surface_tree(
                    renderer,
                    popup.wl_surface(),
                    popup_phys,
                    ctx.scale,
                    ws_alpha,
                    Kind::Unspecified,
                );
            let bounds = Rectangle::new((0, 0).into(), (8192, 8192).into());
            let blur_rects = resolve_surface_blur_region(popup.wl_surface(), bounds);
            let blur_origin_local = Point::<f64, Logical>::from((
                item.render_rect.x + ws_offset.0 - ctx.output_loc.x + f64::from(popup_rel_loc.x),
                item.render_rect.y + ws_offset.1 - ctx.output_loc.y + f64::from(popup_rel_loc.y),
            ));
            for el in popup_elems {
                out.push(SooprRenderElement::from(el));
            }
            if let Some(rects) = blur_rects {
                let blur_ids = popup_blur_ids.entry(popup.wl_surface().id()).or_default();
                push_blur_regions_for_rects(
                    &rects,
                    blur_ids,
                    blur_origin_local,
                    (1.0, 1.0),
                    Rectangle::new(popup_phys, Size::from((8192, 8192))),
                    0.0,
                    ws_alpha,
                    None,
                    ctx,
                    out,
                );
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Internal zero-allocation render pass helper operating on disjoint CoreState fields"
)]
fn push_group_windows<R>(
    renderer: &mut R,
    windows: &mut slotmap::SlotMap<WindowId, WindowCore>,
    anim_tracks: &mut SecondaryMap<WindowId, WindowAnimTrack>,
    window_visuals: &mut SecondaryMap<WindowId, WindowVisualState>,
    rule_overrides: &SparseSecondaryMap<WindowId, DynamicRuleOverrides>,
    blur_regions: &SparseSecondaryMap<WindowId, SmallVec<[Rectangle<i32, Logical>; 8]>>,
    visible: &[PositionedWindow<WindowId>],
    special_pass: bool,
    upper_layer_occludes_scanout: bool,
    ws_offset: (f64, f64),
    ws_alpha: f32,
    is_outgoing: bool,
    any_anim_active: &mut bool,
    ctx: &SceneRenderCtx,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) -> DirectScanoutSceneState
where
    R: GlesRenderBackend,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let mut scanout_state = DirectScanoutSceneState::default();

    for item in visible {
        if item.is_in_special_workspace != special_pass {
            continue;
        }
        let Some(win) = windows.get_mut(item.window) else {
            continue;
        };
        if !win.is_mapped || !win.toplevel.alive() {
            continue;
        }

        if let Some(ss) = push_single_window(
            renderer,
            win,
            item.window,
            item,
            anim_tracks,
            window_visuals,
            rule_overrides,
            blur_regions,
            special_pass,
            upper_layer_occludes_scanout,
            ws_offset,
            ws_alpha,
            is_outgoing,
            any_anim_active,
            ctx,
            out,
        ) {
            scanout_state = ss;
        }
    }

    scanout_state
}

#[expect(
    clippy::too_many_arguments,
    reason = "Renders one animated window with border, clipped surface, blur, and erf() shadow"
)]
fn push_single_window<R>(
    renderer: &mut R,
    win: &WindowCore,
    win_id: WindowId,
    item: &PositionedWindow<WindowId>,
    anim_tracks: &mut SecondaryMap<WindowId, WindowAnimTrack>,
    window_visuals: &mut SecondaryMap<WindowId, WindowVisualState>,
    rule_overrides: &SparseSecondaryMap<WindowId, DynamicRuleOverrides>,
    blur_regions: &SparseSecondaryMap<WindowId, SmallVec<[Rectangle<i32, Logical>; 8]>>,
    special_pass: bool,
    upper_layer_occludes_scanout: bool,
    ws_offset: (f64, f64),
    ws_alpha: f32,
    is_outgoing: bool,
    any_anim_active: &mut bool,
    ctx: &SceneRenderCtx,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) -> Option<DirectScanoutSceneState>
where
    R: GlesRenderBackend,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let dyn_rule = rule_overrides.get(win_id).copied().unwrap_or_default();
    let is_fullscreen = matches!(item.placement, WindowPlacement::Fullscreen { .. });

    if !anim_tracks.contains_key(win_id) {
        let base_op = if let Some(pair) = dyn_rule.opacity {
            if item.is_focused {
                pair.active
            } else {
                pair.inactive
            }
        } else {
            1.0
        };
        let (bs, be) = if win.is_urgent {
            (
                ctx.sampled_theme.urgent_border,
                ctx.sampled_theme.urgent_border,
            )
        } else if let Some(c) = dyn_rule.border_color {
            (c, c)
        } else if item.is_focused {
            (
                ctx.sampled_theme.active_border_start,
                ctx.sampled_theme.active_border_end,
            )
        } else {
            (
                ctx.sampled_theme.inactive_border,
                ctx.sampled_theme.inactive_border,
            )
        };
        anim_tracks.insert(
            win_id,
            WindowAnimTrack::settled(item.render_rect, base_op, bs, be),
        );
    }

    let track = anim_tracks.get_mut(win_id)?;
    let track_active = !track.is_complete_at(ctx.now);
    if track_active {
        *any_anim_active = true;
    }
    let mut sampled = track.tick(ctx.now);
    if ctx.theme_anim_running && !win.is_urgent && dyn_rule.border_color.is_none() {
        if item.is_focused {
            sampled.border_start = ctx.sampled_theme.active_border_start;
            sampled.border_end = ctx.sampled_theme.active_border_end;
        } else {
            sampled.border_start = ctx.sampled_theme.inactive_border;
            sampled.border_end = ctx.sampled_theme.inactive_border;
        }
        track.border_start.snap_to(sampled.border_start);
        track.border_end.snap_to(sampled.border_end);
    }

    let final_alpha = (sampled.opacity * ws_alpha).clamp(0.0, 1.0);
    let wl_surface = win.toplevel.wl_surface();
    let root_id = Id::from_wayland_resource(wl_surface);
    let win_geo_rect = window_geometry_rect(wl_surface);
    let win_geo_loc = win_geo_rect.map(|g| g.loc).unwrap_or_default();

    let local_rect = LogicalRect::new(
        sampled.rect.x - ctx.output_loc.x + ws_offset.0,
        sampled.rect.y - ctx.output_loc.y + ws_offset.1,
        sampled.rect.width,
        sampled.rect.height,
    );

    if !window_visuals.contains_key(win_id) {
        window_visuals.insert(win_id, WindowVisualState::default());
    }

    if is_fullscreen {
        let is_scanout_candidate = item.is_fullscreen_direct_scanout_candidate
            && !upper_layer_occludes_scanout
            && !*any_anim_active
            && final_alpha >= 1.0;

        let surf_logical = Point::<f64, Logical>::from((
            local_rect.x - f64::from(win_geo_loc.x),
            local_rect.y - f64::from(win_geo_loc.y),
        ));
        let surf_phys: Point<i32, Physical> = surf_logical.to_physical_precise_round(ctx.scale);
        let kind = if is_scanout_candidate {
            Kind::ScanoutCandidate
        } else {
            Kind::Unspecified
        };
        let win_elems: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
            renderer,
            wl_surface,
            surf_phys,
            ctx.scale,
            final_alpha,
            kind,
        );
        if !is_outgoing
            && let Some(root_el) = win_elems.iter().find(|e| e.id() == &root_id)
            && let Some(vis) = window_visuals.get_mut(win_id)
        {
            vis.last_snapshot = capture_surface_snapshot(
                renderer,
                root_el,
                (item.render_rect.width, item.render_rect.height),
                win_geo_loc,
                0.0,
            )
            .map(|s| (ctx.ctx_id.clone(), s));
        }
        for el in win_elems {
            out.push(SooprRenderElement::from(el));
        }

        if !special_pass && !is_outgoing {
            return Some(DirectScanoutSceneState {
                fullscreen_window: Some(win_id),
                fullscreen_is_focused: item.is_focused,
                rule_vrr_override: dyn_rule.vrr,
                scanout_eligible: is_scanout_candidate,
            });
        }
        return None;
    }

    if final_alpha <= 0.001 {
        return None;
    }

    let corner_radius = dyn_rule
        .rounding
        .unwrap_or(ctx.default_corner_radius)
        .max(0.0);
    let comm_w = win_geo_rect
        .map(|g| f64::from(g.size.w))
        .or_else(|| win.last_acked_size.map(|s| f64::from(s.w)))
        .unwrap_or(item.render_rect.width)
        .max(1.0);
    let comm_h = win_geo_rect
        .map(|g| f64::from(g.size.h))
        .or_else(|| win.last_acked_size.map(|s| f64::from(s.h)))
        .unwrap_or(item.render_rect.height)
        .max(1.0);

    let needs_rescale =
        (local_rect.width - comm_w).abs() > 1.0 || (local_rect.height - comm_h).abs() > 1.0;
    let eff_sx = if needs_rescale {
        (local_rect.width / comm_w).clamp(0.05, 4.0)
    } else {
        1.0
    };
    let eff_sy = if needs_rescale {
        (local_rect.height / comm_h).clamp(0.05, 4.0)
    } else {
        1.0
    };

    let surf_logical = Point::<f64, Logical>::from((
        local_rect.x - f64::from(win_geo_loc.x) * eff_sx,
        local_rect.y - f64::from(win_geo_loc.y) * eff_sy,
    ));
    let surf_phys: Point<i32, Physical> = surf_logical.to_physical_precise_round(ctx.scale);

    let raw_elems: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
        renderer,
        wl_surface,
        surf_phys,
        ctx.scale,
        final_alpha,
        Kind::Unspecified,
    );
    let vis = window_visuals.get_mut(win_id)?;

    let root_el_opt = raw_elems.iter().find(|e| e.id() == &root_id);
    let root_is_opaque =
        root_el_opt.is_some_and(|el| surface_element_is_fully_opaque(el, ctx.scale, final_alpha));
    let has_csd_crop = root_el_opt.is_some_and(|root_el| {
        win_geo_rect.is_some_and(|g| g.loc != (0, 0).into() || g.size != root_el.view().dst)
    });
    let root_mask_commit = root_el_opt.map(|e| e.current_commit());

    if !is_outgoing && let Some(root_el) = root_el_opt {
        vis.last_snapshot = capture_surface_snapshot(
            renderer,
            root_el,
            (comm_w, comm_h),
            win_geo_loc,
            corner_radius,
        )
        .map(|s| (ctx.ctx_id.clone(), s));
    }

    let scaled_radius = corner_radius * eff_sx.min(eff_sy);

    // 1. Hollow Oklab gradient border ring (`border.frag`).
    if ctx.snapped_border > 0.0
        && let Some(ref sh) = ctx.shaders
    {
        let b_params = BorderParams::compute(
            local_rect,
            ctx.snapped_border,
            scaled_radius,
            ctx.border_angle_deg,
            sampled.border_start,
            sampled.border_end,
            final_alpha,
            ctx.frac_scale,
        );
        out.push(SooprRenderElement::from(vis.border.build_element(
            &ctx.ctx_id,
            &sh.border,
            b_params,
        )));
    }

    // 2. Surface tree (single-pass SDF rounded-corner & CSD-crop via `clipped_surface.frag`).
    let need_clip_shader = corner_radius > 0.0 || has_csd_crop;
    for el in raw_elems {
        if need_clip_shader && let Some(ref sh) = ctx.shaders {
            let el_geo = el.geometry(ctx.scale);
            let delta = el_geo.loc - surf_phys;
            let sub_off = (
                f64::from(delta.x) / ctx.frac_scale,
                f64::from(delta.y) / ctx.frac_scale,
            );
            let view = el.view();
            let buf_log = el.buffer_size();
            let uniforms = compute_clipped_surface_uniforms(
                (comm_w, comm_h),
                (f64::from(buf_log.w), f64::from(buf_log.h)),
                view.src,
                (f64::from(view.dst.w), f64::from(view.dst.h)),
                (f64::from(win_geo_loc.x), f64::from(win_geo_loc.y)),
                sub_off,
                (eff_sx, eff_sy),
                el.transform(),
                corner_radius,
                ctx.frac_scale,
            );
            let clip_local = LogicalRect::new(
                (f64::from(win_geo_loc.x) - sub_off.0) * eff_sx,
                (f64::from(win_geo_loc.y) - sub_off.1) * eff_sy,
                comm_w * eff_sx,
                comm_h * eff_sy,
            );
            let inner = if needs_rescale {
                ClippedInner::RescaledSurface(RescaleRenderElement::from_element(
                    el,
                    surf_phys,
                    (eff_sx, eff_sy),
                ))
            } else {
                ClippedInner::Surface(el)
            };
            out.push(SooprRenderElement::from(ClippedSurfaceElement::new(
                inner,
                sh.clipped_surface.clone(),
                uniforms,
                scaled_radius,
                clip_local,
            )));
        } else if needs_rescale {
            out.push(SooprRenderElement::from(
                RescaleRenderElement::from_element(el, surf_phys, (eff_sx, eff_sy)),
            ));
        } else {
            out.push(SooprRenderElement::from(el));
        }
    }

    // 3. Dual-tier blur (`ext-background-effect-v1` regions OR Cached Xray / Live Dual Kawase).
    if ctx.blur_cfg.enabled {
        let win_phys_rect = Rectangle::<f64, Logical>::new(
            (local_rect.x, local_rect.y).into(),
            (local_rect.width.max(1.0), local_rect.height.max(1.0)).into(),
        )
        .to_physical_precise_round::<_, i32>(ctx.scale);
        let corner_radius_phys = (scaled_radius * ctx.frac_scale).max(0.0) as f32;

        if let Some(req_rects) = blur_regions.get(win_id) {
            push_blur_regions_for_rects(
                req_rects,
                &mut vis.blur_ids,
                Point::from((local_rect.x, local_rect.y)),
                (eff_sx, eff_sy),
                win_phys_rect,
                corner_radius_phys,
                final_alpha,
                None,
                ctx,
                out,
            );
        } else if !root_is_opaque {
            let blur_mode = dyn_rule.blur.unwrap_or(ctx.blur_cfg.default_window_mode);
            push_full_box_blur(
                blur_mode,
                &mut vis.blur_ids,
                win_phys_rect,
                corner_radius_phys,
                final_alpha,
                root_mask_commit.map(MaskInput::from),
                ctx,
                out,
            );
        }
    }

    // 4. Analytic 4-sample `erf()` drop shadow (`shadow.frag`, zero FBOs).
    if ctx.shadow_cfg.enabled
        && !dyn_rule.no_shadow
        && let Some(ref sh) = ctx.shaders
    {
        let s_params = ShadowParams::compute(
            local_rect,
            scaled_radius,
            &ctx.shadow_cfg,
            ctx.sampled_theme.shadow_color,
            item.is_focused,
            final_alpha,
            ctx.frac_scale,
        );
        out.push(SooprRenderElement::from(vis.shadow.build_element(
            &ctx.ctx_id,
            &sh.shadow,
            s_params,
        )));
    }

    None
}

fn surface_element_is_fully_opaque<R: GlesRenderBackend>(
    elem: &WaylandSurfaceRenderElement<R>,
    scale: Scale<f64>,
    final_alpha: f32,
) -> bool {
    if final_alpha < 1.0 {
        return false;
    }
    let geo = elem.geometry(scale);
    if geo.size.w <= 0 || geo.size.h <= 0 {
        return false;
    }
    let local_bounds = Rectangle::from_size(geo.size);
    let opaque = elem.opaque_regions(scale);
    if opaque.is_empty() {
        return false;
    }
    Rectangle::subtract_rects_many_in_place(vec![local_bounds], opaque.iter().copied()).is_empty()
}

#[expect(
    clippy::too_many_arguments,
    reason = "Dispatches Cached Xray vs Live Dual Kawase blur element construction with shared scene context"
)]
fn push_full_box_blur<R>(
    mode: BlurMode,
    blur_ids: &mut CachedBlurElementIds,
    phys_rect: Rectangle<i32, Physical>,
    corner_radius_phys: f32,
    alpha: f32,
    mask_with_commit: impl Into<Option<MaskInput>>,
    ctx: &SceneRenderCtx,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: GlesRenderBackend,
{
    let Some(clipped_phys) = phys_rect.intersection(ctx.output_phys_geo) else {
        return;
    };
    if clipped_phys.size.w <= 0 || clipped_phys.size.h <= 0 {
        return;
    }
    let Some(ref sh) = ctx.shaders else {
        return;
    };
    let Some(ref pyramid) = ctx.pyramid else {
        return;
    };

    let alpha_bits = ((alpha.clamp(0.0, 1.0) * 1000.0).round() as u32) << 16;
    let state_key = (corner_radius_phys.round() as u32) ^ alpha_bits;
    let mask_input = mask_with_commit.into();

    let mask_commit = mask_input.as_ref().map(|m| match m {
        MaskInput::CommitOnly(c) => *c,
        MaskInput::WithSurface(_, c) => *c,
    });
    let mask_surface = mask_input.and_then(|m| match m {
        MaskInput::CommitOnly(_) => None,
        MaskInput::WithSurface(info, _) => Some(info),
    });
    match mode {
        BlurMode::Xray => {
            if !ctx.xray_available || ctx.xray_policy == XrayRebuildPolicy::Disable {
                return;
            }
            let (id, commit) = blur_ids.xray_id_and_commit(ctx.xray_commit, mask_commit, state_key);
            out.push(SooprRenderElement::from(XrayBlurElement {
                id,
                commit,
                phys_geometry: clipped_phys,
                clip_origin_phys: phys_rect.loc,
                clip_size_phys: phys_rect.size,
                corner_radius_phys,
                alpha,
                mask: mask_surface,
                pyramid: Arc::clone(pyramid),
                programs: Arc::clone(&sh.kawase_raw),
            }));
        }
        BlurMode::Live => {
            let (id, commit) =
                blur_ids.live_id_and_commit(0, state_key, mask_commit, clipped_phys, &ctx.blur_cfg);
            out.push(SooprRenderElement::from(LiveBlurElement {
                id,
                commit,
                phys_geometry: clipped_phys,
                capture_bounds: ctx.capture_bounds(clipped_phys),
                clip_origin_phys: phys_rect.loc,
                clip_size_phys: phys_rect.size,
                corner_radius_phys,
                alpha,
                passes: ctx.blur_passes,
                fbo_depth: ctx.blur_fbo_depth,
                offset: ctx.blur_cfg.offset as f32,
                saturation: ctx.blur_cfg.saturation,
                noise: ctx.blur_cfg.noise,
                mask: mask_surface,
                pyramid: Arc::clone(pyramid),
                programs: Arc::clone(&sh.kawase_raw),
            }));
        }
        BlurMode::None => {}
    }
}

enum MaskInput {
    CommitOnly(CommitCounter),
    WithSurface(BlurMaskSurfaceInfo, CommitCounter),
}

impl From<CommitCounter> for MaskInput {
    fn from(c: CommitCounter) -> Self {
        Self::CommitOnly(c)
    }
}

impl From<(BlurMaskSurfaceInfo, CommitCounter)> for MaskInput {
    fn from(pair: (BlurMaskSurfaceInfo, CommitCounter)) -> Self {
        Self::WithSurface(pair.0, pair.1)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Maps surface-local ext-background-effect-v1 blur rectangles cleanly into output physical space"
)]
fn push_blur_regions_for_rects<R>(
    rects: &[Rectangle<i32, Logical>],
    blur_ids: &mut CachedBlurElementIds,
    origin_local: Point<f64, Logical>,
    scale_xy: (f64, f64),
    surface_phys_bounds: Rectangle<i32, Physical>,
    corner_radius_phys: f32,
    alpha: f32,
    mask: Option<&(BlurMaskSurfaceInfo, CommitCounter)>,
    ctx: &SceneRenderCtx,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: GlesRenderBackend,
{
    if rects.is_empty() || !ctx.blur_cfg.enabled {
        return;
    }
    let Some(ref sh) = ctx.shaders else {
        return;
    };
    let Some(ref pyramid) = ctx.pyramid else {
        return;
    };

    let alpha_bits = ((alpha.clamp(0.0, 1.0) * 1000.0).round() as u32) << 16;
    let mask_commit = mask.map(|(_, c)| *c);
    let mask_surface = mask.map(|(m, _)| m.clone());

    for (idx, r) in rects.iter().enumerate() {
        let rx = origin_local.x + f64::from(r.loc.x) * scale_xy.0;
        let ry = origin_local.y + f64::from(r.loc.y) * scale_xy.1;
        let rw = f64::from(r.size.w.max(0)) * scale_xy.0;
        let rh = f64::from(r.size.h.max(0)) * scale_xy.1;
        let rect_phys = Rectangle::<f64, Logical>::new((rx, ry).into(), (rw, rh).into())
            .to_physical_precise_round::<_, i32>(ctx.scale);

        let Some(bounded) = rect_phys
            .intersection(surface_phys_bounds)
            .and_then(|b| b.intersection(ctx.output_phys_geo))
        else {
            continue;
        };
        if bounded.size.w <= 0 || bounded.size.h <= 0 {
            continue;
        }

        let is_full_window = corner_radius_phys > 0.0
            && (bounded.loc.x - surface_phys_bounds.loc.x).abs() <= 2
            && (bounded.loc.y - surface_phys_bounds.loc.y).abs() <= 2
            && (bounded.size.w - surface_phys_bounds.size.w).abs() <= 2
            && (bounded.size.h - surface_phys_bounds.size.h).abs() <= 2;
        let eff_r = if is_full_window {
            corner_radius_phys
        } else {
            0.0
        };
        let clip_orig = if is_full_window {
            surface_phys_bounds.loc
        } else {
            bounded.loc
        };
        let clip_sz = if is_full_window {
            surface_phys_bounds.size
        } else {
            bounded.size
        };

        let state_key = (eff_r.round() as u32) ^ alpha_bits;
        let (id, commit) =
            blur_ids.live_id_and_commit(idx, state_key, mask_commit, bounded, &ctx.blur_cfg);
        out.push(SooprRenderElement::from(LiveBlurElement {
            id,
            commit,
            phys_geometry: bounded,
            capture_bounds: ctx.capture_bounds(bounded),
            clip_origin_phys: clip_orig,
            clip_size_phys: clip_sz,
            corner_radius_phys: eff_r,
            alpha,
            passes: ctx.blur_passes,
            fbo_depth: ctx.blur_fbo_depth,
            offset: ctx.blur_cfg.offset as f32,
            saturation: ctx.blur_cfg.saturation,
            noise: ctx.blur_cfg.noise,
            mask: mask_surface.clone(),
            pyramid: Arc::clone(pyramid),
            programs: Arc::clone(&sh.kawase_raw),
        }));
    }
}

fn push_closing_windows_for_workspace<R>(
    closing_windows: &mut [ClosingWindowVisual],
    workspace_id: WorkspaceId,
    ws_offset: (f64, f64),
    ws_alpha: f32,
    any_anim_active: &mut bool,
    ctx: &SceneRenderCtx,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: GlesRenderBackend,
{
    let Some(ref sh) = ctx.shaders else {
        return;
    };

    for closing in closing_windows {
        if closing.workspace != Some(workspace_id) || closing.context_id != ctx.ctx_id {
            continue;
        }
        let (rect, opacity) = closing.track.tick(ctx.now);
        if closing.last_sampled != Some((rect, opacity)) {
            closing.last_sampled = Some((rect, opacity));
            closing.commit.increment();
        }
        if !closing.track.is_complete_at(ctx.now) {
            *any_anim_active = true;
        }

        let eff_alpha = (opacity * ws_alpha).clamp(0.0, 1.0);
        if eff_alpha <= 0.001 {
            continue;
        }

        let local_x = rect.x - ctx.output_loc.x + ws_offset.0;
        let local_y = rect.y - ctx.output_loc.y + ws_offset.1;
        let sx = (rect.width / closing.snapshot.geo_size_logical.0.max(1.0)).clamp(0.05, 4.0);
        let sy = (rect.height / closing.snapshot.geo_size_logical.1.max(1.0)).clamp(0.05, 4.0);

        let surf_x = local_x - f64::from(closing.snapshot.win_geo_offset.x) * sx;
        let surf_y = local_y - f64::from(closing.snapshot.win_geo_offset.y) * sy;
        let phys_geometry = Rectangle::<f64, Logical>::new(
            (surf_x, surf_y).into(),
            (
                (f64::from(closing.snapshot.dst_logical.w) * sx).max(1.0),
                (f64::from(closing.snapshot.dst_logical.h) * sy).max(1.0),
            )
                .into(),
        )
        .to_physical_precise_round::<_, i32>(ctx.scale);

        let buf_log = closing.snapshot.texture.size().to_logical(
            closing.snapshot.buffer_scale,
            closing.snapshot.buffer_transform,
        );

        let uniforms = compute_clipped_surface_uniforms(
            closing.snapshot.geo_size_logical,
            (f64::from(buf_log.w), f64::from(buf_log.h)),
            closing.snapshot.src_logical,
            (
                f64::from(closing.snapshot.dst_logical.w),
                f64::from(closing.snapshot.dst_logical.h),
            ),
            (
                f64::from(closing.snapshot.win_geo_offset.x),
                f64::from(closing.snapshot.win_geo_offset.y),
            ),
            (0.0, 0.0),
            (sx, sy),
            closing.snapshot.buffer_transform,
            closing.snapshot.corner_radius_logical,
            ctx.frac_scale,
        );

        out.push(SooprRenderElement::from(ClosingSnapshotElement {
            id: closing.id.clone(),
            commit: closing.commit,
            snapshot: closing.snapshot.clone(),
            phys_geometry,
            alpha: eff_alpha,
            program: sh.clipped_surface.clone(),
            uniforms,
        }));
    }
}

/// Post-repaint hook updating primary scanout output, `wl_surface.enter`, `wp-fractional-scale-v1`,
/// optional per-surface `linux-dmabuf` scanout/render tranches, `wp-presentation-time` feedback
/// extraction, `wp-fifo-v1` barrier release, and `wl_surface.frame` callbacks.
pub fn post_render_output(
    core: &CoreState,
    output_id: OutputId,
    render_states: Option<&RenderElementStates>,
    dmabuf_feedback: Option<&SurfaceDmabufFeedback>,
    scanout_window: Option<WindowId>,
    frame_time: Duration,
) -> (Option<OutputPresentationFeedback>, SmallVec<[Client; 16]>) {
    let mut unblocked_clients: SmallVec<[Client; 16]> = SmallVec::new();
    let Some(out_rt) = core.outputs.get(output_id) else {
        return (None, unblocked_clients);
    };
    let output = &out_rt.output;
    let output_frac_scale = output.current_scale().fractional_scale();
    let visible_windows = out_rt.windows_scratch.as_slice();

    let mut presentation_feedback = render_states.map(|_| OutputPresentationFeedback::new(output));

    let signal_fifo = |surf: &WlSurface,
                       states: &compositor::SurfaceData,
                       unblocked: &mut SmallVec<[Client; 16]>| {
        let barrier = states
            .cached_state
            .get::<FifoBarrierCachedState>()
            .current()
            .barrier
            .take();
        if let Some(barrier) = barrier {
            barrier.signal();
            if let Some(client) = surf.client() {
                push_unique_client(unblocked, client);
            }
        }
    };

    if let CursorImageStatus::Surface(ref cursor_surf) = core.cursor_status
        && cursor_surf.alive()
    {
        with_surfaces_surface_tree(cursor_surf, |surf, states| {
            output.enter(surf);
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(output_frac_scale);
            });
            signal_fifo(surf, states, &mut unblocked_clients);
        });
        if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
            take_presentation_feedback_surface_tree(
                cursor_surf,
                pf,
                |_, _| Some(output.clone()),
                |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
            );
        }
        send_frames_surface_tree(
            cursor_surf,
            output,
            frame_time,
            Some(Duration::ZERO),
            |_, _| Some(output.clone()),
        );
    }

    if core.session_lock.is_locked() {
        if let Some(ref lock_surf) = out_rt.lock_surface
            && lock_surf.alive()
        {
            let ls = lock_surf.wl_surface();
            with_surfaces_surface_tree(ls, |surf, states| {
                output.enter(surf);
                fractional_scale::with_fractional_scale(states, |fs| {
                    fs.set_preferred_scale(output_frac_scale);
                });
                if let Some(rs) = render_states {
                    update_surface_primary_scanout_output(
                        surf,
                        output,
                        states,
                        None,
                        rs,
                        default_primary_scanout_output_compare,
                    );
                }
                signal_fifo(surf, states, &mut unblocked_clients);
            });
            if let Some(fb) = dmabuf_feedback {
                send_dmabuf_feedback_surface_tree(
                    ls,
                    output,
                    |surf, states| {
                        surface_primary_scanout_output(surf, states)
                            .or_else(|| Some(output.clone()))
                    },
                    |_, _| &fb.render_feedback,
                );
            }
            if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
                take_presentation_feedback_surface_tree(
                    ls,
                    pf,
                    |surf, states| {
                        surface_primary_scanout_output(surf, states)
                            .or_else(|| Some(output.clone()))
                    },
                    |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
                );
            }
            send_frames_surface_tree(
                ls,
                output,
                frame_time,
                Some(Duration::ZERO),
                |surf, states| {
                    surface_primary_scanout_output(surf, states).or_else(|| Some(output.clone()))
                },
            );

            for (popup, _) in PopupManager::popups_for_surface(ls) {
                if !popup.alive() {
                    continue;
                }
                let psurf = popup.wl_surface();
                with_surfaces_surface_tree(psurf, |surf, states| {
                    output.enter(surf);
                    fractional_scale::with_fractional_scale(states, |fs| {
                        fs.set_preferred_scale(output_frac_scale);
                    });
                    signal_fifo(surf, states, &mut unblocked_clients);
                });
                send_frames_surface_tree(
                    psurf,
                    output,
                    frame_time,
                    Some(Duration::ZERO),
                    |_, _| Some(output.clone()),
                );
            }
        }
        return (presentation_feedback, unblocked_clients);
    }

    if let Some(ref dnd_surf) = core.dnd_icon
        && dnd_surf.alive()
    {
        with_surfaces_surface_tree(dnd_surf, |surf, states| {
            output.enter(surf);
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(output_frac_scale);
            });
            signal_fifo(surf, states, &mut unblocked_clients);
        });
        if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
            take_presentation_feedback_surface_tree(
                dnd_surf,
                pf,
                |_, _| Some(output.clone()),
                |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
            );
        }
        send_frames_surface_tree(
            dnd_surf,
            output,
            frame_time,
            Some(Duration::ZERO),
            |_, _| Some(output.clone()),
        );
    }

    let mapped_layers: Vec<DesktopLayerSurface> = {
        let map = layer_map_for_output(output);
        let collected: Vec<_> = map.layers().cloned().collect();
        // Architectural Invariant #3: Drop `LayerMap` guard before traversing surface trees!
        drop(map);
        collected
    };

    for layer in mapped_layers {
        if !layer.alive() {
            continue;
        }
        layer.with_surfaces(|surf, states| {
            output.enter(surf);
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(output_frac_scale);
            });
            if let Some(rs) = render_states {
                update_surface_primary_scanout_output(
                    surf,
                    output,
                    states,
                    None,
                    rs,
                    default_primary_scanout_output_compare,
                );
            }
            signal_fifo(surf, states, &mut unblocked_clients);
        });
        if let Some(fb) = dmabuf_feedback {
            layer.send_dmabuf_feedback(
                output,
                |surf, states| {
                    surface_primary_scanout_output(surf, states).or_else(|| Some(output.clone()))
                },
                |_, _| &fb.render_feedback,
            );
        }
        if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
            layer.take_presentation_feedback(
                pf,
                |surf, states| {
                    surface_primary_scanout_output(surf, states).or_else(|| Some(output.clone()))
                },
                |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
            );
        }
        layer.send_frame(output, frame_time, Some(Duration::ZERO), |surf, states| {
            surface_primary_scanout_output(surf, states).or_else(|| Some(output.clone()))
        });
    }

    for item in visible_windows {
        let Some(win) = core.windows.get(item.window) else {
            continue;
        };
        if !win.is_mapped || !win.toplevel.alive() {
            continue;
        }

        let wl_surface = win.toplevel.wl_surface();
        let use_scanout_tranche = scanout_window == Some(item.window);

        with_surfaces_surface_tree(wl_surface, |surf, states| {
            output.enter(surf);
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(output_frac_scale);
            });
            if let Some(rs) = render_states {
                update_surface_primary_scanout_output(
                    surf,
                    output,
                    states,
                    None,
                    rs,
                    default_primary_scanout_output_compare,
                );
            }
            signal_fifo(surf, states, &mut unblocked_clients);
        });

        if let Some(fb) = dmabuf_feedback {
            let chosen_fb = if use_scanout_tranche {
                &fb.scanout_feedback
            } else {
                &fb.render_feedback
            };
            send_dmabuf_feedback_surface_tree(
                wl_surface,
                output,
                surface_primary_scanout_output,
                |_, _| chosen_fb,
            );
        }

        if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
            take_presentation_feedback_surface_tree(
                wl_surface,
                pf,
                surface_primary_scanout_output,
                |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
            );
        }

        send_frames_surface_tree(
            wl_surface,
            output,
            frame_time,
            Some(Duration::ZERO),
            surface_primary_scanout_output,
        );

        for (popup, _) in PopupManager::popups_for_surface(wl_surface) {
            if !popup.alive() {
                continue;
            }
            let psurf = popup.wl_surface();
            with_surfaces_surface_tree(psurf, |surf, states| {
                output.enter(surf);
                fractional_scale::with_fractional_scale(states, |fs| {
                    fs.set_preferred_scale(output_frac_scale);
                });
                if let Some(rs) = render_states {
                    update_surface_primary_scanout_output(
                        surf,
                        output,
                        states,
                        None,
                        rs,
                        default_primary_scanout_output_compare,
                    );
                }
                signal_fifo(surf, states, &mut unblocked_clients);
            });
            if let Some(fb) = dmabuf_feedback {
                send_dmabuf_feedback_surface_tree(
                    psurf,
                    output,
                    surface_primary_scanout_output,
                    |_, _| &fb.render_feedback,
                );
            }
            if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
                take_presentation_feedback_surface_tree(
                    psurf,
                    pf,
                    surface_primary_scanout_output,
                    |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
                );
            }
            send_frames_surface_tree(
                psurf,
                output,
                frame_time,
                Some(Duration::ZERO),
                surface_primary_scanout_output,
            );
        }
    }

    (presentation_feedback, unblocked_clients)
}

/// Drains and fires `wl_callback.done(now_ms)` from **BOTH** `current()` and `pending()`
/// `SurfaceAttributes.frame_callbacks` across all active surfaces (`01_ARCHITECTURE.md` §4.1 Step 5).
///
/// Prevents lockscreen/Waybar/client freezes after S3 suspend/resume or `DpmsState::Off -> On`.
pub fn drain_current_and_pending_frame_callbacks(core: &CoreState) {
    let now_ms = u32::try_from(core.clock.now().as_millis()).unwrap_or(u32::MAX);
    let mut roots: Vec<WlSurface> = Vec::new();

    if let CursorImageStatus::Surface(ref s) = core.cursor_status
        && s.alive()
    {
        roots.push(s.clone());
    }
    if let Some(ref icon) = core.dnd_icon
        && icon.alive()
    {
        roots.push(icon.clone());
    }

    for out_rt in core.outputs.values() {
        if let Some(ref lock_surf) = out_rt.lock_surface
            && lock_surf.alive()
        {
            let ls = lock_surf.wl_surface();
            roots.push(ls.clone());
            for (popup, _) in PopupManager::popups_for_surface(ls) {
                if popup.alive() {
                    roots.push(popup.wl_surface().clone());
                }
            }
        }
    }

    for tracked in core.tracked_layers.values() {
        let ls = tracked.desktop_layer.wl_surface();
        if ls.alive() {
            roots.push(ls.clone());
            for (popup, _) in PopupManager::popups_for_surface(ls) {
                if popup.alive() {
                    roots.push(popup.wl_surface().clone());
                }
            }
        }
    }

    for (_, win) in &core.windows {
        if win.toplevel.alive() {
            let ws = win.toplevel.wl_surface();
            roots.push(ws.clone());
            for (popup, _) in PopupManager::popups_for_surface(ws) {
                if popup.alive() {
                    roots.push(popup.wl_surface().clone());
                }
            }
        }
    }

    for root in &roots {
        drain_surface_tree_callbacks_dual(root, now_ms);
    }
}

/// Drains both `current().frame_callbacks` and `pending().frame_callbacks` on `root` and all subsurfaces.
pub fn drain_surface_tree_callbacks_dual(root: &WlSurface, now_ms: u32) {
    with_surfaces_surface_tree(root, |_, states| {
        let (current_cbs, pending_cbs) = {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let cur = std::mem::take(&mut attrs.current().frame_callbacks);
            let pend = std::mem::take(&mut attrs.pending().frame_callbacks);
            (cur, pend)
        };
        for cb in current_cbs {
            cb.done(now_ms);
        }
        for cb in pending_cbs {
            cb.done(now_ms);
        }
    });
}

#[derive(Clone, Debug)]
pub struct CursorBuffer {
    pub buffer: MemoryRenderBuffer,
    pub hotspot: Point<i32, Physical>,
}

#[derive(Default, Debug)]
pub struct CursorCache {
    // XCURSOR_THEME is fixed for the session. Polarity selects the Catppuccin variant.
    buffers: std::cell::RefCell<AHashMap<CursorKey, CursorBuffer>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CursorKey {
    dark: bool,
    icon: CursorIcon,
    scale_milli: u32,
}

fn named_icon(status: &CursorImageStatus) -> Option<CursorIcon> {
    match status {
        CursorImageStatus::Named(icon) => Some(*icon),
        CursorImageStatus::Surface(_) | CursorImageStatus::Hidden => None,
    }
}

impl CursorCache {
    pub fn resolve(
        &self,
        status: &CursorImageStatus,
        scale: f64,
        dark: bool,
        default: Option<&CursorBuffer>,
    ) -> Option<CursorBuffer> {
        let icon = named_icon(status)?;
        if icon == CursorIcon::Default
            && let Some(buffer) = default
        {
            return Some(buffer.clone());
        }
        let key = CursorKey {
            dark,
            icon,
            scale_milli: (scale.clamp(0.5, 4.0) * 1000.0).round() as u32,
        };
        let mut buffers = self.buffers.try_borrow_mut().ok()?;
        Some(
            buffers
                .entry(key)
                .or_insert_with(|| create_cursor_buffer(scale, dark, icon))
                .clone(),
        )
    }
}

fn cursor_names(icon: &CursorIcon) -> impl Iterator<Item = &str> {
    std::iter::once(icon.name()).chain(icon.alt_names().iter().copied())
}

fn themed_cursor(size: u32, is_dark: bool, icon: CursorIcon) -> Option<CursorBuffer> {
    let name = std::env::var("XCURSOR_THEME").unwrap_or_default();
    let name = if matches!(
        name.as_str(),
        "" | "catppuccin-mocha-light-cursors" | "catppuccin-latte-dark-cursors"
    ) {
        if is_dark {
            "catppuccin-mocha-light-cursors"
        } else {
            "catppuccin-latte-dark-cursors"
        }
    } else {
        &name
    };
    let theme = xcursor::CursorTheme::load(name);
    let user =
        std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/share/icons"));
    let path = cursor_names(&icon)
        .chain(["default", "left_ptr"])
        .find_map(|alias| {
            theme.load_icon(alias).or_else(|| {
                user.iter()
                    .map(std::path::PathBuf::as_path)
                    .chain([std::path::Path::new("/usr/share/icons")])
                    .map(|base| base.join(name).join("cursors").join(alias))
                    .find(|path| path.is_file())
            })
        })?;
    let images = xcursor::parser::parse_xcursor(&std::fs::read(path).ok()?)?;
    let image = images
        .into_iter()
        .filter(|i| {
            (1..=64).contains(&i.width)
                && (1..=64).contains(&i.height)
                && i.xhot < i.width
                && i.yhot < i.height
        })
        .min_by_key(|i| i.size.abs_diff(size))?;
    // Xcursor stores little-endian premultiplied ARGB in file order.
    Some(CursorBuffer {
        buffer: MemoryRenderBuffer::from_slice(
            &image.pixels_rgba,
            Fourcc::Argb8888,
            (image.width as i32, image.height as i32),
            1,
            Transform::Normal,
            None,
        ),
        hotspot: (image.xhot as i32, image.yhot as i32).into(),
    })
}

pub fn create_default_cursor_buffer(scale: f64, is_dark: bool) -> CursorBuffer {
    create_cursor_buffer(scale, is_dark, CursorIcon::Default)
}

/// Resolve once per output scale. Keep the built-in arrow for minimal systems.
#[must_use]
fn create_cursor_buffer(scale: f64, is_dark: bool, icon: CursorIcon) -> CursorBuffer {
    let size = std::env::var("XCURSOR_SIZE")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(24);
    let dim = (f64::from(size) * scale.clamp(1.0, 2.5))
        .round()
        .clamp(8.0, 64.0) as i32;
    if let Some(cursor) = themed_cursor(dim as u32, is_dark, icon) {
        return cursor;
    }
    let len = usize::try_from(dim.saturating_mul(dim).saturating_mul(4)).unwrap_or(24 * 24 * 4);
    let mut pixels = vec![0_u8; len];

    let max_h = f64::from(dim) * 0.78;
    for y in 0..dim {
        let fy = f64::from(y);
        if fy > max_h {
            continue;
        }
        for x in 0..dim {
            let fx = f64::from(x);
            // Classic left-top pointer arrow silhouette + stem
            let in_head = fx >= 0.0 && fy >= fx && fx <= fy * 0.68 && fy <= max_h * 0.78;
            let in_tail = fy > max_h * 0.52
                && fy <= max_h
                && fx >= (fy - max_h * 0.52) * 0.45 + f64::from(dim) * 0.14
                && fx <= (fy - max_h * 0.52) * 0.45 + f64::from(dim) * 0.28;

            if !(in_head || in_tail) {
                continue;
            }

            let is_outline = x == 0
                || y == 0
                || (in_head && ((fx - fy * 0.68).abs() < 1.35 || (fy - max_h * 0.78).abs() < 1.35))
                || (in_tail
                    && ((fy - max_h).abs() < 1.35
                        || (fx - ((fy - max_h * 0.52) * 0.45 + f64::from(dim) * 0.14)).abs()
                            < 1.25
                        || (fx - ((fy - max_h * 0.52) * 0.45 + f64::from(dim) * 0.28)).abs()
                            < 1.25));

            // Little-endian `Argb8888` bytes: `[B, G, R, A]` premultiplied
            let [b, g, r, a] = if is_outline {
                [18_u8, 18, 22, 255]
            } else {
                [248_u8, 248, 252, 255]
            };

            let idx = usize::try_from((y * dim + x) * 4).unwrap_or(0);
            if let Some(px) = pixels.get_mut(idx..idx + 4) {
                px.copy_from_slice(&[b, g, r, a]);
            }
        }
    }

    CursorBuffer {
        hotspot: Point::default(),
        buffer: MemoryRenderBuffer::from_slice(
            &pixels,
            Fourcc::Argb8888,
            (dim, dim),
            1,
            Transform::Normal,
            None,
        ),
    }
}

/// Default presentation feedback flags when no hardware clock metadata is present.
pub const fn fallback_presentation_flags() -> wp_presentation_feedback::Kind {
    wp_presentation_feedback::Kind::Vsync
}

/// Reads the client-committed `xdg_surface.set_window_geometry` rect if present.
#[must_use]
pub fn window_geometry_rect(wl_surface: &WlSurface) -> Option<Rectangle<i32, Logical>> {
    compositor::with_states(wl_surface, |states| {
        states
            .cached_state
            .get::<SurfaceCachedState>()
            .current()
            .geometry
    })
}

/// Returns the client-committed `xdg_surface.set_window_geometry` origin offset `(x, y)` (or `(0, 0)`).
#[must_use]
pub fn window_geometry_offset(wl_surface: &WlSurface) -> Point<i32, Logical> {
    window_geometry_rect(wl_surface)
        .map(|rect| rect.loc)
        .unwrap_or_default()
}

/// Helper keeping `OutputRuntime` scratch vectors cleanly initialized.
pub fn init_output_scratch() -> (
    Vec<SooprRenderElement<GlesRenderer>>,
    Vec<PositionedWindow<WindowId>>,
) {
    (Vec::with_capacity(64), Vec::with_capacity(24))
}

#[expect(
    dead_code,
    reason = "Type alias reserved for multi-output damage diagnostics"
)]
pub type OutputRenderRef<'a> = &'a OutputRuntime;

#[cfg(test)]
mod cursor_tests {
    use super::{CursorIcon, CursorImageStatus, WlSurface, cursor_names, named_icon};
    use smithay::reexports::wayland_server::{
        Client, DataInit, Dispatch, Display, DisplayHandle, protocol::wl_surface,
    };
    struct TestServer;
    impl Dispatch<WlSurface, ()> for TestServer {
        fn request(
            _: &mut Self,
            _: &Client,
            _: &WlSurface,
            _: wl_surface::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
        }
    }

    #[test]
    fn cursor_names_and_client_surfaces() -> Result<(), String> {
        for (icon, alias) in [
            (CursorIcon::Pointer, "hand2"),
            (CursorIcon::Text, "xterm"),
            (CursorIcon::EwResize, "ew-resize"),
            (CursorIcon::NwseResize, "nwse-resize"),
        ] {
            assert!(cursor_names(&icon).any(|name| name == alias), "{alias}");
            assert_eq!(named_icon(&CursorImageStatus::Named(icon)), Some(icon));
        }
        let display = Display::<TestServer>::new().map_err(|e| e.to_string())?;
        let mut handle = display.handle();
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
        let client = handle
            .insert_client(socket, std::sync::Arc::new(()))
            .map_err(|e| e.to_string())?;
        let surface = client
            .create_resource::<WlSurface, _, TestServer>(&handle, 1, ())
            .map_err(|e| e.to_string())?;
        assert_eq!(named_icon(&CursorImageStatus::Surface(surface)), None);
        assert_eq!(named_icon(&CursorImageStatus::Hidden), None);
        Ok(())
    }
}
