pub mod blur;
pub mod border;
pub mod native;
pub mod night_light;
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
                utils::{CropRenderElement, RescaleRenderElement},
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
    id::{OutputId, WindowId},
    layout::{PositionedWindow, WindowPlacement},
    rules::{BlurMode, DynamicRuleOverrides, RuleEngine},
};

use crate::{
    protocols::{
        compositor::resolve_surface_blur_region,
        layer::{
            TrackedLayerSurface, main_layer_surface_logical_rect, panel_namespace,
            render_element_from_fast_shm_layer, surface_has_standard_or_fast_buffer,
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
            ClippedInner, ClippedSurfaceElement, ClosingSnapshotElement, SurfaceClip,
            capture_surface_snapshot,
        },
        shaders::{CompiledShaders, GlesRenderBackend},
        shadow::{ShadowElement, ShadowParams},
    },
    state::{
        AnchoredEffects, BarEffects, BarMotion, BarSurface, ClosingAnimation, ClosingLayer,
        CoreState, HEADER_HEIGHT, HeaderAction, OutputRuntime, State, WindowCore,
        WindowVisualState, header_buttons,
    },
};

smithay::backend::renderer::element::render_elements! {
    pub SooprRenderElement<R> where R: GlesRenderBackend;
    Surface = WaylandSurfaceRenderElement<R>,
    RescaledSurface = RescaleRenderElement<WaylandSurfaceRenderElement<R>>,
    Clipped = ClippedSurfaceElement<R>,
    Framed = CropRenderElement<ClippedSurfaceElement<R>>,
    Cropped = CropRenderElement<ClippedInner<R>>,
    Header = native::HeaderElement<R>,
    CroppedClosing = CropRenderElement<ClosingSnapshotElement>,
    Border = BorderElement,
    Shadow = ShadowElement,
    XrayBlur = XrayBlurElement,
    NightLight = night_light::NightLight,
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
            Self::Framed(el) => f.debug_tuple("Framed").field(el).finish(),
            Self::Cropped(el) => f.debug_tuple("Cropped").field(el).finish(),
            Self::Header(el) => f.debug_tuple("Header").field(el).finish(),
            Self::CroppedClosing(el) => f.debug_tuple("CroppedClosing").field(el).finish(),
            Self::Border(el) => f.debug_tuple("Border").field(el).finish(),
            Self::Shadow(el) => f.debug_tuple("Shadow").field(el).finish(),
            Self::XrayBlur(el) => f.debug_tuple("XrayBlur").field(el).finish(),
            Self::NightLight(el) => f.debug_tuple("NightLight").field(el).finish(),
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

    let scale = rt.output.current_scale().fractional_scale();
    core.capture
        .cursors
        .configure(core.config.theme.cursor_size, &core.active_theme);
    let cursor =
        core.capture
            .cursors
            .resolve(&core.cursor_status, scale, core.active_theme.is_dark, None);
    let mut sink = VecElementSink(&mut scratch);
    let scene_state = build_output_render_elements_generic(
        renderer,
        core,
        output_id,
        true,
        false,
        cursor.as_ref(),
        &mut sink,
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

#[derive(Debug, PartialEq)]
struct HeaderStyle {
    width: i32,
    controls_width: f64,
    scale: f64,
    radius: f64,
    hover: Option<HeaderAction>,
    maximized: bool,
    surface: native::Surface,
}

#[derive(Debug)]
pub struct HeaderBuffer {
    style: HeaderStyle,
    title: String,
    buffer: native::Sprite,
}

impl HeaderBuffer {
    fn new(style: HeaderStyle, title: &str) -> Option<Self> {
        let (pixels, size) = header_paint::draw(&style, title)?;
        let buffer = native::Sprite::new(&pixels, size);
        Some(Self {
            style,
            title: title.to_owned(),
            buffer,
        })
    }
}

/// Right half is clipped by the output, giving a rounded tab flush with the edge.
pub struct EdgePaint {
    surface: native::Surface,
    buffer: MemoryRenderBuffer,
}

impl EdgePaint {
    fn new(surface: native::Surface) -> Self {
        // Supersample the capsule and two round-ended chevron strokes.
        let mut pixels = Vec::with_capacity(48 * 128 * 4);
        let [r, g, b] = surface.bg;
        let [ir, ig, ib] = surface.ink;
        for y in 0..128 {
            for x in 0..48 {
                let x = (f64::from(x) + 0.5) / 2.;
                let y = ((f64::from(y) + 0.5) / 2. - 32.).abs();
                let distance = (24. - x).hypot((y - 8.).max(0.));
                let mask = (0.5 + 2. * (24. - distance)).clamp(0., 1.);
                let t = ((x - 9. + y) * 0.5).clamp(0., 5.);
                let stroke = (0.5 + 2. * (0.9 - (x - 9. - t).hypot(y - t))).clamp(0., 1.);
                let alpha = surface.alpha * mask * (1. - stroke);
                let channel =
                    |bg: f64, ink: f64| ((ink * stroke + bg * alpha) * 255.).round() as u8;
                pixels.extend_from_slice(&[
                    channel(b, ib),
                    channel(g, ig),
                    channel(r, ir),
                    ((stroke + alpha) * 255.).round() as u8,
                ]);
            }
        }
        Self {
            surface,
            buffer: MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                (48, 128),
                2,
                Transform::Normal,
                None,
            ),
        }
    }
}

/// Rasterize a small premultiplied ARGB strip with the system font stack. No
/// Cairo/Pango handles outlive this call or cross into the renderer.
mod header_paint {
    use super::{HEADER_HEIGHT, HeaderAction, HeaderStyle, header_buttons};
    use std::{
        f64::consts::{PI, TAU},
        ffi::{c_char, c_void},
    };

    pub(super) type Handle = *mut c_void;

    #[link(name = "cairo")]
    unsafe extern "C" {
        pub(super) fn cairo_image_surface_create_for_data(
            data: *mut u8,
            format: i32,
            width: i32,
            height: i32,
            stride: i32,
        ) -> Handle;
        pub(super) fn cairo_surface_destroy(surface: Handle);
        pub(super) fn cairo_create(surface: Handle) -> Handle;
        pub(super) fn cairo_destroy(cr: Handle);
        pub(super) fn cairo_status(cr: Handle) -> i32;
        pub(super) fn cairo_scale(cr: Handle, x: f64, y: f64);
        pub(super) fn cairo_set_source_rgba(cr: Handle, r: f64, g: f64, b: f64, a: f64);
        pub(super) fn cairo_move_to(cr: Handle, x: f64, y: f64);
        pub(super) fn cairo_line_to(cr: Handle, x: f64, y: f64);
        pub(super) fn cairo_arc(cr: Handle, x: f64, y: f64, radius: f64, start: f64, end: f64);
        pub(super) fn cairo_fill(cr: Handle);
        pub(super) fn cairo_stroke(cr: Handle);
        pub(super) fn cairo_set_line_width(cr: Handle, width: f64);
        pub(super) fn cairo_rectangle(cr: Handle, x: f64, y: f64, width: f64, height: f64);
        pub(super) fn cairo_set_line_cap(cr: Handle, cap: i32);
        pub(super) fn cairo_set_line_join(cr: Handle, join: i32);
        pub(super) fn cairo_close_path(cr: Handle);
    }

    #[link(name = "pangocairo-1.0")]
    #[link(name = "pango-1.0")]
    #[link(name = "gobject-2.0")]
    unsafe extern "C" {
        pub(super) fn pango_cairo_create_layout(cr: Handle) -> Handle;
        pub(super) fn pango_cairo_show_layout(cr: Handle, layout: Handle);
        pub(super) fn pango_font_description_from_string(name: *const c_char) -> Handle;
        pub(super) fn pango_font_description_free(font: Handle);
        pub(super) fn pango_layout_set_font_description(layout: Handle, font: Handle);
        pub(super) fn pango_layout_set_text(layout: Handle, text: *const c_char, len: i32);
        pub(super) fn pango_layout_set_width(layout: Handle, width: i32);
        pub(super) fn pango_layout_set_ellipsize(layout: Handle, mode: i32);
        pub(super) fn pango_layout_set_single_paragraph_mode(layout: Handle, single: i32);
        pub(super) fn pango_layout_get_pixel_size(
            layout: Handle,
            width: *mut i32,
            height: *mut i32,
        );
        pub(super) fn g_object_unref(object: Handle);
    }

    pub(super) fn draw(style: &HeaderStyle, title: &str) -> Option<(Vec<u8>, (i32, i32))> {
        let w = f64::from(style.width);
        let h = f64::from(HEADER_HEIGHT);
        let width = (w * style.scale).ceil() as i32;
        let height = (h * style.scale).ceil() as i32;
        if !(1..=32767).contains(&width) || !(1..=256).contains(&height) || w <= 0. {
            return None;
        }
        let stride = width * 4;
        let mut pixels = vec![0_u8; usize::try_from(stride * height).ok()?];
        let r = style.radius.min(w / 2.).clamp(0., h);
        let [fr, fg, fb] = style.surface.ink;
        let text_len = title
            .char_indices()
            .nth(128)
            .map_or(title.len(), |(end, _)| end);
        let text_len = i32::try_from(text_len).ok()?;
        // SAFETY: ARGB32 has four bytes per pixel. Dimensions above bound the stride
        // and allocation. Cairo returns error objects on failure. It has exclusive
        // access to pixels until both references are destroyed. Pango copies the
        // explicit-length UTF-8 and font description. All handles are released here.
        let status = unsafe {
            const ARGB32: i32 = 0;
            let surface = cairo_image_surface_create_for_data(
                pixels.as_mut_ptr(),
                ARGB32,
                width,
                height,
                stride,
            );
            let cr = cairo_create(surface);
            cairo_scale(cr, f64::from(width) / w, f64::from(height) / h);
            let [br, bg, bb] = style.surface.bg;
            cairo_set_source_rgba(cr, br, bg, bb, style.surface.alpha);
            cairo_move_to(cr, 0., h);
            cairo_arc(cr, r, r, r, PI, 1.5 * PI);
            cairo_arc(cr, w - r, r, r, 1.5 * PI, TAU);
            cairo_line_to(cr, w, h);
            cairo_fill(cr);
            cairo_set_source_rgba(cr, fr, fg, fb, 0.16);
            cairo_rectangle(cr, 0., h - 1., w, 1.);
            cairo_fill(cr);

            let buttons = header_buttons(style.controls_width);
            let [(.., left), ..] = buttons;
            let margin = (r * 0.65).max(11.);
            if left > margin + 28. {
                let layout = pango_cairo_create_layout(cr);
                let font = pango_font_description_from_string(c"Inter Medium 12px".as_ptr());
                pango_layout_set_font_description(layout, font);
                pango_font_description_free(font);
                pango_layout_set_text(layout, title.as_ptr().cast(), text_len);
                pango_layout_set_single_paragraph_mode(layout, 1);
                pango_layout_set_width(layout, ((left - margin - 17.) * 1024.) as i32);
                const ELLIPSIZE_END: i32 = 3;
                pango_layout_set_ellipsize(layout, ELLIPSIZE_END);
                let mut text_height = 0;
                pango_layout_get_pixel_size(layout, std::ptr::null_mut(), &mut text_height);
                cairo_move_to(cr, margin, (h - f64::from(text_height)) * 0.5);
                cairo_set_source_rgba(cr, fr, fg, fb, 0.94);
                pango_cairo_show_layout(cr, layout);
                g_object_unref(layout);
            }
            for (action, x) in buttons {
                let y = h / 2.;
                let hover = style.hover == Some(action);
                let close = hover && action == HeaderAction::Close;
                if close {
                    cairo_set_source_rgba(cr, 0.91, 0.25, 0.32, 0.95);
                } else {
                    cairo_set_source_rgba(cr, fr, fg, fb, if hover { 0.28 } else { 0.11 });
                }
                cairo_move_to(cr, x, y);
                cairo_arc(
                    cr,
                    x,
                    y,
                    crate::state::header_button_radius(style.controls_width),
                    0.,
                    TAU,
                );
                cairo_fill(cr);
                let [r, g, b] = if close { [1.; 3] } else { style.surface.ink };
                cairo_set_source_rgba(cr, r, g, b, 0.96);
                cairo_set_line_width(cr, 1.65);
                cairo_set_line_cap(cr, 1); // CAIRO_LINE_CAP_ROUND
                cairo_set_line_join(cr, 1); // CAIRO_LINE_JOIN_ROUND
                match action {
                    HeaderAction::Minimize => {
                        cairo_move_to(cr, x - 4.7, y + 2.);
                        cairo_line_to(cr, x + 4.7, y + 2.);
                    }
                    HeaderAction::ToggleMaximize => {
                        let (left, top, right, bottom) = if style.maximized {
                            // Only the visible edges of the rear square.
                            cairo_move_to(cr, x - 1.8, y - 2.8);
                            cairo_arc(cr, x - 0.3, y - 3.5, 1.5, PI, 1.5 * PI);
                            cairo_arc(cr, x + 3.5, y - 3.5, 1.5, 1.5 * PI, TAU);
                            cairo_arc(cr, x + 3.5, y + 0.3, 1.5, 0., 0.5 * PI);
                            cairo_line_to(cr, x + 2.8, y + 1.8);
                            (x - 5., y - 1.8, x + 1.8, y + 5.)
                        } else {
                            (x - 4.5, y - 4.5, x + 4.5, y + 4.5)
                        };
                        let r = 1.5;
                        cairo_move_to(cr, left, top + r);
                        cairo_arc(cr, left + r, top + r, r, PI, 1.5 * PI);
                        cairo_arc(cr, right - r, top + r, r, 1.5 * PI, TAU);
                        cairo_arc(cr, right - r, bottom - r, r, 0., 0.5 * PI);
                        cairo_arc(cr, left + r, bottom - r, r, 0.5 * PI, PI);
                        cairo_close_path(cr);
                    }
                    HeaderAction::Close => {
                        cairo_move_to(cr, x - 4., y - 4.);
                        cairo_line_to(cr, x + 4., y + 4.);
                        cairo_move_to(cr, x + 4., y - 4.);
                        cairo_line_to(cr, x - 4., y + 4.);
                    }
                    HeaderAction::Drag => {}
                }
                cairo_stroke(cr);
            }
            let status = cairo_status(cr);
            cairo_destroy(cr);
            cairo_surface_destroy(surface);
            status
        };
        (status == 0).then_some((pixels, (width, height)))
    }
}

#[derive(Default)]
pub struct PreviewVisual {
    outline: border::CachedBorderVisual,
    blur: CachedBlurElementIds,
    tint: smithay::backend::renderer::element::solid::SolidColorBuffer,
}

impl PreviewVisual {
    fn draw<R: GlesRenderBackend>(
        &mut self,
        mut rect: LogicalRect,
        ctx: &SceneRenderCtx,
        sink: &mut impl ElementSink<SooprRenderElement<R>>,
    ) {
        rect.x -= ctx.output_loc.x;
        rect.y -= ctx.output_loc.y;
        let frame = frame_geometry(
            rect,
            0,
            Point::default(),
            (rect.width, rect.height),
            ctx.scale,
        );
        let border = (2. * ctx.frac_scale).round() / ctx.frac_scale;
        let corners = frame.corners(ctx.default_corner_radius, border, ctx.frac_scale);
        let accent = ctx.sampled_theme.active_border_start;
        if let Some(sh) = &ctx.shaders {
            let mut params = BorderParams::compute(
                corners.outer,
                border,
                corners.outer_radius,
                ctx.border_angle_deg,
                accent,
                ctx.sampled_theme.active_border_end,
                0.85,
                ctx.frac_scale,
            );
            let [r, g, b, _] = accent;
            params.fill = [r * 0.16, g * 0.16, b * 0.16, 0.16];
            sink.push(SooprRenderElement::from(self.outline.build_element(
                &ctx.ctx_id,
                &sh.border,
                params,
            )));
        } else {
            let [r, g, b, _] = accent;
            self.tint.update(
                (rect.width.round() as i32, rect.height.round() as i32),
                [r * 0.16, g * 0.16, b * 0.16, 0.16],
            );
            sink.push(SooprRenderElement::from(
                SolidColorRenderElement::from_buffer(
                    &self.tint,
                    frame.bounds.loc,
                    ctx.scale,
                    1.,
                    Kind::Unspecified,
                ),
            ));
        }
        // Reuse the cached wallpaper, even when the drag itself damages every frame.
        if ctx.blur_cfg.enabled {
            push_full_box_blur(
                BlurMode::Xray,
                &mut self.blur,
                frame.bounds,
                corners.clip.radius,
                0.42,
                None,
                ctx,
                sink,
            );
        }
    }
}

struct SceneRenderCtx {
    // Scene construction is front to back. Defer the common capture until
    // all Waybar, island and attached popup tints have been emitted.
    bar_blur: std::cell::RefCell<Option<LiveBlurElement>>,
    bar_mode: BlurMode,
    desktop_alpha: f32,
    output_id: OutputId,
    bar_open: Duration,
    bar_rect: LogicalRect,
    surface: native::Surface,
    pointer: Point<f64, Logical>,
    bar_retract: bool,
    header_hover: Option<(WindowId, HeaderAction)>,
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
    strict_damage: bool,
    live_generation: CommitCounter,
    xray_policy: XrayRebuildPolicy,
    xray_available: bool,
    xray_commit: CommitCounter,
    sampled_theme: ThemeAnimPalette,
    theme_anim_running: bool,
    dynamic_accent: bool,
    shaders: Option<CompiledShaders>,
    pyramid: Option<Arc<PyramidGpuHandles>>,
}

impl SceneRenderCtx {
    // Smithay snaps layer location and size separately. Rounding their
    // logical sum instead can overlap or skip a row at fractional scales.
    fn bar_bottom(&self) -> f64 {
        snapped_bar_bottom(self.bar_rect, self.output_loc.y, self.frac_scale)
    }

    fn bar_attachment(&self) -> ([f32; 4], bool) {
        (
            self.surface.bar_pixel(),
            self.bar_rect.height > self.bar_rect.width,
        )
    }

    fn bar_right(&self) -> f64 {
        crate::shell::osd::snapped_edge(
            self.bar_rect.x,
            self.bar_rect.width,
            self.output_loc.x,
            self.frac_scale,
        )
    }

    fn snap_attachment(&self, rect: &mut LogicalRect) {
        if self.bar_rect.height > self.bar_rect.width {
            rect.x = self.bar_right();
        } else {
            rect.y = self.bar_bottom();
        }
    }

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
    let wall = core.clock.now();
    let now = core.clock.animation_now();
    ClosingAnimation::prune(&mut core.closing_windows, now);
    let mut any_anim_active = !core.theme_anim.is_complete_at(now);
    let mut sampled_theme = core.theme_anim.tick(now);
    // A sampled accent changes only compositor-owned highlights. It never
    // starts an animation clock or invalidates blur / toolkit themes.
    if let Some([r, g, b]) = core.wallpaper_accent {
        sampled_theme.active_border_start = [r, g, b, 255].map(|v| f32::from(v) / 255.);
        sampled_theme.active_border_end = sampled_theme.active_border_start;
    }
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
    let (mut overlay_layers, top_layers, bottom_layers, background_layers, bar_rect) = {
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
        let zone = map.non_exclusive_zone();
        drop(map);
        // A mapped layer wins during panel reloads. Read the main surface
        // only, so opening a tooltip cannot move the island.
        let bar = tp
            .iter()
            .chain(&ov)
            .chain(&bt)
            .filter(|(layer, _)| {
                panel_namespace(layer.namespace()) == "waybar"
                    && layer.alive()
                    && surface_has_standard_or_fast_buffer(layer.wl_surface())
            })
            .map(|(layer, _)| main_layer_surface_logical_rect(&output_handle, layer))
            .find(|r| r.width > 0. && r.height > 0.)
            .unwrap_or_else(|| {
                reserved_bar(
                    output_handle.current_location(),
                    zone,
                    core.config.appearance.bar_position,
                )
            });
        (ov, tp, bt, bg, bar)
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

    let shell_active = core
        .layout
        .focused_output
        .or_else(|| core.layout.monitors.keys().next().copied())
        == Some(output_id);
    if !shell_active && core.dock.output == Some(output_id) {
        core.dock = Default::default();
        core.native.clear_preview();
    }
    let shell_mode = core.active_workspace_id().map_or_else(
        || core.default_workspace_mode(),
        |ws| core.workspace_mode(ws),
    );
    let Some(out_rt) = core.outputs.get_mut(output_id) else {
        return DirectScanoutSceneState::default();
    };

    if !out_rt.dpms_on {
        if !for_capture {
            out_rt.has_active_animations = false;
        }
        return DirectScanoutSceneState::default();
    }

    // Output-only filter. Keep screen capture colors independent of the display.
    let night = core.config.night_light;
    if night.active() && !for_capture {
        sink.push(SooprRenderElement::from(
            core.night_light
                .element(output_phys_geo, night.temperature_k),
        ));
    }

    // Keep pointer input in logical space. Only the sprite changes size.
    let mut visual_scale = 1.;
    let mut base = soopr_config::schema::DEFAULT_CURSOR_SIZE;
    if include_cursor
        && pointer_on_this_output
        && !session_is_locked
        && !matches!(core.cursor_status, CursorImageStatus::Hidden)
        && core.shake.needs_redraw(wall)
    {
        base = if let CursorImageStatus::Surface(surface) = &core.cursor_status {
            // A client can supply a different nominal size from XCURSOR_SIZE.
            let size = smithay::desktop::utils::bbox_from_surface_tree(surface, (0, 0)).size;
            size.w.max(size.h).max(1) as u32
        } else {
            cursor_size(core.config.theme.cursor_size).clamp(1, 128)
        };
        visual_scale =
            core.shake
                .cursor_visual_scale(wall, base, core.config.input.shake_cursor_max_size);
        any_anim_active |= base < core.config.input.shake_cursor_max_size;
    }
    let enlarged = visual_scale > 1.;
    let kind = if enlarged {
        let _ = renderer.upscale_filter(smithay::backend::renderer::TextureFilter::Linear);
        Kind::Unspecified
    } else {
        Kind::Cursor
    };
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
                    (pointer_loc - output_loc - hotspot.to_f64().upscale(visual_scale))
                        .to_physical_precise_round(scale);
                let cursor_elems: Vec<WaylandSurfaceRenderElement<R>> =
                    render_elements_from_surface_tree(
                        renderer,
                        cursor_surf,
                        cursor_phys,
                        scale,
                        1.0,
                        kind,
                    );
                for el in cursor_elems {
                    if enlarged {
                        sink.push(SooprRenderElement::RescaledSurface(
                            RescaleRenderElement::from_element(el, cursor_phys, visual_scale),
                        ));
                    } else {
                        sink.push(SooprRenderElement::Surface(el));
                    }
                }
            }
            CursorImageStatus::Named(icon) if pointer_on_this_output => {
                let large =
                    enlarged.then(|| core.capture.cursors.large(*icon, core.active_theme.is_dark));
                if let Some(cursor_buf) = large.as_ref().or(named_cursor_buffer) {
                    let (size, hotspot) = if enlarged {
                        cursor_geometry(
                            cursor_buf.source_size,
                            cursor_buf.source_hotspot,
                            (visual_scale * f64::from(base)).round() as u32,
                            frac_scale,
                        )
                    } else {
                        (cursor_buf.logical_size, cursor_buf.hotspot)
                    };
                    let cursor_phys: Point<i32, Physical> =
                        (pointer_loc - output_loc).to_physical_precise_round(scale);
                    if let Ok(mem_elem) = MemoryRenderBufferRenderElement::from_buffer(
                        renderer,
                        (cursor_phys - hotspot).to_f64(),
                        &cursor_buf.buffer,
                        Some(1.0),
                        Some(Rectangle::from_size(cursor_buf.source_size.to_f64())),
                        Some(size),
                        kind,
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
        core.edge = Default::default();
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
    let slide = crate::workspace::WorkspaceSlide::sample(
        &mut out_rt.workspace_anim,
        now,
        f64::from(output_phys_size.w) / frac_scale,
    );
    let sliding = out_rt.workspace_anim.is_some();
    any_anim_active |= sliding;

    let current_dim_alpha = out_rt.special_dim_anim.tick(now).clamp(0.0, 0.95);
    if !out_rt.special_dim_anim.is_complete_at(now) {
        any_anim_active = true;
    }

    core.layout
        .visible_windows_for_output_into(output_id, &mut out_rt.windows_scratch);
    let tiers =
        crate::workspace::prepare_scene(&core.layout, &core.windows, &mut out_rt.windows_scratch);
    out_rt.outgoing_windows_scratch.clear();

    let has_fullscreen = tiers.workspace.iter().any(|w| {
        !w.is_in_special_workspace && matches!(w.placement, WindowPlacement::Fullscreen { .. })
    });

    let perf = &core.config.performance;
    out_rt
        .blur_state
        .prepare(core.performance.factor, perf.blur_cache_enabled);
    // Rebuild cached Xray wallpaper blur only when background changed or invalid (0 FBOs/frame otherwise).
    let (xray_policy, pyramid) = if blur_cfg.enabled {
        let mut policy = XrayRebuildPolicy::Disable;
        if let Some(ref sh) = shaders {
            policy = out_rt.blur_state.maybe_rebuild_xray(
                renderer,
                &sh.kawase_raw,
                &background_layers,
                crate::state::theme_to_anim_palette(
                    &core.active_theme,
                    core.config.background_color,
                )
                .backdrop,
                &blur_cfg,
                mode_size,
                output_transform,
                scale,
                wall,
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

    let mut ctx = SceneRenderCtx {
        bar_blur: Default::default(),
        bar_mode: core
            .rules
            .evaluate_layer("waybar")
            .blur
            .unwrap_or(BlurMode::Live),
        desktop_alpha: 1.,
        output_id,
        bar_rect,
        pointer: pointer_loc,
        bar_open: BarMotion::Open.duration(&core.config.animations),
        bar_retract: !BarMotion::Retract
            .duration(&core.config.animations)
            .is_zero(),
        surface: native::Surface::new(
            &core.active_theme,
            &core.config.theme,
            core.performance.liquid_level(&core.config),
        ),
        header_hover: core.header_hover,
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
        strict_damage: perf.strict_damage_tracking,
        live_generation: out_rt.blur_state.live_generation,
        xray_policy,
        xray_available,
        xray_commit,
        sampled_theme,
        theme_anim_running,
        dynamic_accent: core.wallpaper_accent.is_some(),
        shaders,
        pyramid,
    };

    // 2. Drag-and-drop icon surface (when active — occludes fullscreen direct scanout).
    let mut non_cursor_occluder_above = night.active();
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

    macro_rules! render_popups {
        ($items:expr) => {
            if !$items.is_empty() {
                non_cursor_occluder_above = true;
                for special in [true, false] {
                    let (offset, alpha) = ((0., 0.), 1.);
                    push_group_popups(
                        renderer,
                        &core.windows,
                        &mut core.popup_blur_ids,
                        $items,
                        special,
                        offset,
                        alpha,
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
                        $items,
                        special,
                        true,
                        offset,
                        alpha,
                        false,
                        &mut any_anim_active,
                        &ctx,
                        sink,
                    );
                }
            }
        };
    }

    // Elements are emitted front to back. A launcher is output-local and
    // outlives a workspace switch for the duration of its closing snapshot.
    let launcher = ClosingLayer::Launcher(output_id);
    let mut coverage = 0_f32;
    let launcher_index = overlay_layers.iter().position(|(layer, _)| {
        layer.namespace() == "soopr-launcher"
            && layer.alive()
            && surface_has_standard_or_fast_buffer(layer.wl_surface())
    });
    if let Some(index) = launcher_index {
        let (layer, origin) = overlay_layers.remove(index);
        let surface = layer.wl_surface();
        for (popup, loc) in PopupManager::popups_for_surface(surface)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            if popup.alive() {
                push_popup(
                    renderer,
                    popup.wl_surface(),
                    (origin + loc - popup.geometry().loc).to_f64(),
                    1.,
                    &mut core.popup_blur_ids,
                    &ctx,
                    sink,
                );
            }
        }
        // Reopening mid-fade replaces the snapshot at the same coverage.
        // Drawing both would darken the backdrop and flash the desktop.
        let mut initial_alpha = 0_f32;
        if !core.bar_surfaces.contains_key(&surface.id()) {
            core.closing_windows.retain(|closing| {
                if closing.frame.layer == launcher && closing.frame.context_id == ctx.ctx_id {
                    initial_alpha = initial_alpha.max(closing.track.opacity.value_at(now));
                    false
                } else {
                    true
                }
            });
        }
        if let Some((active, alpha)) = push_bar_surface(
            renderer,
            surface,
            origin.to_f64(),
            &mut core.bar_surfaces,
            BarStyle {
                is_layer: true,
                launcher: true,
                initial_alpha,
                center: None,
                blur: BlurMode::Live,
                radius: 0.,
                ignore_alpha: 0.,
            },
            &ctx,
            sink,
        ) {
            any_anim_active |= active;
            coverage = alpha;
        }
        non_cursor_occluder_above = true;
    }
    for closing in &core.closing_windows {
        if closing.frame.layer == launcher && closing.frame.context_id == ctx.ctx_id {
            coverage = coverage.max(closing.track.opacity.value_at(now));
        }
    }
    push_closing_windows(
        renderer,
        &mut core.closing_windows,
        launcher,
        (0., 0.),
        &mut any_anim_active,
        &ctx,
        sink,
    );
    non_cursor_occluder_above |= coverage > 0.;
    ctx.desktop_alpha = 1. - coverage.clamp(0., 1.);

    if shell_active && let Some(monitor) = core.layout.monitors.get(&output_id) {
        use crate::shell::dock;
        let area = monitor.non_exclusive_rect.unwrap_or(monitor.logical_rect);
        let level = core.performance.liquid_level(&core.config);
        let cfg = &core.config.dock;
        if core.dock.output != Some(output_id) || !tiers.overlays.is_empty() || !cfg.active() {
            core.dock = Default::default();
        }
        if cfg.active() && tiers.overlays.is_empty() {
            core.dock.output = Some(output_id);
        }
        if core.dock.output.is_some() && !core.dock.dormant(cfg, shell_mode, area, pointer_loc.y) {
            let targets = dock::targets(&core.windows, &core.minimized, core.focused_window);
            let pointer =
                if coverage > 0. || core.pointer.is_grabbed() || core.keyboard.is_grabbed() {
                    (f64::NEG_INFINITY, f64::NEG_INFINITY)
                } else {
                    (pointer_loc.x, pointer_loc.y)
                };
            let scene = dock::Scene {
                area,
                cfg,
                mode: shell_mode,
                level,
                animate: core.config.animations.enabled,
                pointer,
                wall,
                now,
            };
            let previews = launcher_index.is_none()
                && coverage == 0.
                && !core.pointer.is_grabbed()
                && !core.keyboard.is_grabbed()
                && !overlay_layers.iter().chain(&top_layers).any(|(layer, _)| {
                    (crate::protocols::xdg::is_search_panel(layer.namespace())
                        || layer.namespace() == "soopr-launcher")
                        && layer.alive()
                        && surface_has_standard_or_fast_buffer(layer.wl_surface())
                })
                && !tiers.workspace.iter().chain(tiers.popups).any(|item| {
                    (item.is_focused
                        && matches!(item.placement, WindowPlacement::Fullscreen { .. }))
                        || core
                            .windows
                            .get(item.window)
                            .is_some_and(|win| crate::protocols::xdg::is_search_panel(&win.app_id))
                });
            any_anim_active |= core.dock.update_running(
                scene,
                targets,
                tiers
                    .workspace
                    .iter()
                    .chain(tiers.popups)
                    .map(|w| w.render_rect),
                previews.then(|| core.layout.output_working_area(output_id).unwrap_or(area)),
            );
            core.dock.preview.arm(&core.loop_handle, output_id, wall);
            if let Some(frame) = &core.dock.frame {
                core.icons.sync(&frame.icons, &core.loop_handle);
            }
        }
        // Keep transient feedback out of subsequent screenshots.
        let pill = core
            .osd
            .pill
            .as_ref()
            .filter(|_| !for_capture)
            .and_then(|p| {
                let output = LogicalRect::new(
                    ctx.output_loc.x,
                    ctx.output_loc.y,
                    f64::from(ctx.output_phys_geo.size.w) / ctx.frac_scale,
                    f64::from(ctx.output_phys_geo.size.h) / ctx.frac_scale,
                );
                let frame = p.frame(wall, ctx.bar_rect, output, ctx.frac_scale);
                any_anim_active |= frame.needs_redraw;
                frame.island.map(|island| (&p.message, island))
            });
        let before = sink.len();
        core.native.draw(
            renderer,
            native::Content {
                surface: ctx.surface,
                frame: core.dock.frame.as_ref(),
                preview: native::PreviewContent {
                    state: &core.dock.preview,
                    windows: &core.windows,
                    layout: &core.layout,
                    minimized: &core.minimized,
                    workspace: active_special_ws.unwrap_or(monitor.active_workspace),
                },
                icons: &core.icons,
                pill,
            },
            &ctx,
            sink,
        );
        non_cursor_occluder_above |= sink.len() > before;
    }

    if core.edge.output == Some(output_id) {
        let edge = &mut core.edge;
        edge.shown &= tiers.overlays.is_empty() && coverage == 0.;
        let duration = if core.config.animations.enabled {
            Duration::from_millis(180)
        } else {
            Duration::ZERO
        };
        let (progress, moving) = edge.reveal.sample(edge.shown, now, duration);
        any_anim_active |= moving;
        edge.width = f64::from(progress) * 24.;
        if !moving && !edge.shown {
            edge.output = None;
            edge.paint = None;
        } else if progress > 0. {
            if edge.paint.as_ref().is_none_or(|p| p.surface != ctx.surface) {
                edge.paint = Some(EdgePaint::new(ctx.surface));
            }
            let origin = Point::<f64, Logical>::from((
                f64::from(output_phys_size.w) / frac_scale - edge.width,
                edge.center - 32.,
            ));
            if let Some(paint) = edge.paint.as_ref()
                && let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    origin.to_physical(scale),
                    &paint.buffer,
                    Some(ctx.desktop_alpha),
                    None,
                    None,
                    Kind::Unspecified,
                )
            {
                non_cursor_occluder_above = true;
                sink.push(SooprRenderElement::from(element));
                if ctx.surface.alpha < 1. && ctx.blur_cfg.enabled {
                    let rect = Rectangle::new(
                        origin.to_physical_precise_round(scale),
                        Size::<f64, Logical>::from((48., 64.)).to_physical_precise_round(scale),
                    );
                    push_full_box_blur(
                        BlurMode::Live,
                        &mut edge.blur,
                        rect,
                        (24. * frac_scale) as f32,
                        ctx.desktop_alpha,
                        None,
                        &ctx,
                        sink,
                    );
                }
            }
        }
    }

    // Legacy XDG overlays also keep their full geometry during fades.
    render_popups!(tiers.overlays);
    for ws in [active_special_ws, active_regular_ws].into_iter().flatten() {
        push_closing_windows(
            renderer,
            &mut core.closing_windows,
            ClosingLayer::Overlay(ws),
            (0., 0.),
            &mut any_anim_active,
            &ctx,
            sink,
        );
    }
    let mut scanout_state;
    {
        // 3. `Layer::Overlay` surfaces & popups (always above fullscreen, e.g., Fuzzel/OSD).
        let count_before_top_layers = sink.len();
        push_layer_list_elements(
            renderer,
            &overlay_layers,
            &core.rules,
            &mut core.tracked_layers,
            &mut core.bar_surfaces,
            &mut any_anim_active,
            &mut core.popup_blur_ids,
            &ctx,
            false,
            false,
            sink,
        );

        // Overlay snapshots stay above fullscreen during retract, just like the live panel.
        push_closing_windows(
            renderer,
            &mut core.closing_windows,
            ClosingLayer::ControlCenter(output_id),
            (0., 0.),
            &mut any_anim_active,
            &ctx,
            sink,
        );

        // 4. `Layer::Top` surfaces & popups (Waybar hides behind fullscreen windows per `02_WM_SPEC.md` §2.4,
        // while `Exclusive` launchers on `Layer::Top` remain visible above fullscreen).
        push_layer_list_elements(
            renderer,
            &top_layers,
            &core.rules,
            &mut core.tracked_layers,
            &mut core.bar_surfaces,
            &mut any_anim_active,
            &mut core.popup_blur_ids,
            &ctx,
            has_fullscreen,
            false,
            sink,
        );
        if !has_fullscreen {
            push_closing_windows(
                renderer,
                &mut core.closing_windows,
                ClosingLayer::Waybar(output_id),
                (0., 0.),
                &mut any_anim_active,
                &ctx,
                sink,
            );
        }

        if sink.len() > count_before_top_layers {
            non_cursor_occluder_above = true;
        }

        let in_offset = (slide.incoming, 0.);
        let in_alpha = 1.;

        render_popups!(tiers.popups);
        if coverage == 0.
            && let Some(preview) = core.snap_preview.filter(|p| p.output == output_id)
        {
            core.preview_visual.draw(preview.rect, &ctx, sink);
            non_cursor_occluder_above = true;
        }
        // Render-only element, deliberately absent from input hit testing.
        if core.config.appearance.activate_linux_watermark {
            core.native.watermark(renderer, &ctx, sink);
            non_cursor_occluder_above = true;
        }
        let windows = tiers.workspace;
        // An unmapped bar window still belongs above ordinary workspace windows.
        for ws in [active_special_ws, active_regular_ws].into_iter().flatten() {
            push_closing_windows(
                renderer,
                &mut core.closing_windows,
                ClosingLayer::Anchored(ws),
                (0., 0.),
                &mut any_anim_active,
                &ctx,
                sink,
            );
        }

        for &(outgoing_ws, _) in &slide.outgoing {
            push_closing_windows(
                renderer,
                &mut core.closing_windows,
                ClosingLayer::Anchored(outgoing_ws),
                (0., 0.),
                &mut any_anim_active,
                &ctx,
                sink,
            );
        }

        if let Some(backdrop) = ctx.bar_blur.take() {
            sink.push(SooprRenderElement::from(backdrop));
        }

        // A regular fullscreen window also covers scratchpad windows and their dim backdrop.
        let current_dim_alpha = if has_fullscreen {
            0.0
        } else {
            current_dim_alpha * ctx.desktop_alpha
        };
        let is_special_open = is_special_open && !has_fullscreen;
        // 5. Special / Scratchpad overlay workspace (when open or fading out) + `dim_special` backdrop!
        if is_special_open || current_dim_alpha > 0.001 {
            non_cursor_occluder_above = true;
        }
        if is_special_open {
            push_group_popups(
                renderer,
                &core.windows,
                &mut core.popup_blur_ids,
                windows,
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
                windows,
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
                push_closing_windows(
                    renderer,
                    &mut core.closing_windows,
                    ClosingLayer::Workspace(spec_ws),
                    (0.0, 0.0),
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
        let count_before_reg_popups = sink.len();
        push_group_popups(
            renderer,
            &core.windows,
            &mut core.popup_blur_ids,
            windows,
            false,
            in_offset,
            in_alpha,
            &ctx,
            sink,
        );
        if sink.len() > count_before_reg_popups {
            non_cursor_occluder_above = true;
        }

        scanout_state = push_group_windows(
            renderer,
            &mut core.windows,
            &mut core.anim_tracks,
            &mut core.window_visuals,
            &core.rule_overrides,
            &core.blur_regions,
            windows,
            false,
            non_cursor_occluder_above || sliding,
            in_offset,
            in_alpha,
            false,
            &mut any_anim_active,
            &ctx,
            sink,
        );

        if let Some(reg_ws) = active_regular_ws {
            push_closing_windows(
                renderer,
                &mut core.closing_windows,
                ClosingLayer::Workspace(reg_ws),
                in_offset,
                &mut any_anim_active,
                &ctx,
                sink,
            );
        }

        for (outgoing_ws, dx) in slide.outgoing {
            let out_offset = (dx, 0.);
            core.layout.regular_workspace_windows_for_output_into(
                output_id,
                outgoing_ws,
                &mut out_rt.outgoing_windows_scratch,
            );
            let outgoing = crate::workspace::prepare_scene(
                &core.layout,
                &core.windows,
                &mut out_rt.outgoing_windows_scratch,
            )
            .workspace;
            push_group_popups(
                renderer,
                &core.windows,
                &mut core.popup_blur_ids,
                outgoing,
                false,
                out_offset,
                1.,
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
                outgoing,
                false,
                true,
                out_offset,
                1.,
                true,
                &mut any_anim_active,
                &ctx,
                sink,
            );
            push_closing_windows(
                renderer,
                &mut core.closing_windows,
                ClosingLayer::Workspace(outgoing_ws),
                out_offset,
                &mut any_anim_active,
                &ctx,
                sink,
            );
        }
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
            &mut core.bar_surfaces,
            &mut any_anim_active,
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
            &mut core.bar_surfaces,
            &mut any_anim_active,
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

// The destination frame owns the radius. A different committed client size
// changes only the texture fit, even if the client declined a configure.
fn frame_scale(rect: LogicalRect, target: (f64, f64), header: i32) -> (f64, f64) {
    let h = f64::from(header);
    (
        (rect.width / target.0.max(1.)).clamp(0.05, 4.),
        ((rect.height - h).max(1.) / (target.1 - h).max(1.)).clamp(0.05, 4.),
    )
}

fn window_radii(
    rounding: Option<f64>,
    default: f64,
    scale: (f64, f64),
    output_scale: f64,
) -> (f64, f64, f32) {
    let surface = rounding.unwrap_or(default).max(0.0);
    let logical = surface * scale.0.min(scale.1);
    (surface, logical, (logical * output_scale) as f32)
}

fn glass_bounds(
    rect: LogicalRect,
    radius: f64,
    output: Scale<f64>,
) -> (Rectangle<i32, Physical>, f32) {
    let bounds =
        Rectangle::<f64, Logical>::new((rect.x, rect.y).into(), (rect.width, rect.height).into())
            .to_physical_precise_round::<_, i32>(output);
    (
        bounds,
        blur::layer_radius_phys(radius, output.x, bounds.size),
    )
}

/// Split the frame once in physical pixels. GTK shadow offsets are in
/// surface coordinates and must scale with the client, never with the SSD.
struct FrameGeometry {
    bounds: Rectangle<i32, Physical>,
    tree_scale: Scale<f64>,
    header: Rectangle<i32, Physical>,
    content: Rectangle<i32, Physical>,
    surface: Point<i32, Physical>,
}

/// Layout allocates the header and client inside the border. The configured
/// radius belongs to the outside of that ring. Derive the inset once, after
/// snapping, so an oversize radius or a thick border cannot reverse the arc.
struct WindowCorners {
    clip: SurfaceClip,
    outer: LogicalRect,
    outer_radius: f64,
}

impl FrameGeometry {
    fn corners(&self, radius: f64, border: f64, scale: f64) -> WindowCorners {
        let b = (border * scale).round().max(0.);
        let rect = self.bounds.to_f64();
        let outer = LogicalRect::new(
            (rect.loc.x - b) / scale,
            (rect.loc.y - b) / scale,
            (rect.size.w + 2. * b) / scale,
            (rect.size.h + 2. * b) / scale,
        );
        let outer_radius = radius.max(0.).min(outer.width.min(outer.height) * 0.5);
        let inner = (outer_radius * scale - b).max(0.) as f32;
        WindowCorners {
            clip: SurfaceClip::new(self.bounds, inner, scale),
            outer,
            outer_radius,
        }
    }
}

fn frame_geometry(
    rect: LogicalRect,
    height: i32,
    offset: Point<i32, Logical>,
    committed: (f64, f64),
    scale: Scale<f64>,
) -> FrameGeometry {
    let frame = glass_bounds(rect, 0., scale).0;
    let h = (((rect.y + f64::from(height)) * scale.y).round() as i32)
        .saturating_sub(frame.loc.y)
        .clamp(0, frame.size.h.max(0));
    let header = Rectangle::new(frame.loc, (frame.size.w, h).into());
    let content = Rectangle::new(
        (frame.loc.x, frame.loc.y + h).into(),
        (frame.size.w, frame.size.h - h).into(),
    );
    let tree_scale = Scale::from((
        f64::from(content.size.w.max(1)) / committed.0.max(1.),
        f64::from(content.size.h.max(1)) / committed.1.max(1.),
    ));
    let margin = offset.to_physical_precise_round::<_, i32>(tree_scale);
    let surface = Point::from((
        content.loc.x.saturating_sub(margin.x),
        content.loc.y.saturating_sub(margin.y),
    ));
    FrameGeometry {
        bounds: frame,
        tree_scale,
        header,
        content,
        surface,
    }
}

fn surface_mask<R: GlesRenderBackend>(
    renderer: &R,
    root: &WaylandSurfaceRenderElement<R>,
    dst: Rectangle<i32, Physical>,
    ignore_alpha: f32,
) -> Option<BlurMaskSurfaceInfo> {
    let WaylandSurfaceTexture::Texture(texture) = root.texture() else {
        return None;
    };
    let texture = renderer.extract_gles_texture(texture)?;
    texture.format()?;
    Some(BlurMaskSurfaceInfo {
        texture,
        src: root.src(),
        dst,
        transform: root.transform(),
        attachment: None,
        ignore_alpha,
    })
}

fn reserved_bar(
    origin: Point<i32, Logical>,
    zone: Rectangle<i32, Logical>,
    side: soopr_config::BarPosition,
) -> LogicalRect {
    let loc = origin.to_f64();
    let zone = zone.to_f64();
    match side {
        soopr_config::BarPosition::Top => {
            LogicalRect::new(loc.x + zone.loc.x, loc.y, zone.size.w, zone.loc.y.max(0.))
        }
        soopr_config::BarPosition::Left => {
            LogicalRect::new(loc.x, loc.y + zone.loc.y, zone.loc.x.max(0.), zone.size.h)
        }
    }
}

fn snapped_bar_bottom(bar: LogicalRect, output_y: f64, scale: f64) -> f64 {
    crate::shell::osd::snapped_edge(bar.y, bar.height, output_y, scale)
}

fn flush_with_bar(bar: LogicalRect, rect: LogicalRect) -> bool {
    if bar.height > bar.width {
        return bar.width > 0.
            && rect.width > 0.
            && rect.height > 0.
            && (rect.x - bar.x - bar.width).abs() < 0.5
            && rect.y < bar.y + bar.height
            && rect.y + rect.height > bar.y;
    }
    bar.height > 0.
        && rect.width > 0.
        && rect.height > 0.
        && (rect.y - bar.y - bar.height).abs() < 0.5
        && rect.x >= bar.x
        && rect.x + rect.width <= bar.x + bar.width
}

// GTK does not advertise a tooltip role. Match by direct Waybar parent
// and visible XDG geometry, independent of the input region and CSD padding.
fn waybar_tooltip(namespace: &str, direct: bool, bar: LogicalRect, rect: LogicalRect) -> bool {
    panel_namespace(namespace) == "waybar" && direct && flush_with_bar(bar, rect)
}

/// PopupManager enumerates the whole popup tree under a root. GTK input regions
/// describe hit testing only and may be empty, full, or unset.
fn bar_style(rules: &RuleEngine, namespace: &str, is_layer: bool) -> Option<BarStyle> {
    let namespace = panel_namespace(namespace);
    let fallback = match (namespace, is_layer) {
        ("waybar", false) => 12.,
        ("swaync-control-center", true) => 18.,
        _ => return None,
    };
    let rule = rules.evaluate_layer(namespace);
    Some(BarStyle {
        launcher: false,
        initial_alpha: 0.,
        center: None,
        is_layer,
        blur: rule.blur.unwrap_or(BlurMode::Live),
        // Older stock configs set a zero radius for the click catcher.
        radius: rule
            .geometry_corner_radius
            .filter(|r| !is_layer || *r > 0.)
            .unwrap_or(fallback)
            .max(0.),
        ignore_alpha: rule.ignore_alpha.unwrap_or(0.02),
    })
}

struct BarStyle {
    center: Option<crate::protocols::layer::ControlCenter>,
    launcher: bool,
    initial_alpha: f32,
    is_layer: bool,
    blur: BlurMode,
    radius: f64,
    ignore_alpha: f32,
}

fn push_bar_surface<R>(
    renderer: &mut R,
    surface: &WlSurface,
    origin: Point<f64, Logical>,
    visuals: &mut AHashMap<ObjectId, BarSurface>,
    style: BarStyle,
    ctx: &SceneRenderCtx,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) -> Option<(bool, f32)>
where
    R: GlesRenderBackend,
    R::TextureId: Texture + Clone + Send + 'static,
{
    // The visible tooltip can be inset within a transparent GTK buffer.
    let size = smithay::backend::renderer::utils::with_renderer_surface_state(surface, |state| {
        state.surface_size()
    })??;
    if size.w <= 0 || size.h <= 0 {
        return None;
    }
    let geo = if style.is_layer {
        style.center.and_then(|center| center.panel(size))
    } else {
        window_geometry_rect(surface)
    }
    .filter(|g| g.size.w > 0 && g.size.h > 0)
    .unwrap_or_else(|| Rectangle::from_size(size));
    let target = LogicalRect::new(
        origin.x + ctx.output_loc.x + f64::from(geo.loc.x),
        origin.y + ctx.output_loc.y + f64::from(geo.loc.y),
        f64::from(geo.size.w),
        f64::from(geo.size.h),
    );
    let visual = visuals.entry(surface.id()).or_insert_with(|| BarSurface {
        target,
        pivot: BarMotion::pivot(
            ctx.bar_rect,
            target,
            ctx.pointer,
            if style.is_layer {
                soopr_config::schema::WindowAnchor::TopRight
            } else {
                soopr_config::schema::WindowAnchor::TopCursor
            },
        ),
        layer: if style.launcher {
            ClosingLayer::Launcher(ctx.output_id)
        } else if style.is_layer {
            ClosingLayer::ControlCenter(ctx.output_id)
        } else {
            ClosingLayer::Waybar(ctx.output_id)
        },
        surface: surface.clone(),
        output: ctx.output_id,
        opened: Some(ctx.now),
        initial_alpha: style.initial_alpha,
        last_frame: None,
        effects: BarEffects {
            header: None,
            fillets: None,
            blur: BlurMode::None,
            mask: None,
            regions: None,
            shadow: None,
            blur_ids: CachedBlurElementIds::default(),
        },
    });
    visual.output = ctx.output_id;
    visual.target = target;
    let (mut rect, opacity) = if style.launcher {
        let remaining = 1. - visual.initial_alpha;
        let duration = ctx.bar_open.mul_f64(f64::from(remaining));
        let progress = crate::state::launcher_opacity(&mut visual.opened, ctx.now, duration);
        (target, visual.initial_alpha + remaining * progress)
    } else {
        BarMotion::sample_open(
            &mut visual.opened,
            target,
            visual.pivot,
            ctx.now,
            ctx.bar_open,
        )
    };
    let alpha = opacity * ctx.desktop_alpha;
    let active = visual.opened.is_some();
    if alpha <= 0.001 {
        return Some((active, 0.));
    }

    let scale = (rect.width / target.width, rect.height / target.height);
    let attached = !style.launcher && flush_with_bar(ctx.bar_rect, target);
    if attached {
        ctx.snap_attachment(&mut rect);
    }
    let pos: Point<i32, Physical> = (Point::from((
        rect.x - f64::from(geo.loc.x) * scale.0,
        rect.y - f64::from(geo.loc.y) * scale.1,
    )) - ctx.output_loc)
        .to_physical_precise_round(ctx.scale);
    let elems: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
        renderer,
        surface,
        pos,
        ctx.scale,
        alpha,
        Kind::Unspecified,
    );
    let id = Id::from_wayland_resource(surface);
    let Some(root) = elems.iter().find(|el| el.id() == &id) else {
        // A failed import must not fall through to a full-size first frame.
        return Some((active, 0.));
    };
    let bounds = RescaleRenderElement::from_element(root, pos, scale).geometry(ctx.scale);
    let visible = if geo == Rectangle::from_size(size) {
        bounds
    } else {
        glass_bounds(
            LogicalRect::new(
                rect.x - ctx.output_loc.x,
                rect.y - ctx.output_loc.y,
                rect.width,
                rect.height,
            ),
            0.,
            ctx.scale,
        )
        .0
    };
    let radius = if attached && !style.is_layer {
        0.
    } else {
        style.radius
    };
    if attached {
        visual
            .effects
            .fillets
            .get_or_insert_with(Default::default)
            .draw(renderer, visible, alpha, ctx, out);
    } else {
        visual.effects.fillets = None;
    }
    visual.effects.mask = None;
    visual.effects.blur = style.blur;
    if !style.launcher && ctx.blur_cfg.enabled && style.blur != BlurMode::None {
        visual.effects.mask = surface_mask(renderer, root, bounds, style.ignore_alpha);
    }
    visual.last_frame = if ctx.bar_retract {
        capture_surface_snapshot(
            renderer,
            root,
            (target.width, target.height),
            geo.loc,
            (target.width, target.height),
            radius,
            0.,
        )
        .map(|snapshot| (rect, opacity, ctx.ctx_id.clone(), snapshot))
    } else {
        None
    };
    let commit = root.current_commit();
    for el in elems {
        if el.id() == &id
            && (attached || radius > 0.)
            && let Some(sh) = &ctx.shaders
        {
            let inner = if active {
                ClippedInner::RescaledSurface(RescaleRenderElement::from_element(el, pos, scale))
            } else {
                ClippedInner::Surface(el)
            };
            let mut clip = SurfaceClip::new(
                visible,
                blur::layer_radius_phys(
                    radius * scale.0.min(scale.1),
                    ctx.frac_scale,
                    visible.size,
                ),
                ctx.frac_scale,
            );
            clip.attachment = attached.then(|| ctx.bar_attachment());
            let clipped = ClippedSurfaceElement::new(inner, sh, clip);
            if !attached {
                out.push(SooprRenderElement::from(clipped));
            } else if let Some(crop) = CropRenderElement::from_element(clipped, ctx.scale, visible)
            {
                out.push(SooprRenderElement::from(crop));
            }
        } else if attached {
            let inner =
                ClippedInner::RescaledSurface(RescaleRenderElement::from_element(el, pos, scale));
            if let Some(crop) = CropRenderElement::from_element(inner, ctx.scale, visible) {
                out.push(SooprRenderElement::from(crop));
            }
        } else if active {
            out.push(SooprRenderElement::from(
                RescaleRenderElement::from_element(el, pos, scale),
            ));
        } else {
            out.push(SooprRenderElement::from(el));
        }
    }
    if style.launcher && ctx.blur_cfg.enabled {
        // The GTK buffer already contains the scrim. Blur the entire output
        // behind it, including the corners, without another tint or mask.
        push_full_box_blur(
            style.blur,
            &mut visual.effects.blur_ids,
            ctx.output_phys_geo,
            0.,
            alpha,
            None,
            ctx,
            out,
        );
    } else if let Some(info) = visual.effects.mask.clone() {
        let mask = MaskInput::surface((info, commit), attached);
        push_full_box_blur(
            style.blur,
            &mut visual.effects.blur_ids,
            visible,
            blur::layer_radius_phys(radius * scale.0.min(scale.1), ctx.frac_scale, visible.size),
            alpha,
            mask,
            ctx,
            out,
        );
    }
    Some((active, alpha))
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
    bar_surfaces: &mut AHashMap<ObjectId, BarSurface>,
    any_anim_active: &mut bool,
    popup_blur_ids: &mut AHashMap<ObjectId, CachedBlurElementIds>,
    ctx: &SceneRenderCtx,
    only_exclusive: bool,
    is_background_layer: bool,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: GlesRenderBackend,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let alpha = if is_background_layer {
        1.
    } else {
        ctx.desktop_alpha
    };
    if alpha <= 0.001 {
        return;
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
            let visible = LogicalRect::new(
                ctx.output_loc.x + layer_loc.x + f64::from(popup_rel_loc.x),
                ctx.output_loc.y + layer_loc.y + f64::from(popup_rel_loc.y),
                f64::from(popup_geo.size.w),
                f64::from(popup_geo.size.h),
            );
            if let smithay::desktop::PopupKind::Xdg(xdg) = &popup
                && waybar_tooltip(
                    layer.namespace(),
                    xdg.get_parent_surface().as_ref() == Some(layer.wl_surface()),
                    ctx.bar_rect,
                    visible,
                )
                && let Some(style) = bar_style(rules, layer.namespace(), false)
                && let Some((active, _)) = push_bar_surface(
                    renderer,
                    popup.wl_surface(),
                    popup_logical,
                    bar_surfaces,
                    style,
                    ctx,
                    out,
                )
            {
                *any_anim_active |= active;
                continue;
            }
            push_popup(
                renderer,
                popup.wl_surface(),
                popup_logical,
                alpha,
                popup_blur_ids,
                ctx,
                out,
            );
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
        let mut layer_loc = local_loc.to_f64();
        if layer.namespace() == "swaync-control-center" && ctx.bar_rect.height > ctx.bar_rect.width
        {
            layer_loc.x = ctx.bar_rect.x + ctx.bar_rect.width - ctx.output_loc.x;
        }
        let layer_phys: Point<i32, Physical> = layer_loc.to_physical_precise_round(ctx.scale);
        if let Some(style) = bar_style(rules, layer.namespace(), true)
            && let Some((active, _)) = push_bar_surface(
                renderer,
                layer.wl_surface(),
                layer_loc,
                bar_surfaces,
                BarStyle {
                    center: tracked_layers
                        .get(&layer.wl_surface().id())
                        .and_then(|l| l.center),
                    ..style
                },
                ctx,
                out,
            )
        {
            *any_anim_active |= active;
            continue;
        }
        let dyn_layer =
            rules.evaluate_layer(truncate_match_subject(panel_namespace(layer.namespace())));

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
            alpha,
            Kind::Unspecified,
        );
        if elems.is_empty() {
            continue;
        }

        let layer_geo = layer.geometry();
        let corner_radius = dyn_layer.geometry_corner_radius.unwrap_or(0.0).max(0.0);
        let root_id = Id::from_wayland_resource(layer.wl_surface());
        let mask_info = (!is_background_layer && ctx.blur_cfg.enabled)
            .then(|| dyn_layer.ignore_alpha.unwrap_or(0.02))
            .and_then(|ignore_alpha| {
                let root = elems.iter().find(|el| el.id() == &root_id)?;
                Some((
                    surface_mask(renderer, root, root.geometry(ctx.scale), ignore_alpha)?,
                    root.current_commit(),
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

        let (layer_phys_bounds, corner_radius_phys) =
            glass_bounds(eff_rect_local, corner_radius, ctx.scale);
        let clip = SurfaceClip::new(layer_phys_bounds, corner_radius_phys, ctx.frac_scale);
        for el in elems {
            if !is_background_layer
                && corner_radius > 0.
                && let Some(sh) = &ctx.shaders
            {
                out.push(SooprRenderElement::from(ClippedSurfaceElement::new(
                    ClippedInner::Surface(el),
                    sh,
                    clip,
                )));
            } else {
                out.push(SooprRenderElement::from(el));
            }
        }

        if is_background_layer || !ctx.blur_cfg.enabled || mask_info.is_none() {
            continue;
        }

        let Some(tracked) = tracked_layers.get_mut(&layer.wl_surface().id()) else {
            continue;
        };
        let bg_bounds = Rectangle::new((0, 0).into(), eff_size);
        if panel_namespace(layer.namespace()) == "waybar" {
            push_full_box_blur(
                ctx.bar_mode,
                &mut tracked.blur_ids,
                layer_phys_bounds,
                corner_radius_phys,
                alpha,
                mask_info.map(|m| MaskInput::surface(m, true)),
                ctx,
                out,
            );
        } else if !matches!(dyn_layer.blur, Some(BlurMode::Xray | BlurMode::None))
            && let Some(rects) = resolve_surface_blur_region(layer.wl_surface(), bg_bounds)
        {
            push_blur_regions_for_rects(
                &rects,
                &mut tracked.blur_ids,
                Point::from((eff_rect_local.x, eff_rect_local.y)),
                (1.0, 1.0),
                layer_phys_bounds,
                None,
                corner_radius_phys,
                alpha,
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
                alpha,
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
    let ws_alpha = ws_alpha * ctx.desktop_alpha;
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
        let ws_offset = if win.sticky { (0., 0.) } else { ws_offset };
        let wl_surface = win.toplevel.wl_surface();
        let popups: Vec<_> = PopupManager::popups_for_surface(wl_surface).collect();
        for (popup, popup_rel_loc) in popups.into_iter().rev() {
            if !popup.alive() {
                continue;
            }
            let popup_geo = popup.geometry();
            let popup_logical = Point::<f64, Logical>::from((
                item.render_rect.x + ws_offset.0 + f64::from(popup_rel_loc.x - popup_geo.loc.x),
                item.render_rect.y
                    + f64::from(win.header_height(item.placement))
                    + ws_offset.1
                    + f64::from(popup_rel_loc.y - popup_geo.loc.y),
            ));
            push_popup(
                renderer,
                popup.wl_surface(),
                popup_logical - ctx.output_loc,
                ws_alpha,
                popup_blur_ids,
                ctx,
                out,
            );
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
            if win.sticky { (0., 0.) } else { ws_offset },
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
    if !window_visuals.contains_key(win_id) {
        window_visuals.insert(win_id, WindowVisualState::default());
    }

    let vis = window_visuals.get_mut(win_id)?;
    if !vis.opening_started && !is_outgoing {
        if !win.is_maximized
            && item.placement == WindowPlacement::Floating
            && let Some(compact) = win.entrance(BarMotion::Open, ctx.bar_rect, item.render_rect)
        {
            if !crate::protocols::session::surface_has_committed_buffer(win.toplevel.wl_surface()) {
                return None;
            }
            let opening = BarMotion::Open.track(
                item.render_rect,
                compact,
                track.opacity.target(),
                ctx.now,
                ctx.bar_open,
            );
            track.rect = opening.rect;
            track.opacity = opening.opacity;
        }
        vis.opening_started = true;
    }
    let track_active = !track.is_complete_at(ctx.now);
    if track_active {
        *any_anim_active = true;
    }
    let mut sampled = track.tick(ctx.now);
    if (ctx.theme_anim_running || ctx.dynamic_accent)
        && !win.is_urgent
        && dyn_rule.border_color.is_none()
    {
        if item.is_focused {
            sampled.border_start = ctx.sampled_theme.active_border_start;
            sampled.border_end = ctx.sampled_theme.active_border_end;
        } else {
            sampled.border_start = ctx.sampled_theme.inactive_border;
            sampled.border_end = ctx.sampled_theme.inactive_border;
        }
        if !ctx.dynamic_accent {
            track.border_start.snap_to(sampled.border_start);
            track.border_end.snap_to(sampled.border_end);
        }
    }

    let final_alpha = (sampled.opacity * ws_alpha * ctx.desktop_alpha).clamp(0.0, 1.0);
    if final_alpha <= 0.001 {
        return None;
    }
    let wl_surface = win.toplevel.wl_surface();
    let root_id = Id::from_wayland_resource(wl_surface);
    let win_geo_rect = window_geometry_rect(wl_surface);
    let win_geo_loc = win_geo_rect.map(|g| g.loc).unwrap_or_default();

    let mut local_rect = LogicalRect::new(
        sampled.rect.x - ctx.output_loc.x + ws_offset.0,
        sampled.rect.y - ctx.output_loc.y + ws_offset.1,
        sampled.rect.width,
        sampled.rect.height,
    );

    let header = win.header_height(item.placement);
    if header == 0 && !is_outgoing {
        vis.header = None;
    }
    // During a transition keep the normal scaled surface tree until the
    // final geometry and client buffer agree. Only then permit scanout.
    if is_fullscreen
        && !track_active
        && win_geo_rect.is_none_or(|geo| {
            (f64::from(geo.size.w) - local_rect.width).abs() <= 1.
                && (f64::from(geo.size.h) - local_rect.height).abs() <= 1.
        })
    {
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
            vis.shadow_focus = None;
            vis.closing_blur = None;
            vis.anchored = None;
            vis.last_snapshot = capture_surface_snapshot(
                renderer,
                root_el,
                (item.render_rect.width, item.render_rect.height),
                win_geo_loc,
                (item.render_rect.width, item.render_rect.height),
                0.0,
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

    let comm_w = win_geo_rect
        .map(|g| f64::from(g.size.w))
        .or_else(|| win.last_acked_size.map(|s| f64::from(s.w)))
        .unwrap_or(item.render_rect.width)
        .max(1.0);
    let comm_h = win_geo_rect
        .map(|g| f64::from(g.size.h))
        .or_else(|| win.last_acked_size.map(|s| f64::from(s.h)))
        .unwrap_or(item.render_rect.height - f64::from(header))
        .max(1.0);

    let target = (item.render_rect.width, item.render_rect.height);

    let attached = !is_fullscreen
        && win.top_anchor.is_some()
        && !win.is_maximized
        && flush_with_bar(ctx.bar_rect, item.render_rect);
    if attached {
        let mut snapped = sampled.rect;
        ctx.snap_attachment(&mut snapped);
        if ctx.bar_rect.height > ctx.bar_rect.width {
            local_rect.x = snapped.x - ctx.output_loc.x;
        } else {
            local_rect.y = snapped.y - ctx.output_loc.y;
        }
    } else {
        vis.fillets = None;
    }
    let (corner_radius, scaled_radius, _) = window_radii(
        if attached || is_fullscreen {
            Some(0.)
        } else {
            dyn_rule.rounding
        },
        ctx.default_corner_radius,
        frame_scale(local_rect, target, header),
        ctx.frac_scale,
    );
    let frame = frame_geometry(local_rect, header, win_geo_loc, (comm_w, comm_h), ctx.scale);
    let border = if item.placement != WindowPlacement::Tiled
        && !is_fullscreen
        && !win.is_overlay()
        && !attached
        && ctx.shaders.is_some()
    {
        ctx.snapped_border
    } else {
        0.
    };
    let mut corners = frame.corners(scaled_radius, border, ctx.frac_scale);
    // Scale offsets, buffer endpoints, opacity and damage together. Rescaling
    // already rounded element rectangles can leave a one-pixel gap at the SSD.
    let tree_scale = frame.tree_scale;
    let surf_phys = frame.surface;
    let surf_logical = surf_phys.to_f64().to_logical(ctx.scale);
    let raw_elems: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
        renderer,
        wl_surface,
        surf_phys,
        tree_scale,
        final_alpha,
        Kind::Unspecified,
    );
    let root_el_opt = raw_elems.iter().find(|e| e.id() == &root_id);
    let root_is_opaque =
        root_el_opt.is_some_and(|el| surface_element_is_fully_opaque(el, tree_scale, final_alpha));
    if attached {
        vis.fillets.get_or_insert_with(Default::default).draw(
            renderer,
            frame.bounds,
            final_alpha,
            ctx,
            out,
        );
    }
    let root_mask_commit = root_el_opt.map(|e| e.current_commit());
    let popup =
        win.is_overlay() || (win.tier == soopr_config::schema::WindowTier::Popup && header == 0);
    let mask = if popup && ctx.blur_cfg.enabled {
        root_el_opt.and_then(|root| {
            let dst = root.geometry(tree_scale);
            Some((
                surface_mask(renderer, root, dst, if attached { 0.02 } else { 0.12 })?,
                root.current_commit(),
            ))
        })
    } else {
        None
    };
    let blur_mode = dyn_rule.blur.unwrap_or(if win.is_overlay() {
        BlurMode::Live
    } else {
        ctx.blur_cfg.default_window_mode
    });
    let regions = blur_regions
        .get(win_id)
        .filter(|_| !attached && !win.is_overlay() && dyn_rule.blur != Some(BlurMode::None));
    let can_blur = !popup || mask.is_some();

    let shadow = !is_fullscreen && !attached && !win.is_overlay() && !dyn_rule.no_shadow;
    if !is_outgoing && let Some(root_el) = root_el_opt {
        vis.popup_mask = mask.as_ref().map(|(m, _)| m.clone());
        vis.shadow_focus = shadow.then_some(item.is_focused);
        vis.closing_blur = (!is_fullscreen
            && can_blur
            && (!root_is_opaque || regions.is_some() || header > 0)
            && blur_mode != BlurMode::None)
            .then_some(blur_mode);
        vis.anchored = win
            .entrance(BarMotion::Retract, ctx.bar_rect, item.render_rect)
            .filter(|_| !win.is_maximized && item.placement == WindowPlacement::Floating)
            .map(|compact| AnchoredEffects {
                overlay: win.is_overlay(),
                compact,
                shadow,
                focused: item.is_focused,
            });
        vis.last_snapshot = capture_surface_snapshot(
            renderer,
            root_el,
            (comm_w, comm_h),
            win_geo_loc,
            target,
            corner_radius,
            border,
        )
        .map(|s| (ctx.ctx_id.clone(), s));
    }

    // 1. Hollow Oklab gradient border ring (`border.frag`).
    if border > 0.
        && let Some(ref sh) = ctx.shaders
    {
        let b_params = BorderParams::compute(
            corners.outer,
            border,
            corners.outer_radius,
            ctx.border_angle_deg,
            sampled.border_start,
            sampled.border_end,
            final_alpha,
            ctx.frac_scale,
        );
        // Only compensate coverage shared by both ends of a translucent gradient.
        let [_, _, _, start] = b_params.oklab_start;
        let [_, _, _, end] = b_params.oklab_end;
        corners.clip.border_alpha = start.min(end) * final_alpha;
        out.push(SooprRenderElement::from(vis.border.build_element(
            &ctx.ctx_id,
            &sh.border,
            b_params,
        )));
    }

    if header > 0 {
        let hover = ctx
            .header_hover
            .filter(|(id, _)| *id == win_id)
            .map(|(_, action)| action);
        let title = if win.title.is_empty() {
            &win.app_id
        } else {
            &win.title
        };
        let output_right =
            ctx.output_loc.x + f64::from(ctx.output_phys_geo.size.w) / ctx.frac_scale;
        let style = HeaderStyle {
            width: item.configure_size.0.max(1),
            controls_width: crate::state::visible_header(item.render_rect, output_right).width,
            scale: ctx.frac_scale,
            radius: if ctx.shaders.is_some() {
                0.
            } else {
                corner_radius
            },
            hover,
            maximized: win.is_maximized,
            surface: ctx.surface,
        };
        if vis
            .header
            .as_ref()
            .is_none_or(|old| old.style != style || old.title != *title)
        {
            vis.header = HeaderBuffer::new(style, title);
        }
        if let Some(cache) = &vis.header {
            match cache.buffer.header(
                renderer,
                frame.header,
                final_alpha,
                root_mask_commit.unwrap_or_default(),
                ctx.shaders.as_ref().map(|sh| (sh, corners.clip)),
            ) {
                Ok(element) => out.push(SooprRenderElement::from(element)),
                Err(err) => tracing::warn!(?err, "Failed to import window header"),
            }
        }
    }

    // 2. Crop margins and the SSD seam first, then apply only the arcs that
    // overlap this element. Popups have their own independent render path.
    for el in raw_elems {
        let mut clip = corners.clip;
        if attached && el.id() == &root_id {
            clip.attachment = Some(ctx.bar_attachment());
        }
        let inner = ClippedInner::Window(el, tree_scale);
        let Some(visible) = inner.geometry(ctx.scale).intersection(frame.content) else {
            continue;
        };
        if (clip.attachment.is_some() || clip.touches_corner(visible))
            && let Some(sh) = &ctx.shaders
        {
            let clipped = ClippedSurfaceElement::new(inner, sh, clip);
            if let Some(cropped) =
                CropRenderElement::from_element(clipped, ctx.scale, frame.content)
            {
                out.push(SooprRenderElement::from(cropped));
            }
        } else if let Some(cropped) =
            CropRenderElement::from_element(inner, ctx.scale, frame.content)
        {
            out.push(SooprRenderElement::from(cropped));
        }
    }

    // 3. Dual-tier blur (`ext-background-effect-v1` regions OR Cached Xray / Live Dual Kawase).
    if !is_fullscreen && ctx.blur_cfg.enabled && can_blur {
        let (win_phys_rect, corner_radius_phys) = (frame.bounds, corners.clip.radius);
        if let Some(req_rects) = regions {
            push_blur_regions_for_rects(
                req_rects,
                &mut vis.blur_ids,
                surf_logical,
                (tree_scale.x / ctx.scale.x, tree_scale.y / ctx.scale.y),
                win_phys_rect,
                (header > 0).then_some(&frame),
                corner_radius_phys,
                final_alpha,
                mask.as_ref(),
                ctx,
                out,
            );
        } else if !root_is_opaque || header > 0 {
            push_full_box_blur(
                blur_mode,
                &mut vis.blur_ids,
                win_phys_rect,
                corner_radius_phys,
                final_alpha,
                mask.map(|m| MaskInput::surface(m, attached))
                    .or_else(|| root_mask_commit.map(MaskInput::from)),
                ctx,
                out,
            );
        }
    }

    // 4. Analytic 4-sample `erf()` drop shadow (`shadow.frag`, zero FBOs).
    if ctx.shadow_cfg.enabled
        && shadow
        && let Some(ref sh) = ctx.shaders
    {
        let s_params = ShadowParams::compute(
            corners.outer,
            corners.outer_radius,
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

// ext-background-effect coordinates are relative to the surface origin,
// including any transparent GTK margins, not to the xdg window geometry.
fn push_popup<R: GlesRenderBackend>(
    renderer: &mut R,
    surface: &WlSurface,
    origin: Point<f64, Logical>,
    alpha: f32,
    ids: &mut AHashMap<ObjectId, CachedBlurElementIds>,
    ctx: &SceneRenderCtx,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R::TextureId: Texture + Clone + Send + 'static,
{
    let elems: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
        renderer,
        surface,
        origin.to_physical_precise_round(ctx.scale),
        ctx.scale,
        alpha,
        Kind::Unspecified,
    );
    let id = Id::from_wayland_resource(surface);
    let blur = elems
        .iter()
        .find(|el| el.id() == &id && ctx.blur_cfg.enabled)
        .and_then(|root| {
            let rects =
                resolve_surface_blur_region(surface, Rectangle::from_size(root.view().dst))?;
            let bounds = root.geometry(ctx.scale);
            let mask = surface_mask(renderer, root, bounds, 0.12)?;
            Some((rects, bounds, (mask, root.current_commit())))
        });
    for el in elems {
        out.push(SooprRenderElement::from(el));
    }
    if let Some((rects, bounds, mask)) = blur {
        push_blur_regions_for_rects(
            &rects,
            ids.entry(surface.id()).or_default(),
            origin,
            (1., 1.),
            bounds,
            None,
            0.,
            alpha,
            Some(&mask),
            ctx,
            out,
        );
    }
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
        MaskInput::WithSurface(_, c) | MaskInput::Bar(_, c) => *c,
    });
    // A layer mask is sampled during composition. Its surface already
    // contributes precise damage above the effect. Including that commit in
    // the effect key would invalidate the entire capture on every clock tick.
    let mask_commit = mask_commit.filter(|_| !ctx.strict_damage);
    let attached = matches!(mask_input, Some(MaskInput::Bar(..)));
    let mask_surface = mask_input.and_then(|m| match m {
        MaskInput::CommitOnly(_) => None,
        MaskInput::WithSurface(info, _) => Some(info),
        MaskInput::Bar(mut info, _) => {
            info.attachment = Some(if ctx.bar_rect.height > ctx.bar_rect.width {
                soopr_config::BarPosition::Left
            } else {
                soopr_config::BarPosition::Top
            });
            Some(info)
        }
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
            let (id, commit) = blur_ids.live_id_and_commit(
                0,
                state_key,
                (ctx.live_generation, mask_commit),
                clipped_phys,
                phys_rect,
                &ctx.blur_cfg,
            );
            let capture_bounds = ctx.capture_bounds(clipped_phys);
            // Capture once below every attached tint. Otherwise the filter
            // samples the already painted bar, or one side of the fillet,
            // and darkens the junction even for identical source colors.
            if attached
                && let Some(backdrop) = ctx.bar_blur.borrow_mut().as_mut()
                && let Some(mask) = mask_surface.as_ref()
            {
                backdrop.capture_bounds = backdrop.capture_bounds.merge(capture_bounds);
                // The cache crop must stay valid even if an animated clip
                // moves inside the same output-clamped capture bounds.
                backdrop.phys_geometry = backdrop.capture_bounds;
                backdrop.attached.push(blur::BlurClip {
                    bounds: phys_rect,
                    radius: corner_radius_phys,
                    alpha,
                    mask: mask.clone(),
                });
                return;
            }
            let element = LiveBlurElement {
                attached: Vec::new(),
                id,
                commit,
                phys_geometry: if attached {
                    capture_bounds
                } else {
                    clipped_phys
                },
                capture_bounds,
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
            };
            if attached {
                ctx.bar_blur.replace(Some(element));
            } else {
                out.push(SooprRenderElement::from(element));
            }
        }
        BlurMode::None => {}
    }
}

enum MaskInput {
    Bar(BlurMaskSurfaceInfo, CommitCounter),
    CommitOnly(CommitCounter),
    WithSurface(BlurMaskSurfaceInfo, CommitCounter),
}

impl MaskInput {
    fn surface((mask, commit): (BlurMaskSurfaceInfo, CommitCounter), attached: bool) -> Self {
        if attached {
            Self::Bar(mask, commit)
        } else {
            Self::WithSurface(mask, commit)
        }
    }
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
    frame: Option<&FrameGeometry>,
    corner_radius_phys: f32,
    alpha: f32,
    mask: Option<&(BlurMaskSurfaceInfo, CommitCounter)>,
    ctx: &SceneRenderCtx,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: GlesRenderBackend,
{
    if (rects.is_empty() && frame.is_none()) || !ctx.blur_cfg.enabled {
        return;
    }
    let Some(ref sh) = ctx.shaders else {
        return;
    };
    let Some(ref pyramid) = ctx.pyramid else {
        return;
    };

    let alpha_bits = ((alpha.clamp(0.0, 1.0) * 1000.0).round() as u32) << 16;
    let mask_commit = mask.map(|(_, c)| *c).filter(|_| !ctx.strict_damage);
    let mask_surface = mask.map(|(m, _)| m.clone());

    // Explicit client blur regions stop at the seam. The glass strip
    // gets its own region, clipped to the same outer corners as the frame.
    let content = frame.map_or(surface_phys_bounds, |f| f.content);
    let regions = rects.iter().filter_map(|r| {
        let rx = origin_local.x + f64::from(r.loc.x) * scale_xy.0;
        let ry = origin_local.y + f64::from(r.loc.y) * scale_xy.1;
        let rw = f64::from(r.size.w.max(0)) * scale_xy.0;
        let rh = f64::from(r.size.h.max(0)) * scale_xy.1;
        let rect_phys = Rectangle::<f64, Logical>::new((rx, ry).into(), (rw, rh).into())
            .to_physical_precise_round::<_, i32>(ctx.scale);

        rect_phys.intersection(content)
    });
    for (idx, region) in frame
        .map(|f| f.header)
        .into_iter()
        .chain(regions)
        .enumerate()
    {
        let Some(bounded) = region.intersection(ctx.output_phys_geo) else {
            continue;
        };
        if bounded.size.w <= 0 || bounded.size.h <= 0 {
            continue;
        }

        // Damage and capture are region-local, but even a partial region at
        // a corner must be clipped against the full rounded surface.
        let state_key = (corner_radius_phys.round() as u32) ^ alpha_bits;
        let (id, commit) = blur_ids.live_id_and_commit(
            idx,
            state_key,
            (ctx.live_generation, mask_commit),
            bounded,
            surface_phys_bounds,
            &ctx.blur_cfg,
        );
        out.push(SooprRenderElement::from(LiveBlurElement {
            attached: Vec::new(),
            id,
            commit,
            phys_geometry: bounded,
            capture_bounds: ctx.capture_bounds(bounded),
            clip_origin_phys: surface_phys_bounds.loc,
            clip_size_phys: surface_phys_bounds.size,
            corner_radius_phys,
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

fn push_closing_windows<R>(
    renderer: &mut R,
    closing_windows: &mut [ClosingAnimation],
    layer: ClosingLayer,
    ws_offset: (f64, f64),
    any_anim_active: &mut bool,
    ctx: &SceneRenderCtx,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: GlesRenderBackend,
    R::TextureId: Clone + Send + 'static,
{
    let Some(ref sh) = ctx.shaders else {
        return;
    };

    for ClosingAnimation {
        frame: closing,
        track,
    } in closing_windows
    {
        if closing.layer != layer || closing.context_id != ctx.ctx_id {
            continue;
        }
        let (rect, opacity) = track.tick(ctx.now);
        if closing.last_sampled != Some((rect, opacity)) {
            closing.last_sampled = Some((rect, opacity));
            closing.commit.increment();
        }
        if !track.is_complete_at(ctx.now) {
            *any_anim_active = true;
        }

        let eff_alpha = (opacity * ctx.desktop_alpha).clamp(0.0, 1.0);
        if eff_alpha <= 0.001 {
            continue;
        }

        let attached = closing
            .effects
            .as_ref()
            .is_some_and(|e| e.fillets.is_some())
            && (ctx.bar_rect.height > ctx.bar_rect.width || flush_with_bar(ctx.bar_rect, rect));
        let mut snapped = rect;
        if attached {
            ctx.snap_attachment(&mut snapped);
        }
        let rail = attached && ctx.bar_rect.height > ctx.bar_rect.width;
        let local_x = snapped.x - ctx.output_loc.x + if rail { 0. } else { ws_offset.0 };
        let local_y = snapped.y - ctx.output_loc.y + ws_offset.1;
        let local = LogicalRect::new(local_x, local_y, rect.width, rect.height);
        let header = closing
            .effects
            .as_ref()
            .and_then(|effects| effects.header.as_ref());
        let height = if header.is_some() { HEADER_HEIGHT } else { 0 };
        let (sx, sy) = frame_scale(rect, closing.snapshot.frame_size, height);
        let frame = frame_geometry(
            local,
            height,
            closing.snapshot.win_geo_offset,
            closing.snapshot.geo_size_logical,
            ctx.scale,
        );
        let radius = closing.snapshot.corner_radius_logical * sx.min(sy);
        let corners = frame.corners(radius, closing.snapshot.border_width, ctx.frac_scale);
        let mut clip = corners.clip;
        clip.attachment = attached.then(|| ctx.bar_attachment());
        if let Some(cache) = header
            && let Ok(element) = cache.buffer.header(
                renderer,
                frame.header,
                eff_alpha,
                closing.commit,
                Some((sh, clip)),
            )
        {
            out.push(SooprRenderElement::from(element));
        }
        let tree_scale = frame.tree_scale;
        let phys_geometry = Rectangle::new(
            frame.surface,
            closing
                .snapshot
                .dst_logical
                .to_f64()
                .to_physical_precise_round(tree_scale),
        );
        let snapshot = ClosingSnapshotElement {
            id: closing.id.clone(),
            commit: closing.commit,
            snapshot: closing.snapshot.clone(),
            phys_geometry,
            alpha: eff_alpha,
            program: sh.clipped_surface.clone(),
            clip,
        };
        if let Some(crop) = CropRenderElement::from_element(snapshot, ctx.scale, frame.content) {
            out.push(SooprRenderElement::from(crop));
        }
        if let Some(effects) = closing.effects.as_mut() {
            if let Some(fillets) = effects.fillets.as_mut() {
                fillets.draw(renderer, frame.bounds, eff_alpha, ctx, out);
            }
            if ctx.blur_cfg.enabled && matches!(layer, ClosingLayer::Launcher(_)) {
                push_full_box_blur(
                    effects.blur,
                    &mut effects.blur_ids,
                    ctx.output_phys_geo,
                    0.,
                    eff_alpha,
                    None,
                    ctx,
                    out,
                );
            } else if ctx.blur_cfg.enabled && effects.blur != BlurMode::None {
                let (bounds, radius_phys) = (frame.bounds, clip.radius);
                let mask = effects.mask.clone().map(|mut info| {
                    info.dst = phys_geometry;
                    (info, closing.commit)
                });
                if effects.fillets.is_none()
                    && let Some(regions) = &effects.regions
                {
                    push_blur_regions_for_rects(
                        regions,
                        &mut effects.blur_ids,
                        frame.surface.to_f64().to_logical(ctx.scale),
                        (tree_scale.x / ctx.scale.x, tree_scale.y / ctx.scale.y),
                        bounds,
                        (height > 0).then_some(&frame),
                        radius_phys,
                        eff_alpha,
                        mask.as_ref(),
                        ctx,
                        out,
                    );
                } else {
                    push_full_box_blur(
                        effects.blur,
                        &mut effects.blur_ids,
                        bounds,
                        radius_phys,
                        eff_alpha,
                        mask.map(|mask| MaskInput::surface(mask, effects.fillets.is_some())),
                        ctx,
                        out,
                    );
                }
            }
            if ctx.shadow_cfg.enabled
                && !attached
                && let Some((shadow, focused)) = &mut effects.shadow
            {
                let params = ShadowParams::compute(
                    corners.outer,
                    corners.outer_radius,
                    &ctx.shadow_cfg,
                    ctx.sampled_theme.shadow_color,
                    *focused,
                    eff_alpha,
                    ctx.frac_scale,
                );
                out.push(SooprRenderElement::from(shadow.build_element(
                    &ctx.ctx_id,
                    &sh.shadow,
                    params,
                )));
            }
        }
    }
}

// A fast SHM upload consumes the attachment before Smithay builds a surface
// view. Its tree traversal can then skip the root. Only finish committed
// callbacks still left after send_frame, never the next pending commit.
fn finish_layer_callbacks(layer: WlrLayer, attrs: &mut SurfaceAttributes, frame_time: Duration) {
    if !matches!(layer, WlrLayer::Background | WlrLayer::Bottom) {
        return;
    }
    let millis = u32::try_from(frame_time.as_millis() & u128::from(u32::MAX)).unwrap_or_default();
    for callback in attrs.frame_callbacks.drain(..) {
        callback.done(millis);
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
        let level = layer.layer();
        compositor::with_states(layer.wl_surface(), |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            finish_layer_callbacks(level, attrs.current(), frame_time);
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
    source_size: Size<i32, Logical>,
    source_hotspot: Point<i32, Logical>,
    logical_size: Size<i32, Logical>,
}

#[derive(Default, Debug)]
pub struct CursorCache {
    // The default arrow and all named shapes share one generation across outputs.
    size: Option<u32>,
    theme: Option<&'static str>,
    dark: Option<bool>,
    buffers: std::cell::RefCell<AHashMap<CursorKey, CursorBuffer>>,
    large: AHashMap<CursorIcon, CursorBuffer>,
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
    pub fn configure(&mut self, size: Option<u32>, active: &soopr_ipc::ThemeGpuUniforms) {
        let dark = active.is_dark;
        // A selected preset takes precedence over an inherited desktop cursor.
        let managed = matches!(
            active.theme_name.as_str(),
            "catppuccin-mocha" | "catppuccin-latte"
        );
        if self.size != size || self.dark != Some(dark) || self.theme.is_some() != managed {
            self.size = size;
            self.dark = Some(dark);
            self.theme = managed.then(|| cursor_theme("", dark));
            self.buffers.get_mut().clear();
            self.large.clear();
        }
    }

    // The source is independent of the animation target (up to 1000 px).
    // Cache the largest themed frame or a bounded 320px procedural fallback.
    fn large(&mut self, icon: CursorIcon, dark: bool) -> CursorBuffer {
        self.large
            .entry(icon)
            .or_insert_with(|| create_cursor_buffer(1., dark, icon, Some(320), self.theme, true))
            .clone()
    }

    pub fn resolve(
        &self,
        status: &CursorImageStatus,
        scale: f64,
        dark: bool,
        default: Option<&CursorBuffer>,
    ) -> Option<CursorBuffer> {
        let icon = named_icon(status)?;
        // KMS preloads an arrow at the session size. A live override must bypass it.
        if self.size.is_none()
            && self.theme.is_none()
            && icon == CursorIcon::Default
            && let Some(buffer) = default
        {
            return Some(buffer.clone());
        }
        let key = CursorKey {
            dark,
            icon,
            scale_milli: (scale.clamp(0.25, soopr_config::schema::MAX_OUTPUT_SCALE) * 1000.0)
                .round() as u32,
        };
        let mut buffers = self.buffers.try_borrow_mut().ok()?;
        Some(
            buffers
                .entry(key)
                .or_insert_with(|| {
                    create_cursor_buffer(scale, dark, icon, self.size, self.theme, false)
                })
                .clone(),
        )
    }
}

fn cursor_names(icon: &CursorIcon) -> impl Iterator<Item = &str> {
    std::iter::once(icon.name()).chain(icon.alt_names().iter().copied())
}

fn cursor_theme(name: &str, is_dark: bool) -> &str {
    if matches!(
        name,
        "" | "catppuccin-mocha-light-cursors" | "catppuccin-latte-dark-cursors"
    ) {
        if is_dark {
            "catppuccin-mocha-light-cursors"
        } else {
            "catppuccin-latte-dark-cursors"
        }
    } else {
        name
    }
}

fn themed_cursor(
    size: u32,
    scale: f64,
    name: &str,
    icon: CursorIcon,
    largest: bool,
) -> Option<CursorBuffer> {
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
    let target = (f64::from(size) * scale).round() as u32;
    let image = images
        .into_iter()
        .filter(|i| {
            (1..=512).contains(&i.width)
                && (1..=512).contains(&i.height)
                && i.xhot < i.width
                && i.yhot < i.height
        })
        .min_by_key(|i| {
            if largest {
                u32::MAX - i.width.max(i.height)
            } else {
                i.size.abs_diff(target)
            }
        })?;
    // XCursor nominal sizes are only for frame selection. The actual frame
    // can be rectangular or larger than its nominal size.
    cursor_frame(
        &image.pixels_rgba,
        (image.width as i32, image.height as i32).into(),
        (image.xhot as i32, image.yhot as i32).into(),
        size,
        scale,
    )
}

fn cursor_frame(
    pixels: &[u8],
    source: Size<i32, Logical>,
    hotspot: Point<i32, Logical>,
    size: u32,
    scale: f64,
) -> Option<CursorBuffer> {
    // Buffer scale is one. Always sample the entire bitmap, scaling only
    // the destination and mapping each hotspot axis to its rounded extent.
    let len = source.w.checked_mul(source.h)?.checked_mul(4)?;
    if pixels.len() != usize::try_from(len).ok()? {
        return None;
    }
    let (logical_size, physical) = cursor_geometry(source, hotspot, size, scale);
    Some(CursorBuffer {
        buffer: MemoryRenderBuffer::from_slice(
            pixels,
            Fourcc::Argb8888,
            (source.w, source.h),
            1,
            Transform::Normal,
            None,
        ),
        hotspot: physical,
        source_hotspot: hotspot,
        source_size: source,
        logical_size,
    })
}

// Map the original (unrounded) hotspot directly into the destination pixel grid.
fn cursor_geometry(
    source: Size<i32, Logical>,
    hotspot: Point<i32, Logical>,
    size: u32,
    scale: f64,
) -> (Size<i32, Logical>, Point<i32, Physical>) {
    let factor = f64::from(size) / f64::from(source.w.max(source.h));
    let logical = |n| (f64::from(n) * factor).round().max(1.0) as i32;
    let dst = Size::from((logical(source.w), logical(source.h)));
    let physical = |pos, src, dest| {
        let extent = (f64::from(dest) * scale).round().max(1.0);
        (f64::from(pos) * extent / f64::from(src))
            .round()
            .min(extent - 1.0) as i32
    };
    (
        dst,
        (
            physical(hotspot.x, source.w, dst.w),
            physical(hotspot.y, source.h, dst.h),
        )
            .into(),
    )
}

pub(crate) fn cursor_size(size: Option<u32>) -> u32 {
    size.or_else(|| std::env::var("XCURSOR_SIZE").ok()?.parse().ok())
        .filter(|s| *s > 0)
        .unwrap_or(soopr_config::schema::DEFAULT_CURSOR_SIZE)
}

pub fn create_default_cursor_buffer(scale: f64, is_dark: bool) -> CursorBuffer {
    create_cursor_buffer(scale, is_dark, CursorIcon::Default, None, None, false)
}

/// Resolve once per output scale. Keep the built-in arrow for minimal systems.
#[must_use]
fn create_cursor_buffer(
    scale: f64,
    is_dark: bool,
    icon: CursorIcon,
    size: Option<u32>,
    theme: Option<&str>,
    largest: bool,
) -> CursorBuffer {
    let size = cursor_size(size).clamp(1, if largest { 320 } else { 128 });
    let scale = scale.clamp(0.25, soopr_config::schema::MAX_OUTPUT_SCALE);
    let dim = (f64::from(size) * scale).round().max(1.0) as i32;
    let configured = std::env::var("XCURSOR_THEME").unwrap_or_default();
    let name = theme.unwrap_or_else(|| cursor_theme(&configured, is_dark));
    if let Some(cursor) = themed_cursor(size, scale, name, icon, largest) {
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

    let side = size as i32;
    CursorBuffer {
        hotspot: Point::default(),
        source_hotspot: Point::default(),
        source_size: (dim, dim).into(),
        logical_size: (side, side).into(),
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
mod tests {
    #[test]
    fn concentric_frame_survives_fractional_resize_and_thick_borders() {
        use super::{LogicalRect, frame_geometry};
        for scale in [1., 1.2, 1.25, 1.5, 1.75, 2.] {
            for factor in [0.16, 0.85, 1., 1.012] {
                let rect = LogicalRect::new(-7.42, 14.37, 357. * factor, 28. + 151. * factor);
                let frame = frame_geometry(rect, 28, (17, 23).into(), (357., 151.), scale.into());
                assert_eq!(
                    frame.header.loc.y + frame.header.size.h,
                    frame.content.loc.y
                );
                assert_eq!(
                    frame.surface
                        + smithay::utils::Point::<i32, smithay::utils::Logical>::from((17, 23))
                            .to_physical_precise_round(frame.tree_scale),
                    frame.content.loc
                );
                for radius in [0., 1., 10., 24., 500.] {
                    for border in [0., 2., 5.] {
                        let corners = frame.corners(radius * factor, border, scale);
                        let b = (border * scale).round();
                        let r = f64::from(corners.clip.radius);
                        assert_eq!(corners.clip.bounds, frame.bounds);
                        assert!(r <= f64::from(frame.bounds.size.h.min(frame.bounds.size.w)) / 2.);
                        assert!(
                            (r - (radius * factor * scale - b)
                                .clamp(0., f64::from(frame.bounds.size.h) / 2.))
                            .abs()
                                < 0.0001
                        );
                        if r > 0. {
                            assert!(
                                ((corners.outer.x + corners.outer_radius) * scale
                                    - (f64::from(frame.bounds.loc.x) + r))
                                    .abs()
                                    < 0.0001
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn radius_sweep_ignores_csd_insets_and_unacknowledged_client_sizes() {
        let rect = super::LogicalRect::new(7.2, 4.8, 520., 360.);
        for header in [0, 28] {
            let scale = super::frame_scale(rect, (520., 360.), header);
            for committed in [(729., 780.), (520., 360.), (410., 240.)] {
                let frame =
                    super::frame_geometry(rect, header, (26, 23).into(), committed, 1.25.into());
                for r in 0..=24 {
                    let radius = f64::from(r);
                    let (_, logical, _) = super::window_radii(None, radius, scale, 1.25);
                    let corners = frame.corners(logical, 2.4, 1.25);
                    assert_eq!(corners.outer_radius, radius);
                    assert_eq!(corners.clip.radius, (radius * 1.25 - 3.).max(0.) as f32);
                }
            }
        }
    }

    #[test]
    fn only_subsurfaces_overlapping_a_frame_corner_need_rounding() {
        use super::{LogicalRect, Rectangle, frame_geometry};
        let rect = LogicalRect::new(14., 22., 400., 320.);
        for header in [0, 28] {
            let frame = frame_geometry(rect, header, (0, 0).into(), (400., 320.), 1.25.into());
            let clip = frame.corners(24., 2.4, 1.25).clip;
            let child = |x, y| {
                Rectangle::new(
                    frame.content.loc + super::Point::from((x, y)),
                    (10, 10).into(),
                )
            };
            let bottom = frame.content.size.h - 10;
            assert_eq!(clip.touches_corner(child(0, 0)), header == 0);
            assert_eq!(clip.touches_corner(child(490, 0)), header == 0);
            assert!(!clip.touches_corner(child(100, 0)));
            assert!(!clip.touches_corner(child(0, 60)));
            assert!(!clip.touches_corner(child(90, 70)));
            assert!(clip.touches_corner(child(490, bottom)));
            assert!(clip.touches_corner(child(0, bottom)));
            assert!(
                !frame
                    .corners(0., 2., 1.25)
                    .clip
                    .touches_corner(frame.content)
            );
        }
    }

    #[test]
    fn launcher_blur_is_edge_to_edge_at_fractional_scale() {
        use super::{LogicalRect, Scale, glass_bounds};
        let rect = LogicalRect::new(0., 0., 1280., 800.);
        let (bounds, r) = glass_bounds(rect, 0., Scale::from(1.5));
        assert_eq!(bounds.loc, (0, 0).into());
        assert_eq!(bounds.size, (1920, 1200).into());
        assert_eq!(r, 0.);
    }

    #[test]
    fn bar_fallback_uses_the_configured_exclusive_edge() {
        use super::{LogicalRect, Point, Rectangle, reserved_bar};
        use soopr_config::BarPosition;
        let origin = Point::from((-1024, 50));
        let zone = Rectangle::new((44, 35).into(), (980, 733).into());
        assert_eq!(
            reserved_bar(origin, zone, BarPosition::Left),
            LogicalRect::new(-1024., 85., 44., 733.)
        );
        assert_eq!(
            reserved_bar(origin, zone, BarPosition::Top),
            LogicalRect::new(-980., 50., 980., 35.)
        );
    }

    #[test]
    fn rail_crop_and_blur_start_at_the_same_physical_pixel() -> Result<(), String> {
        use super::{LogicalRect, Rectangle, Scale, flush_with_bar, frame_geometry, glass_bounds};
        let bar = LogicalRect::new(-991., 10., 37., 700.);
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let edge = crate::shell::osd::snapped_edge(bar.x, bar.width, -1000., scale);
            let seam = ((edge + 1000.) * scale).round() as i32;
            let target = LogicalRect::new(-954., 264., 340., 420.);
            assert!(flush_with_bar(bar, target));
            let local = LogicalRect {
                x: edge + 1000.,
                ..target
            };
            let frame = frame_geometry(
                local,
                0,
                (16, 24).into(),
                (local.width, local.height),
                Scale::from(scale),
            );
            let blur = glass_bounds(local, 0., Scale::from(scale)).0;
            let padded = Rectangle::new(frame.surface, (900, 1050).into());
            assert!(padded.loc.x < seam);
            let paint = padded.intersection(frame.content).ok_or("empty crop")?;
            assert_eq!(paint.loc.x, seam);
            assert_eq!(paint, blur);
        }
        Ok(())
    }

    #[test]
    fn only_direct_flush_waybar_tooltips_get_fillets() {
        use super::{LogicalRect, snapped_bar_bottom, waybar_tooltip};
        let bar = LogicalRect::new(1930., 9., 1240., 27.);
        let tip = LogicalRect::new(2540., 36., 208., 42.);
        assert!(waybar_tooltip("waybar", true, bar, tip));
        assert!(!waybar_tooltip("waybar", false, bar, tip));
        assert!(!waybar_tooltip("other", true, bar, tip));
        for rect in [
            LogicalRect { y: 37., ..tip },
            LogicalRect { x: 34., ..tip },
            LogicalRect { height: 0., ..tip },
            LogicalRect { y: 35., ..tip },
        ] {
            assert!(!waybar_tooltip("waybar", true, bar, rect));
        }
        assert_eq!(snapped_bar_bottom(bar, 0., 1.5) * 1.5, 55.);
        let rail = LogicalRect::new(-992., 10., 36., 700.);
        let tip = LogicalRect::new(-956., 350., 208., 42.);
        assert!(waybar_tooltip("soopr-left", true, rail, tip));
        for offset in [-1., 1.] {
            assert!(!waybar_tooltip(
                "waybar",
                true,
                rail,
                LogicalRect {
                    x: tip.x + offset,
                    ..tip
                }
            ));
        }
        let pivot = super::BarMotion::pivot(
            rail,
            tip,
            (-978., 371.).into(),
            soopr_config::schema::WindowAnchor::TopCursor,
        );
        for motion in [super::BarMotion::Open, super::BarMotion::Retract] {
            let compact = motion.compact(tip, pivot);
            assert_eq!(compact.x, tip.x);
            assert_eq!(compact.center().1, tip.center().1);
        }
    }

    #[test]
    fn waybar_popup_and_control_center_repaint_through_retract() -> Result<(), String> {
        use super::{BarMotion, BlurMode, Duration, LogicalRect, bar_style};
        use crate::{backend::RedrawState, state::needs_animation_frame};
        let cfg = soopr_config::parse_and_validate_str(
            include_str!("../../../../defaults/soopr.toml"),
            std::path::Path::new("soopr.toml"),
        )
        .map_err(|e| e.to_string())?;
        let anim = &cfg.config.animations;
        let rules = &cfg.rules;
        assert!(bar_style(rules, "waybar", true).is_none());
        assert!(bar_style(rules, "swaync-notification-window", true).is_none());
        assert!(bar_style(rules, "other", false).is_none());
        // The selector only accepts the root namespace and role, so an unset
        // (full) input region takes exactly the same path as an empty one.
        for (name, layer, radius) in [("waybar", false, 12.), ("swaync-control-center", true, 18.)]
        {
            let style = bar_style(rules, name, layer).ok_or("missing bar animation")?;
            assert_eq!(style.blur, BlurMode::Live);
            assert_eq!(style.radius, radius);
            let target = LogicalRect::new(12., 35., 240., 60.);
            let duration = BarMotion::Open.duration(anim);
            let pivot = (38., 0.).into();
            let mut opened = Some(Duration::ZERO);
            let needs = |active| needs_animation_frame(active, true, &RedrawState::Idle);
            for now in [Duration::ZERO, duration / 2, duration] {
                let (rect, alpha) =
                    BarMotion::sample_open(&mut opened, target, pivot, now, duration);
                assert_eq!(needs(opened.is_some()), now < duration);
                let scale = (rect.width / target.width, rect.height / target.height);
                let (_, _, clip_radius) = super::window_radii(Some(radius), 0., scale, 1.5);
                let bounds = smithay::utils::Size::from((
                    (rect.width * 1.5).round() as i32,
                    (rect.height * 1.5).round() as i32,
                ));
                let blur_radius =
                    super::blur::layer_radius_phys(radius * scale.0.min(scale.1), 1.5, bounds);
                assert_eq!(clip_radius, blur_radius);
                if now.is_zero() {
                    assert_eq!((bounds.w, bounds.h), (137, 25));
                }
                if now.is_zero() {
                    assert_eq!(alpha, 0.);
                    assert_eq!(rect, BarMotion::Open.compact(target, pivot));
                } else if now == duration {
                    assert_eq!((rect, alpha), (target, 1.));
                } else {
                    assert!((0.0..1.).contains(&alpha));
                }
            }
            let close = BarMotion::Retract.duration(anim);
            let track = BarMotion::Retract.track(
                target,
                BarMotion::Retract.compact(target, pivot),
                1.,
                duration,
                close,
            );
            assert!(needs(!track.is_complete_at(duration + close / 2)));
            assert!(!needs(!track.is_complete_at(duration + close)));
            assert!(!needs_animation_frame(true, false, &RedrawState::Idle));
            assert!(!needs_animation_frame(true, true, &RedrawState::Queued));
        }
        Ok(())
    }

    #[test]
    fn header_is_translucent_rounded_and_hover_changes_each_button() -> Result<(), String> {
        use super::{HeaderStyle, header_paint};
        let mut style = HeaderStyle {
            width: 300,
            controls_width: 300.,
            scale: 1.5,
            radius: 14.,
            hover: None,
            maximized: false,
            surface: super::native::Surface::new(
                &Default::default(),
                &Default::default(),
                soopr_config::schema::LiquidLevel::Full,
            ),
        };
        let draw = |style: &HeaderStyle| {
            header_paint::draw(style, "Terminal — λ 🦀").ok_or("drawing header failed")
        };
        let (pixels, size) = draw(&style)?;
        assert_eq!(size, (450, 42));
        assert_eq!(pixels.get(3), Some(&0));
        assert!(matches!(pixels.get(450 * 4 * 20 + 3), Some(1..=254)));
        style.maximized = true;
        assert_ne!(draw(&style)?.0, pixels);
        style.maximized = false;
        for scale in [1., 1.2, 1.25, 1.5] {
            style.scale = scale;
            style.hover = None;
            let (base, (width, height)) = draw(&style)?;
            for (action, x) in super::header_buttons(f64::from(style.width)) {
                style.hover = Some(action);
                let hovered = draw(&style)?.0;
                let sample =
                    ((height / 2 * width + ((x + 7.) * scale).round() as i32) * 4 + 3) as usize;
                assert_ne!(hovered.get(sample), base.get(sample), "{scale} {action:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn clock_rule_controls_clip_border_and_blur() {
        assert_eq!(
            super::window_radii(Some(20.), 8., (1., 1.), 1.5),
            (20., 20., 30.)
        );
        assert_eq!(
            super::window_radii(Some(20.), 8., (0.8, 0.9), 1.25),
            (20., 16., 20.)
        );
    }

    use super::{CursorIcon, CursorImageStatus, WlSurface, cursor_names, named_icon};
    use smithay::reexports::wayland_server::protocol::wl_callback::{self, WlCallback};
    use smithay::reexports::wayland_server::{
        Client, DataInit, Dispatch, Display, DisplayHandle, protocol::wl_surface,
    };

    #[test]
    fn enlarged_cursor_maps_the_source_hotspot_once() {
        for target in [450, 1000] {
            let (size, hotspot) =
                super::cursor_geometry((64, 64).into(), (32, 32).into(), target, 1.);
            let output = smithay::utils::Rectangle::from_size((1920, 1080).into());
            for x in [0, 1919] {
                for y in [0, 1079] {
                    let pointer = smithay::utils::Point::from((x, y));
                    let rect =
                        smithay::utils::Rectangle::new(pointer - hotspot, (size.w, size.h).into());
                    assert_eq!(rect.loc + hotspot, pointer);
                    assert!(
                        rect.intersection(output)
                            .is_some_and(|clip| clip.contains(pointer)
                                && clip.size.w < size.w
                                && clip.size.h < size.h)
                    );
                }
            }
        }
        let (size, hotspot) = super::cursor_geometry((96, 64).into(), (17, 9).into(), 300, 1.25);
        assert_eq!(size, (300, 200).into());
        assert_eq!(hotspot, (66, 35).into());
        let (size, hotspot) = super::cursor_geometry((24, 24).into(), (4, 6).into(), 300, 1.);
        assert_eq!(size, (300, 300).into());
        assert_eq!(hotspot, (50, 75).into());
    }

    #[test]
    fn cursor_48_samples_the_full_frame_and_scales_the_hotspot() -> Result<(), String> {
        for (width, height, scale, expected) in [
            (32, 32, 1.0, (24, 12)),
            (48, 48, 1.25, (30, 15)),
            (80, 96, 2.0, (40, 24)),
        ] {
            let pixels = vec![255; (width * height * 4) as usize];
            let mut cursor = super::cursor_frame(
                &pixels,
                (width, height).into(),
                (width / 2, height / 4).into(),
                48,
                scale,
            )
            .ok_or("invalid frame")?;
            assert_eq!(cursor.source_size, (width, height).into());
            cursor.buffer.render().draw(|data| {
                assert_eq!(data.len(), pixels.len());
                assert_eq!(data.last(), Some(&255));
                Ok::<_, String>(Vec::new())
            })?;
            assert_eq!(cursor.logical_size.h, 48);
            assert_eq!(cursor.hotspot, expected.into());
        }
        Ok(())
    }

    #[test]
    fn reload_replaces_named_and_preloaded_cursors() -> Result<(), String> {
        let (_events, _display, mut state) = super::State::new_headless_for_test()?;
        let arrow = CursorImageStatus::default_named();
        let hand = CursorImageStatus::Named(CursorIcon::Pointer);
        let old = super::create_default_cursor_buffer(1.0, true);
        for (size, dark) in [(24, true), (36, true), (48, true), (48, false)] {
            state.core.active_theme.is_dark = dark;
            state.core.active_theme.theme_name = if dark {
                "catppuccin-mocha"
            } else {
                "catppuccin-latte"
            }
            .into();
            let mut config = soopr_config::ValidatedConfig::default();
            std::sync::Arc::make_mut(&mut config.config)
                .theme
                .cursor_size = Some(size);
            state.apply_validated_config(config);
            if !dark {
                // Theme IPC queues a redraw without requiring another size edit.
                state.schedule_all_outputs_redraw();
            }
            let cache = &state.core.capture.cursors;
            assert_eq!(cache.size, Some(size));
            assert_eq!(cache.theme, Some(super::cursor_theme("", dark)));
            assert!(cache.buffers.borrow().is_empty());
            for status in [&arrow, &hand] {
                let buffer = cache
                    .resolve(status, 1.0, dark, Some(&old))
                    .ok_or("cursor missing")?;
                assert_eq!(
                    buffer.logical_size.w.max(buffer.logical_size.h),
                    size as i32
                );
            }
            assert_eq!(cache.buffers.borrow().len(), 2);
        }
        let mocha = "catppuccin-mocha-light-cursors";
        let latte = "catppuccin-latte-dark-cursors";
        assert_eq!(super::cursor_theme(mocha, false), latte);
        assert_eq!(super::cursor_theme(latte, true), mocha);
        Ok(())
    }

    struct TestServer;
    impl Dispatch<WlCallback, ()> for TestServer {
        fn request(
            _: &mut Self,
            _: &Client,
            _: &WlCallback,
            _: wl_callback::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
        }
    }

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

    #[test]
    fn consecutive_background_commits_finish_frames_across_vblank() -> Result<(), String> {
        use super::{Duration, State, SurfaceAttributes, WlrLayer, finish_layer_callbacks};
        use crate::{backend::RedrawState, render::blur::OutputBlurState};
        use smithay::reexports::{calloop::EventLoop, wayland_server::Resource};

        let event_loop = EventLoop::<State>::try_new().map_err(|e| e.to_string())?;
        let display = Display::<TestServer>::new().map_err(|e| e.to_string())?;
        let mut handle = display.handle();
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
        let client = handle
            .insert_client(socket, std::sync::Arc::new(()))
            .map_err(|e| e.to_string())?;
        let mut attrs = SurfaceAttributes::default();
        let mut blur = OutputBlurState::default();
        let mut redraw = RedrawState::Idle;
        for (tick, level) in [
            (0, WlrLayer::Background),
            (16, WlrLayer::Background),
            (32, WlrLayer::Bottom),
        ] {
            let now = Duration::from_millis(tick);
            let callback = client
                .create_resource::<WlCallback, _, TestServer>(&handle, 1, ())
                .map_err(|e| e.to_string())?;
            attrs.frame_callbacks.push(callback.clone());
            blur.on_background_commit(now);
            assert!(std::mem::take(&mut blur.full_damage_pending));
            assert!(std::mem::take(&mut blur.xray_dirty));
            if !redraw.queue_redraw(&event_loop.handle()) {
                assert!(redraw.on_vblank());
            }
            assert!(matches!(redraw, RedrawState::Queued));
            finish_layer_callbacks(level, &mut attrs, now);
            assert!(!callback.is_alive());
            assert!(attrs.frame_callbacks.is_empty());
            redraw.mark_waiting_for_vblank();
        }
        Ok(())
    }
}
