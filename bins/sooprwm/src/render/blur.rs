use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use ahash::AHashMap;
use glam::{Affine2, Mat3, Vec2, Vec3};
use smallvec::SmallVec;
use smithay::{
    backend::renderer::{
        ErasedContextId, FrameContext, Texture,
        element::{
            Element, Id, Kind, RenderElement, UnderlyingStorage,
            surface::{
                WaylandSurfaceRenderElement, WaylandSurfaceTexture,
                render_elements_from_surface_tree,
            },
        },
        gles::{GlesError, GlesRenderer, GlesTexture, ffi},
        utils::{CommitCounter, OpaqueRegions},
    },
    desktop::LayerSurface as DesktopLayerSurface,
    utils::{
        Buffer as BufferCoord, Logical, Physical, Point, Rectangle, Scale, Size, Transform,
        user_data::UserDataMap,
    },
    wayland::compositor,
};
use soopr_config::BlurConfig;

use crate::{
    protocols::layer::FastShmLayerTexture,
    render::shaders::{GlesRenderBackend, KawaseRawPrograms},
};

/// Clamps configured blur `passes` into `[1, min(8, floor(log2(min(w, h))))]` and computes
/// `fbo_depth = passes.min(4)` (`02_WM_SPEC.md` §2.3D & Architectural Invariant #7).
#[must_use]
pub fn clamp_blur_passes(cfg_passes: u32, phys_w: i32, phys_h: i32) -> (u8, u8) {
    let min_dim = u32::try_from(phys_w.min(phys_h).max(2)).unwrap_or(2);
    let max_by_dim = u8::try_from(min_dim.ilog2()).unwrap_or(8).max(1);
    let clamped = u8::try_from(cfg_passes.clamp(1, 8))
        .unwrap_or(8)
        .min(max_by_dim)
        .max(1);
    let fbo_depth = clamped.min(4);
    (clamped, fbo_depth)
}

/// Computes the explicit physical damage expansion radius `R_phys` mitigating `Smithay#1363`
/// (`02_WM_SPEC.md` §2.3D line 338).
#[must_use]
pub fn compute_blur_expand_radius_phys(offset: f64, fbo_depth: u8, scale: f64) -> i32 {
    let safe_offset = if offset.is_finite() {
        offset.clamp(0.0, 16.0)
    } else {
        3.0
    };
    let safe_scale = if scale.is_finite() && scale >= 0.25 {
        scale
    } else {
        1.0
    };
    let depth_pow = f64::from(1_u32 << u32::from(fbo_depth.min(4)));
    ((1.0 + safe_offset) * depth_pow * safe_scale).ceil() as i32
}

/// Action taken by [`OutputBlurState`] when evaluating Xray background cache updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XrayRebuildPolicy {
    RebuildNow,
    SkipThrottled,
    FallbackLive,
    Disable,
}

/// Zero-allocation 8-slot ring-buffer detector identifying animated wallpapers (`> 3` commits
/// inside `200 ms`, e.g., `awww` GIF/APNG or `mpvpaper`, `02_WM_SPEC.md` §2.3D).
#[derive(Debug, Clone)]
pub struct AnimatedWallpaperDetector {
    timestamps: [Duration; 8],
    head: usize,
    len: usize,
    pub is_animated: bool,
    pub last_xray_rebuild: Duration,
}

impl Default for AnimatedWallpaperDetector {
    fn default() -> Self {
        Self {
            timestamps: [Duration::ZERO; 8],
            head: 0,
            len: 0,
            is_animated: false,
            last_xray_rebuild: Duration::ZERO,
        }
    }
}

impl AnimatedWallpaperDetector {
    const WINDOW: Duration = Duration::from_millis(200);
    const IDLE_RESET: Duration = Duration::from_millis(500);
    const THROTTLE_PERIOD: Duration = Duration::from_millis(33);

    /// Records a `Layer::Background` commit timestamp and updates `is_animated`.
    pub fn record_commit(&mut self, now: Duration) {
        let mut any_prior_within_idle = false;
        for idx in 0..self.len {
            if let Some(&ts) = self.timestamps.get(idx)
                && now.saturating_sub(ts) <= Self::IDLE_RESET
            {
                any_prior_within_idle = true;
                break;
            }
        }

        if let Some(slot) = self.timestamps.get_mut(self.head) {
            *slot = now;
        }
        self.head = (self.head + 1) % self.timestamps.len();
        self.len = (self.len + 1).min(self.timestamps.len());

        let mut recent_count = 0_usize;
        for idx in 0..self.len {
            if let Some(&ts) = self.timestamps.get(idx)
                && now.saturating_sub(ts) <= Self::WINDOW
            {
                recent_count += 1;
            }
        }
        if recent_count > 3 {
            self.is_animated = true;
        } else if !any_prior_within_idle {
            self.is_animated = false;
        }
    }

    #[must_use]
    pub fn evaluate_policy(&self, now: Duration, policy_str: &str) -> XrayRebuildPolicy {
        if !self.is_animated {
            return XrayRebuildPolicy::RebuildNow;
        }
        match policy_str.trim().to_ascii_lowercase().as_str() {
            "live" => XrayRebuildPolicy::FallbackLive,
            "disable" => XrayRebuildPolicy::Disable,
            _ => {
                if now.saturating_sub(self.last_xray_rebuild) >= Self::THROTTLE_PERIOD {
                    XrayRebuildPolicy::RebuildNow
                } else {
                    XrayRebuildPolicy::SkipThrottled
                }
            }
        }
    }
}

/// Single pre-allocated offscreen `GL_RGBA8` texture + persistent GL framebuffer level.
#[derive(Debug, Clone, Copy)]
pub struct BlurFboLevel {
    pub fbo: ffi::types::GLuint,
    pub tex: ffi::types::GLuint,
    pub width: i32,
    pub height: i32,
}

impl BlurFboLevel {
    unsafe fn alloc(gl: &ffi::Gles2, width: i32, height: i32) -> Result<Self, GlesError> {
        let w = width.max(1);
        let h = height.max(1);
        // SAFETY: `gl` is bound to an active current EGL context.
        unsafe {
            let mut tex = 0_u32;
            gl.GenTextures(1, &mut tex);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(
                ffi::TEXTURE_2D,
                ffi::TEXTURE_WRAP_S,
                ffi::CLAMP_TO_EDGE as i32,
            );
            gl.TexParameteri(
                ffi::TEXTURE_2D,
                ffi::TEXTURE_WRAP_T,
                ffi::CLAMP_TO_EDGE as i32,
            );
            gl.TexImage2D(
                ffi::TEXTURE_2D,
                0,
                ffi::RGBA8 as i32,
                w,
                h,
                0,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                std::ptr::null(),
            );
            gl.BindTexture(ffi::TEXTURE_2D, 0);

            let mut fbo = 0_u32;
            gl.GenFramebuffers(1, &mut fbo);
            gl.BindFramebuffer(ffi::FRAMEBUFFER, fbo);
            gl.FramebufferTexture2D(
                ffi::FRAMEBUFFER,
                ffi::COLOR_ATTACHMENT0,
                ffi::TEXTURE_2D,
                tex,
                0,
            );
            let status = gl.CheckFramebufferStatus(ffi::FRAMEBUFFER);
            gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);

            if status != ffi::FRAMEBUFFER_COMPLETE {
                gl.DeleteFramebuffers(1, &fbo);
                gl.DeleteTextures(1, &tex);
                return Err(GlesError::FramebufferBindingError);
            }

            Ok(Self {
                fbo,
                tex,
                width: w,
                height: h,
            })
        }
    }

    unsafe fn destroy(&self, gl: &ffi::Gles2) {
        // SAFETY: Handles were allocated on this GL context and are freed once.
        unsafe {
            let fbo = self.fbo;
            let tex = self.tex;
            if fbo != 0 {
                gl.DeleteFramebuffers(1, &fbo);
            }
            if tex != 0 {
                gl.DeleteTextures(1, &tex);
            }
        }
    }
}

/// Pre-allocated per-output Dual Kawase pyramid (`W x H` capture + 4 shrink levels `W/2..W/16` +
/// bounce + live result + cached Xray wallpaper texture). Allocated ONLY on output init / mode resize.
#[derive(Debug)]
pub struct PyramidGpuHandles {
    pub context_id: ErasedContextId,
    pub fb_size: Size<i32, Physical>,
    pub capture: BlurFboLevel,
    pub levels: [BlurFboLevel; 4],
    pub bounce: BlurFboLevel,
    pub live_result: BlurFboLevel,
    pub xray: BlurFboLevel,
    pub quad_vbo: ffi::types::GLuint,
    pub unit_quad_vbo: ffi::types::GLuint,
}

impl PyramidGpuHandles {
    pub fn allocate(
        renderer: &mut GlesRenderer,
        fb_size: Size<i32, Physical>,
    ) -> Result<Self, GlesError> {
        let ctx_id = smithay::backend::renderer::Renderer::context_id(renderer).erased();
        let w = fb_size.w.max(1);
        let h = fb_size.h.max(1);

        renderer.with_context(|gl| {
            // SAFETY: `gl` is made current by `GlesRenderer::with_context`.
            unsafe {
                let capture = BlurFboLevel::alloc(gl, w, h)?;
                let l0 = match BlurFboLevel::alloc(gl, (w / 2).max(1), (h / 2).max(1)) {
                    Ok(lvl) => lvl,
                    Err(e) => {
                        capture.destroy(gl);
                        return Err(e);
                    }
                };
                let l1 = match BlurFboLevel::alloc(gl, (w / 4).max(1), (h / 4).max(1)) {
                    Ok(lvl) => lvl,
                    Err(e) => {
                        capture.destroy(gl);
                        l0.destroy(gl);
                        return Err(e);
                    }
                };
                let l2 = match BlurFboLevel::alloc(gl, (w / 8).max(1), (h / 8).max(1)) {
                    Ok(lvl) => lvl,
                    Err(e) => {
                        capture.destroy(gl);
                        l0.destroy(gl);
                        l1.destroy(gl);
                        return Err(e);
                    }
                };
                let l3 = match BlurFboLevel::alloc(gl, (w / 16).max(1), (h / 16).max(1)) {
                    Ok(lvl) => lvl,
                    Err(e) => {
                        capture.destroy(gl);
                        l0.destroy(gl);
                        l1.destroy(gl);
                        l2.destroy(gl);
                        return Err(e);
                    }
                };
                let bounce = match BlurFboLevel::alloc(gl, l3.width, l3.height) {
                    Ok(lvl) => lvl,
                    Err(e) => {
                        capture.destroy(gl);
                        l0.destroy(gl);
                        l1.destroy(gl);
                        l2.destroy(gl);
                        l3.destroy(gl);
                        return Err(e);
                    }
                };
                let live_result = match BlurFboLevel::alloc(gl, l0.width, l0.height) {
                    Ok(lvl) => lvl,
                    Err(e) => {
                        capture.destroy(gl);
                        l0.destroy(gl);
                        l1.destroy(gl);
                        l2.destroy(gl);
                        l3.destroy(gl);
                        bounce.destroy(gl);
                        return Err(e);
                    }
                };
                let xray = match BlurFboLevel::alloc(gl, l0.width, l0.height) {
                    Ok(lvl) => lvl,
                    Err(e) => {
                        capture.destroy(gl);
                        l0.destroy(gl);
                        l1.destroy(gl);
                        l2.destroy(gl);
                        l3.destroy(gl);
                        bounce.destroy(gl);
                        live_result.destroy(gl);
                        return Err(e);
                    }
                };

                let quad_verts: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
                let unit_verts: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
                let mut vbos = [0_u32; 2];
                gl.GenBuffers(2, vbos.as_mut_ptr());
                let [quad_vbo, unit_quad_vbo] = vbos;

                gl.BindBuffer(ffi::ARRAY_BUFFER, quad_vbo);
                gl.BufferData(
                    ffi::ARRAY_BUFFER,
                    std::mem::size_of_val(&quad_verts) as isize,
                    quad_verts.as_ptr().cast(),
                    ffi::STATIC_DRAW,
                );
                gl.BindBuffer(ffi::ARRAY_BUFFER, unit_quad_vbo);
                gl.BufferData(
                    ffi::ARRAY_BUFFER,
                    std::mem::size_of_val(&unit_verts) as isize,
                    unit_verts.as_ptr().cast(),
                    ffi::STATIC_DRAW,
                );
                gl.BindBuffer(ffi::ARRAY_BUFFER, 0);

                Ok(Self {
                    context_id: ctx_id,
                    fb_size: Size::from((w, h)),
                    capture,
                    levels: [l0, l1, l2, l3],
                    bounce,
                    live_result,
                    xray,
                    quad_vbo,
                    unit_quad_vbo,
                })
            }
        })?
    }

    pub fn destroy(&self, gl: &ffi::Gles2) {
        // SAFETY: All FBOs, textures, and VBOs belong to this context and are freed together.
        unsafe {
            self.capture.destroy(gl);
            for lvl in &self.levels {
                lvl.destroy(gl);
            }
            self.bounce.destroy(gl);
            self.live_result.destroy(gl);
            self.xray.destroy(gl);
            let mut vbos = [self.quad_vbo, self.unit_quad_vbo];
            gl.DeleteBuffers(2, vbos.as_mut_ptr());
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PrevElementSnapshot {
    commit: CommitCounter,
    geometry: Rectangle<i32, Physical>,
    alpha: f32,
    seen_this_frame: bool,
}

#[derive(Debug, Clone)]
struct CachedHaloState {
    id: Id,
    commit: CommitCounter,
}

/// Per-output blur resource manager & `Smithay#1363` damage tracker (`OutputRuntime::blur_state`).
#[derive(Debug, Default)]
pub struct OutputBlurState {
    pub pyramid: Option<Arc<PyramidGpuHandles>>,
    pub xray_dirty: bool,
    pub xray_has_valid_cache: bool,
    pub xray_commit: CommitCounter,
    pub detector: AnimatedWallpaperDetector,
    prev_elements: AHashMap<Id, PrevElementSnapshot>,
    halo_states: AHashMap<Id, CachedHaloState>,
    last_blur_signature: Option<(u8, i32, i32, i32)>,
}

impl OutputBlurState {
    pub fn mark_xray_dirty(&mut self) {
        self.xray_dirty = true;
    }

    pub fn clear_live_tracking(&mut self) {
        self.prev_elements.clear();
        self.halo_states.clear();
    }

    pub fn on_background_commit(&mut self, now: Duration) {
        self.detector.record_commit(now);
        self.xray_dirty = true;
    }

    pub fn ensure_pyramid(
        &mut self,
        renderer: &mut GlesRenderer,
        fb_size: Size<i32, Physical>,
    ) -> Result<Arc<PyramidGpuHandles>, GlesError> {
        let ctx_id = smithay::backend::renderer::Renderer::context_id(renderer).erased();
        let target_size = Size::from((fb_size.w.max(1), fb_size.h.max(1)));

        if let Some(ref existing) = self.pyramid
            && existing.context_id == ctx_id
            && existing.fb_size == target_size
        {
            return Ok(Arc::clone(existing));
        }

        if let Some(old) = self.pyramid.take() {
            let _ = renderer.with_context(|gl| old.destroy(gl));
        }

        let allocated = Arc::new(PyramidGpuHandles::allocate(renderer, target_size)?);
        self.pyramid = Some(Arc::clone(&allocated));
        self.xray_dirty = true;
        self.xray_has_valid_cache = false;
        Ok(allocated)
    }

    pub fn destroy_with_renderer(&mut self, renderer: &mut GlesRenderer) {
        if let Some(old) = self.pyramid.take() {
            let _ = renderer.with_context(|gl| old.destroy(gl));
        }
        self.xray_has_valid_cache = false;
    }

    /// Rebuilds the cached `xray_level` texture ONLY when background wallpaper committed or config/mode changed.
    #[expect(
        clippy::too_many_arguments,
        reason = "Requires output transform, mode size, clear color, and background layers"
    )]
    pub fn maybe_rebuild_xray<R>(
        &mut self,
        renderer: &mut R,
        programs: &KawaseRawPrograms,
        background_layers: &[(DesktopLayerSurface, Point<i32, Logical>)],
        clear_color: [f32; 4],
        blur_cfg: &BlurConfig,
        output_mode_size: Size<i32, Physical>,
        output_transform: Transform,
        output_scale: Scale<f64>,
        now: Duration,
    ) -> XrayRebuildPolicy
    where
        R: GlesRenderBackend,
        R::TextureId: Texture + Clone + 'static,
    {
        if !blur_cfg.enabled {
            return XrayRebuildPolicy::Disable;
        }
        let policy = self
            .detector
            .evaluate_policy(now, &blur_cfg.xray_animated_policy);
        match policy {
            XrayRebuildPolicy::FallbackLive | XrayRebuildPolicy::Disable => return policy,
            XrayRebuildPolicy::SkipThrottled => return XrayRebuildPolicy::SkipThrottled,
            XrayRebuildPolicy::RebuildNow => {}
        }
        if !self.xray_dirty && self.xray_has_valid_cache {
            return XrayRebuildPolicy::RebuildNow;
        }

        let Ok(pyramid) = self.ensure_pyramid(renderer.as_gles_renderer(), output_mode_size) else {
            return XrayRebuildPolicy::Disable;
        };

        let mut blit_items: SmallVec<[BgBlitItem; 4]> = SmallVec::new();
        for (layer, local_loc) in background_layers.iter().rev() {
            collect_layer_bg_blits(renderer, layer, *local_loc, output_scale, &mut blit_items);
        }

        let (passes, fbo_depth) = clamp_blur_passes(
            u32::from(blur_cfg.passes),
            output_mode_size.w,
            output_mode_size.h,
        );
        let proj = compute_gles_projection(output_mode_size, output_transform.invert());
        let full_fb = Rectangle::from_size(output_mode_size);

        let rebuilt = renderer
            .as_gles_renderer()
            .with_context(|gl| {
                // SAFETY: `gl` is current; all FBOs and shaders are pre-allocated on this context.
                unsafe {
                    gl.BindFramebuffer(ffi::FRAMEBUFFER, pyramid.capture.fbo);
                    gl.Viewport(0, 0, pyramid.capture.width, pyramid.capture.height);
                    gl.Disable(ffi::SCISSOR_TEST);
                    let [cr, cg, cb, ca] = clear_color;
                    gl.ClearColor(cr * ca, cg * ca, cb * ca, 1.0);
                    gl.Clear(ffi::COLOR_BUFFER_BIT);
                    gl.Enable(ffi::BLEND);
                    gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA);

                    for item in &blit_items {
                        draw_bg_blit_item(gl, programs, &pyramid, proj, item);
                    }

                    run_kawase_passes(
                        gl,
                        programs,
                        &pyramid,
                        &pyramid.xray,
                        full_fb,
                        passes,
                        fbo_depth,
                        blur_cfg.offset as f32,
                        blur_cfg.saturation,
                        blur_cfg.noise,
                    );

                    gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
                    gl.Enable(ffi::SCISSOR_TEST);
                }
            })
            .is_ok();

        if rebuilt {
            self.xray_dirty = false;
            self.xray_has_valid_cache = true;
            self.xray_commit.increment();
            self.detector.last_xray_rebuild = now;
        }
        XrayRebuildPolicy::RebuildNow
    }
}

enum BgBlitItem {
    Solid {
        color: [f32; 4],
        dst: Rectangle<i32, Physical>,
    },
    Texture {
        tex: GlesTexture,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        transform: Transform,
    },
}

fn collect_layer_bg_blits<R>(
    renderer: &mut R,
    layer: &DesktopLayerSurface,
    local_loc: Point<i32, Logical>,
    scale: Scale<f64>,
    out: &mut SmallVec<[BgBlitItem; 4]>,
) where
    R: GlesRenderBackend,
    R::TextureId: Texture + Clone + 'static,
{
    let wl_surf = layer.wl_surface();
    let layer_phys: Point<i32, Physical> = local_loc.to_f64().to_physical_precise_round(scale);

    // 1. FastShmLayerTexture (`awww-daemon` zero-SHM-RSS path).
    let fast_hit = compositor::with_states(wl_surf, |states| {
        let slot = states
            .data_map
            .get::<Mutex<Option<FastShmLayerTexture<R::TextureId>>>>()?;
        let guard = slot.lock().ok()?;
        let fast = guard.as_ref()?;
        let gles_tex = renderer.extract_gles_texture(&fast.texture)?;
        let tex_logical = gles_tex
            .size()
            .to_logical(fast.buffer_scale, fast.buffer_transform);
        let src_log = fast
            .src_logical
            .unwrap_or_else(|| Rectangle::from_size(fast.dst_logical.to_f64()));
        let src = src_log.to_buffer(
            f64::from(fast.buffer_scale),
            fast.buffer_transform,
            &tex_logical.to_f64(),
        );
        let dst_size: Size<i32, Physical> = fast
            .dst_logical
            .to_f64()
            .to_physical_precise_round(scale);
        Some(BgBlitItem::Texture {
            tex: gles_tex,
            src,
            dst: Rectangle::new(layer_phys, dst_size),
            transform: fast.buffer_transform,
        })
    });
    if let Some(item) = fast_hit {
        out.push(item);
        return;
    }

    // 2. Standard surface tree (`swaybg`, `mpvpaper`, single-pixel buffer, etc.).
    let elems: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
        renderer,
        wl_surf,
        layer_phys,
        scale,
        1.0,
        Kind::Unspecified,
    );
    for elem in elems.iter().rev() {
        let dst = elem.geometry(scale);
        match elem.texture() {
            WaylandSurfaceTexture::SolidColor(col) => {
                out.push(BgBlitItem::Solid {
                    color: [col.r(), col.g(), col.b(), col.a()],
                    dst,
                });
            }
            WaylandSurfaceTexture::Texture(tex_id) => {
                if let Some(gles_tex) = renderer.extract_gles_texture(tex_id) {
                    out.push(BgBlitItem::Texture {
                        tex: gles_tex,
                        src: elem.src(),
                        dst,
                        transform: elem.transform(),
                    });
                }
            }
        }
    }
}

/// Builds Smithay-compatible `GlesFrame::current_projection` for `(fb_size, render_transform)`.
#[must_use]
pub fn compute_gles_projection(fb_size: Size<i32, Physical>, transform: Transform) -> Mat3 {
    let mut size = fb_size;
    if matches!(
        transform,
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
    ) {
        std::mem::swap(&mut size.w, &mut size.h);
    }

    let x = 2.0 / f32::from(u16::try_from(size.w.max(1)).unwrap_or(1));
    let y = 2.0 / f32::from(u16::try_from(size.h.max(1)).unwrap_or(1));

    let mut proj = Affine2::IDENTITY;
    proj.x_axis.x = x;
    proj.y_axis.y = -y;
    proj.z_axis.x = -(1.0_f32.copysign(proj.x_axis.x));
    proj.z_axis.y = -(1.0_f32.copysign(proj.y_axis.y));

    let flip180 = Affine2::from_cols_array(&[1.0, 0.0, 0.0, -1.0, 0.0, 0.0]);
    (flip180 * transform.matrix() * proj).into()
}

/// Builds UV transformation matrix matching Smithay's `build_texture_mat`.
#[must_use]
pub fn build_tex_mat_raw(
    src: Rectangle<f64, BufferCoord>,
    dest: Rectangle<i32, Physical>,
    texture: Size<i32, BufferCoord>,
    transform: Transform,
) -> Mat3 {
    let dst_src_size = transform.transform_size(src.size);
    let scale_x = dst_src_size.w / f64::from(dest.size.w.max(1));
    let scale_y = dst_src_size.h / f64::from(dest.size.h.max(1));

    let mut tex_mat = Affine2::from_scale(Vec2::new(scale_x as f32, scale_y as f32));
    let transform_mat = transform.matrix();
    let translation = match transform {
        Transform::Normal => Affine2::IDENTITY,
        Transform::_90 => Affine2::from_translation(Vec2::new(0.0, dst_src_size.w as f32)),
        Transform::_180 => {
            Affine2::from_translation(Vec2::new(dst_src_size.w as f32, dst_src_size.h as f32))
        }
        Transform::_270 => Affine2::from_translation(Vec2::new(dst_src_size.h as f32, 0.0)),
        Transform::Flipped => Affine2::from_translation(Vec2::new(dst_src_size.w as f32, 0.0)),
        Transform::Flipped90 => Affine2::IDENTITY,
        Transform::Flipped180 => Affine2::from_translation(Vec2::new(0.0, dst_src_size.h as f32)),
        Transform::Flipped270 => {
            Affine2::from_translation(Vec2::new(dst_src_size.h as f32, dst_src_size.w as f32))
        }
    };
    tex_mat = transform_mat * tex_mat;
    tex_mat = translation * tex_mat;
    tex_mat = Affine2::from_translation(Vec2::new(src.loc.x as f32, src.loc.y as f32)) * tex_mat;
    tex_mat = Affine2::from_scale(Vec2::new(
        1.0 / f64::from(texture.w.max(1)) as f32,
        1.0 / f64::from(texture.h.max(1)) as f32,
    )) * tex_mat;

    tex_mat.into()
}

unsafe fn draw_bg_blit_item(
    gl: &ffi::Gles2,
    programs: &KawaseRawPrograms,
    pyramid: &PyramidGpuHandles,
    proj: Mat3,
    item: &BgBlitItem,
) {
    // SAFETY: `gl` is current with `pyramid.capture.fbo` bound.
    unsafe {
        match item {
            BgBlitItem::Solid { color, dst } => {
                let fb_dst = project_phys_rect_to_fb(&proj, *dst, pyramid.fb_size);
                if fb_dst.size.w > 0 && fb_dst.size.h > 0 {
                    let [r, g, b, a] = *color;
                    gl.Enable(ffi::SCISSOR_TEST);
                    gl.Scissor(fb_dst.loc.x, fb_dst.loc.y, fb_dst.size.w, fb_dst.size.h);
                    gl.ClearColor(r * a, g * a, b * a, a);
                    gl.Clear(ffi::COLOR_BUFFER_BIT);
                    gl.Disable(ffi::SCISSOR_TEST);
                }
            }
            BgBlitItem::Texture {
                tex,
                src,
                dst,
                transform,
            } => {
                let is_external = tex.format().is_none();
                let (target, prog) = if is_external {
                    if let Some(ext) = programs.blit_external {
                        (ffi::TEXTURE_EXTERNAL_OES, ext)
                    } else {
                        (ffi::TEXTURE_2D, programs.blit_2d)
                    }
                } else {
                    (ffi::TEXTURE_2D, programs.blit_2d)
                };

                let tex_mat = build_tex_mat_raw(*src, *dst, tex.size(), *transform);
                gl.ActiveTexture(ffi::TEXTURE0);
                gl.BindTexture(target, tex.tex_id());
                gl.TexParameteri(target, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
                gl.TexParameteri(target, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);

                gl.UseProgram(prog.program);
                gl.Uniform1i(prog.u_tex, 0);
                gl.UniformMatrix3fv(prog.u_projection, 1, ffi::FALSE, proj.as_ref().as_ptr());
                gl.UniformMatrix3fv(prog.u_tex_mat, 1, ffi::FALSE, tex_mat.as_ref().as_ptr());
                gl.Uniform4f(
                    prog.u_quad_phys,
                    dst.loc.x as f32,
                    dst.loc.y as f32,
                    dst.size.w as f32,
                    dst.size.h as f32,
                );

                if prog.attrib_unit_pos >= 0 {
                    let attr = u32::try_from(prog.attrib_unit_pos).unwrap_or(0);
                    gl.BindBuffer(ffi::ARRAY_BUFFER, pyramid.unit_quad_vbo);
                    gl.EnableVertexAttribArray(attr);
                    gl.VertexAttribPointer(attr, 2, ffi::FLOAT, ffi::FALSE, 0, std::ptr::null());
                    gl.DrawArrays(ffi::TRIANGLE_STRIP, 0, 4);
                    gl.DisableVertexAttribArray(attr);
                    gl.BindBuffer(ffi::ARRAY_BUFFER, 0);
                }
                gl.BindTexture(target, 0);
            }
        }
    }
}

/// Runs clamped Dual Kawase downsample & upsample passes (`1 <= passes <= 8`, max 4 shrink levels)
/// from `pyramid.capture` into `dest_level`, restricting writes to `scissor_fb` in capture pixel space.
#[expect(
    clippy::too_many_arguments,
    reason = "Explicit GLES2 FBO pass parameters avoiding struct churn in render hot-path"
)]
unsafe fn run_kawase_passes(
    gl: &ffi::Gles2,
    programs: &KawaseRawPrograms,
    pyramid: &PyramidGpuHandles,
    dest_level: &BlurFboLevel,
    scissor_fb: Rectangle<i32, Physical>,
    passes: u8,
    fbo_depth: u8,
    offset: f32,
    saturation: f32,
    noise: f32,
) {
    let cap_w = f32::from(u16::try_from(pyramid.capture.width.max(1)).unwrap_or(1));
    let cap_h = f32::from(u16::try_from(pyramid.capture.height.max(1)).unwrap_or(1));

    let min_x = scissor_fb.loc.x.clamp(0, pyramid.capture.width);
    let min_y = scissor_fb.loc.y.clamp(0, pyramid.capture.height);
    let max_x = (scissor_fb.loc.x + scissor_fb.size.w).clamp(min_x, pyramid.capture.width);
    let max_y = (scissor_fb.loc.y + scissor_fb.size.h).clamp(min_y, pyramid.capture.height);

    let uv_min_x = (min_x as f32 + 0.5) / cap_w;
    let uv_min_y = (min_y as f32 + 0.5) / cap_h;
    let uv_max_x = (max_x as f32 - 0.5).max(min_x as f32 + 0.5) / cap_w;
    let uv_max_y = (max_y as f32 - 0.5).max(min_y as f32 + 0.5) / cap_h;

    let set_level_scissor = |lvl: &BlurFboLevel| {
        let sx = ((uv_min_x * lvl.width as f32).floor() as i32 - 2).clamp(0, lvl.width);
        let sy = ((uv_min_y * lvl.height as f32).floor() as i32 - 2).clamp(0, lvl.height);
        let ex = ((uv_max_x * lvl.width as f32).ceil() as i32 + 2).clamp(sx, lvl.width);
        let ey = ((uv_max_y * lvl.height as f32).ceil() as i32 + 2).clamp(sy, lvl.height);
        // SAFETY: `gl` is current.
        unsafe {
            gl.Scissor(sx, sy, (ex - sx).max(1), (ey - sy).max(1));
        }
    };

    let draw_down = |src: &BlurFboLevel, dst: &BlurFboLevel| {
        // SAFETY: `gl` is current, `src` and `dst` are distinct pre-allocated textures/FBOs.
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, dst.fbo);
            gl.Viewport(0, 0, dst.width, dst.height);
            set_level_scissor(dst);
            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, src.tex);
            gl.UseProgram(programs.down.program);
            gl.Uniform1i(programs.down.u_tex, 0);
            gl.Uniform2f(
                programs.down.u_half_pixel,
                0.5 / (src.width.max(1) as f32),
                0.5 / (src.height.max(1) as f32),
            );
            gl.Uniform1f(programs.down.u_offset, offset);
            gl.Uniform2f(programs.down.u_uv_min, uv_min_x, uv_min_y);
            gl.Uniform2f(programs.down.u_uv_max, uv_max_x, uv_max_y);
            if programs.down.attrib_pos >= 0 {
                let attr = u32::try_from(programs.down.attrib_pos).unwrap_or(0);
                gl.BindBuffer(ffi::ARRAY_BUFFER, pyramid.quad_vbo);
                gl.EnableVertexAttribArray(attr);
                gl.VertexAttribPointer(attr, 2, ffi::FLOAT, ffi::FALSE, 0, std::ptr::null());
                gl.DrawArrays(ffi::TRIANGLE_STRIP, 0, 4);
                gl.DisableVertexAttribArray(attr);
                gl.BindBuffer(ffi::ARRAY_BUFFER, 0);
            }
        }
    };

    let draw_up = |src: &BlurFboLevel, dst: &BlurFboLevel, apply_finish: bool| {
        // SAFETY: `gl` is current, `src` and `dst` are distinct pre-allocated textures/FBOs.
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, dst.fbo);
            gl.Viewport(0, 0, dst.width, dst.height);
            set_level_scissor(dst);
            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, src.tex);
            gl.UseProgram(programs.up.program);
            gl.Uniform1i(programs.up.u_tex, 0);
            gl.Uniform2f(
                programs.up.u_half_pixel,
                0.5 / (src.width.max(1) as f32),
                0.5 / (src.height.max(1) as f32),
            );
            gl.Uniform1f(programs.up.u_offset, offset);
            gl.Uniform2f(programs.up.u_uv_min, uv_min_x, uv_min_y);
            gl.Uniform2f(programs.up.u_uv_max, uv_max_x, uv_max_y);
            gl.Uniform1f(programs.up.u_saturation, saturation);
            gl.Uniform1f(programs.up.u_noise, noise);
            gl.Uniform1f(programs.up.u_apply_finish, if apply_finish { 1.0 } else { 0.0 });
            if programs.up.attrib_pos >= 0 {
                let attr = u32::try_from(programs.up.attrib_pos).unwrap_or(0);
                gl.BindBuffer(ffi::ARRAY_BUFFER, pyramid.quad_vbo);
                gl.EnableVertexAttribArray(attr);
                gl.VertexAttribPointer(attr, 2, ffi::FLOAT, ffi::FALSE, 0, std::ptr::null());
                gl.DrawArrays(ffi::TRIANGLE_STRIP, 0, 4);
                gl.DisableVertexAttribArray(attr);
                gl.BindBuffer(ffi::ARRAY_BUFFER, 0);
            }
        }
    };

    // SAFETY: `gl` is current.
    unsafe {
        gl.Disable(ffi::BLEND);
        gl.Enable(ffi::SCISSOR_TEST);
    }

    let [l0, l1, l2, l3] = &pyramid.levels;
    let depth = fbo_depth.clamp(1, 4);

    // 1. Downsample chain up to 4 levels (`W/2 .. W/16`).
    draw_down(&pyramid.capture, l0);
    if depth >= 2 {
        draw_down(l0, l1);
    }
    if depth >= 3 {
        draw_down(l1, l2);
    }
    if depth >= 4 {
        draw_down(l2, l3);
    }

    // Extra bounce passes (`passes` 5..=8) ping-pong between `l3` and `bounce` at 1/16 res.
    let extra_bounces = passes.saturating_sub(depth);
    let mut deepest_is_bounce = false;
    for _ in 0..extra_bounces {
        if deepest_is_bounce {
            draw_down(&pyramid.bounce, l3);
        } else {
            draw_down(l3, &pyramid.bounce);
        }
        deepest_is_bounce = !deepest_is_bounce;
    }

    // 2. Upsample chain back to `dest_level` (`W/2 x H/2`), applying saturation + dither at finish.
    if depth == 1 {
        draw_up(l0, dest_level, true);
    } else if depth == 2 {
        draw_up(l1, dest_level, true);
    } else if depth == 3 {
        draw_up(l2, l1, false);
        draw_up(l1, dest_level, true);
    } else {
        for _ in 0..extra_bounces {
            if deepest_is_bounce {
                draw_up(&pyramid.bounce, l3, false);
            } else {
                draw_up(l3, &pyramid.bounce, false);
            }
            deepest_is_bounce = !deepest_is_bounce;
        }
        let src_after_bounce = if deepest_is_bounce {
            &pyramid.bounce
        } else {
            l3
        };
        draw_up(src_after_bounce, l2, false);
        draw_up(l2, l1, false);
        draw_up(l1, dest_level, true);
    }

    // SAFETY: Restore default texture binding & blend mode.
    unsafe {
        gl.BindTexture(ffi::TEXTURE_2D, 0);
        gl.Enable(ffi::BLEND);
        gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA);
    }
}

/// Maps `phys_rect` (output `Physical` coordinates) to OpenGL framebuffer pixel rectangle
/// via `projection` (`[0, fb_w] x [0, fb_h]`).
fn project_phys_rect_to_fb(
    proj: &Mat3,
    phys_rect: Rectangle<i32, Physical>,
    fb_size: Size<i32, Physical>,
) -> Rectangle<i32, Physical> {
    let x0 = phys_rect.loc.x as f32;
    let y0 = phys_rect.loc.y as f32;
    let x1 = (phys_rect.loc.x + phys_rect.size.w) as f32;
    let y1 = (phys_rect.loc.y + phys_rect.size.h) as f32;

    let corners = [
        *proj * Vec3::new(x0, y0, 1.0),
        *proj * Vec3::new(x1, y0, 1.0),
        *proj * Vec3::new(x0, y1, 1.0),
        *proj * Vec3::new(x1, y1, 1.0),
    ];

    let mut min_u = 1.0_f32;
    let mut min_v = 1.0_f32;
    let mut max_u = 0.0_f32;
    let mut max_v = 0.0_f32;
    for c in corners {
        let u = (c.x * 0.5 + 0.5).clamp(0.0, 1.0);
        let v = (c.y * 0.5 + 0.5).clamp(0.0, 1.0);
        min_u = min_u.min(u);
        min_v = min_v.min(v);
        max_u = max_u.max(u);
        max_v = max_v.max(v);
    }

    let fb_x0 = (min_u * fb_size.w as f32).floor() as i32;
    let fb_y0 = (min_v * fb_size.h as f32).floor() as i32;
    let fb_x1 = (max_u * fb_size.w as f32).ceil() as i32;
    let fb_y1 = (max_v * fb_size.h as f32).ceil() as i32;
    let cl_x0 = fb_x0.clamp(0, fb_size.w);
    let cl_y0 = fb_y0.clamp(0, fb_size.h);
    let cl_x1 = fb_x1.clamp(cl_x0, fb_size.w);
    let cl_y1 = fb_y1.clamp(cl_y0, fb_size.h);

    Rectangle::new((cl_x0, cl_y0).into(), (cl_x1 - cl_x0, cl_y1 - cl_y0).into())
}

#[derive(Debug, Clone)]
pub struct BlurMaskSurfaceInfo {
    pub texture: GlesTexture,
    pub src: Rectangle<f64, BufferCoord>,
    pub dst: Rectangle<i32, Physical>,
    pub transform: Transform,
    pub ignore_alpha: f32,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Raw GLES composite draw pass binds projection, pyramid handles, damage clip, rounded SDF, and optional alpha mask"
)]
unsafe fn draw_blur_composite(
    gl: &ffi::Gles2,
    proj: &Mat3,
    programs: &KawaseRawPrograms,
    pyramid: &PyramidGpuHandles,
    blur_tex: ffi::types::GLuint,
    dst: Rectangle<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    clip_origin_phys: Point<i32, Physical>,
    clip_size_phys: Size<i32, Physical>,
    corner_radius_phys: f32,
    alpha: f32,
    mask: Option<&BlurMaskSurfaceInfo>,
) {
    let comp = programs.composite;
    // SAFETY: `gl` is current on the active frame target.
    unsafe {
        gl.UseProgram(comp.program);
        gl.Enable(ffi::BLEND);
        gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA);

        gl.ActiveTexture(ffi::TEXTURE0);
        gl.BindTexture(ffi::TEXTURE_2D, blur_tex);
        gl.Uniform1i(comp.u_blur_tex, 0);

        let (has_mask, ignore_alpha, mask_mat) = if let Some(m) = mask
            && m.texture.format().is_some()
        {
            gl.ActiveTexture(ffi::TEXTURE1);
            gl.BindTexture(ffi::TEXTURE_2D, m.texture.tex_id());
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            gl.Uniform1i(comp.u_mask_tex, 1);
            (
                1.0_f32,
                m.ignore_alpha.clamp(0.0, 1.0),
                build_tex_mat_raw(m.src, m.dst, m.texture.size(), m.transform),
            )
        } else {
            (0.0_f32, 0.0_f32, Mat3::IDENTITY)
        };

        gl.UniformMatrix3fv(comp.u_projection, 1, ffi::FALSE, proj.as_ref().as_ptr());
        gl.UniformMatrix3fv(
            comp.u_mask_tex_mat,
            1,
            ffi::FALSE,
            mask_mat.as_ref().as_ptr(),
        );
        gl.Uniform2f(
            comp.u_clip_origin_phys,
            clip_origin_phys.x as f32,
            clip_origin_phys.y as f32,
        );
        gl.Uniform2f(
            comp.u_clip_size_phys,
            clip_size_phys.w.max(1) as f32,
            clip_size_phys.h.max(1) as f32,
        );
        gl.Uniform1f(comp.u_corner_radius_phys, corner_radius_phys.max(0.0));
        gl.Uniform1f(comp.u_alpha, alpha.clamp(0.0, 1.0));
        gl.Uniform1f(comp.u_has_mask, has_mask);
        gl.Uniform1f(comp.u_ignore_alpha, ignore_alpha);

        if comp.attrib_unit_pos >= 0 {
            let attr = u32::try_from(comp.attrib_unit_pos).unwrap_or(0);
            gl.BindBuffer(ffi::ARRAY_BUFFER, pyramid.unit_quad_vbo);
            gl.EnableVertexAttribArray(attr);
            gl.VertexAttribPointer(attr, 2, ffi::FLOAT, ffi::FALSE, 0, std::ptr::null());

            for dmg in damage {
                if dmg.size.w <= 0 || dmg.size.h <= 0 {
                    continue;
                }
                gl.Uniform4f(
                    comp.u_quad_phys,
                    (dst.loc.x + dmg.loc.x) as f32,
                    (dst.loc.y + dmg.loc.y) as f32,
                    dmg.size.w as f32,
                    dmg.size.h as f32,
                );
                gl.DrawArrays(ffi::TRIANGLE_STRIP, 0, 4);
            }

            gl.DisableVertexAttribArray(attr);
            gl.BindBuffer(ffi::ARRAY_BUFFER, 0);
        }

        if has_mask > 0.5 {
            gl.ActiveTexture(ffi::TEXTURE1);
            gl.BindTexture(ffi::TEXTURE_2D, 0);
        }
        gl.ActiveTexture(ffi::TEXTURE0);
        gl.BindTexture(ffi::TEXTURE_2D, 0);
    }
}

fn next_blur_element_id(_tag: u64) -> Id {
    Id::new()
}

/// Cached Xray Wallpaper Blur element (`0` FBO passes/frame, `0` damage expansion).
#[derive(Debug, Clone)]
pub struct XrayBlurElement {
    pub id: Id,
    pub commit: CommitCounter,
    pub phys_geometry: Rectangle<i32, Physical>,
    pub clip_origin_phys: Point<i32, Physical>,
    pub clip_size_phys: Size<i32, Physical>,
    pub corner_radius_phys: f32,
    pub alpha: f32,
    pub pyramid: Arc<PyramidGpuHandles>,
    pub programs: Arc<KawaseRawPrograms>,
}

impl Element for XrayBlurElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        Rectangle::from_size(
            (
                f64::from(self.phys_geometry.size.w.max(1)),
                f64::from(self.phys_geometry.size.h.max(1)),
            )
                .into(),
        )
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.phys_geometry
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl<R> RenderElement<R> for XrayBlurElement
where
    R: GlesRenderBackend,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        _src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        R::with_gles_frame_damage(frame, dst, damage, |gf| {
            let proj = Mat3::from_cols_array(gf.projection());
            gf.with_context(|gl| {
                // SAFETY: `gl` is current on the active frame target and `pyramid.xray` is valid.
                unsafe {
                    draw_blur_composite(
                        gl,
                        &proj,
                        &self.programs,
                        &self.pyramid,
                        self.pyramid.xray.tex,
                        dst,
                        damage,
                        self.clip_origin_phys,
                        self.clip_size_phys,
                        self.corner_radius_phys,
                        self.alpha,
                        None,
                    );
                }
            })
        })
    }

    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// Live Dual Kawase blur element (`xray = false` / `ext-background-effect-v1`).
#[derive(Debug, Clone)]
pub struct LiveBlurElement {
    pub id: Id,
    pub commit: CommitCounter,
    pub phys_geometry: Rectangle<i32, Physical>,
    pub scissor_box_phys: Rectangle<i32, Physical>,
    pub clip_origin_phys: Point<i32, Physical>,
    pub clip_size_phys: Size<i32, Physical>,
    pub corner_radius_phys: f32,
    pub alpha: f32,
    pub passes: u8,
    pub fbo_depth: u8,
    pub offset: f32,
    pub saturation: f32,
    pub noise: f32,
    pub mask: Option<BlurMaskSurfaceInfo>,
    pub pyramid: Arc<PyramidGpuHandles>,
    pub programs: Arc<KawaseRawPrograms>,
}

impl Element for LiveBlurElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        Rectangle::from_size(
            (
                f64::from(self.phys_geometry.size.w.max(1)),
                f64::from(self.phys_geometry.size.h.max(1)),
            )
                .into(),
        )
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.phys_geometry
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }

    fn is_framebuffer_effect(&self) -> bool {
        true
    }
}

impl<R> RenderElement<R> for LiveBlurElement
where
    R: GlesRenderBackend,
{
    fn capture_framebuffer(
        &self,
        frame: &mut R::Frame<'_, '_>,
        _src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        _cache: &UserDataMap,
    ) -> Result<(), R::Error> {
        R::with_gles_frame(frame, |gf| {
            let proj = Mat3::from_cols_array(gf.projection());
            let capture_rect_phys = if self.scissor_box_phys.size.w > 0 && self.scissor_box_phys.size.h > 0 {
                self.scissor_box_phys
            } else {
                dst
            };
            let fb_rect = project_phys_rect_to_fb(&proj, capture_rect_phys, self.pyramid.fb_size);
            if fb_rect.size.w <= 0 || fb_rect.size.h <= 0 {
                return Ok(());
            }

            // 1. Copy pixels inside expanded `fb_rect` from the currently bound output FBO into `capture`.
            gf.with_context(|gl| {
                // SAFETY: Active `GlesTarget` is currently bound as READ_FRAMEBUFFER/FRAMEBUFFER.
                unsafe {
                    gl.BindTexture(ffi::TEXTURE_2D, self.pyramid.capture.tex);
                    gl.CopyTexSubImage2D(
                        ffi::TEXTURE_2D,
                        0,
                        fb_rect.loc.x,
                        fb_rect.loc.y,
                        fb_rect.loc.x,
                        fb_rect.loc.y,
                        fb_rect.size.w,
                        fb_rect.size.h,
                    );
                    gl.BindTexture(ffi::TEXTURE_2D, 0);
                }
            })?;

            // 2. Run clamped Dual Kawase pyramid passes inside `GlesFrameGuard` so Smithay
            // automatically restores the output target FBO, viewport, scissor, and blend state on drop!
            let mut guard = FrameContext::<'_, '_, '_, GlesRenderer>::renderer(gf);
            let gles_renderer: &mut GlesRenderer = guard.as_mut();
            gles_renderer.with_context(|gl| {
                // SAFETY: `gl` is current on `gles_renderer`; all pyramid FBOs belong to this context.
                unsafe {
                    run_kawase_passes(
                        gl,
                        &self.programs,
                        &self.pyramid,
                        &self.pyramid.live_result,
                        fb_rect,
                        self.passes,
                        self.fbo_depth,
                        self.offset,
                        self.saturation,
                        self.noise,
                    );
                }
            })?;
            drop(guard);
            Ok(())
        })
    }

    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        _src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        R::with_gles_frame_damage(frame, dst, damage, |gf| {
            let proj = Mat3::from_cols_array(gf.projection());
            gf.with_context(|gl| {
                // SAFETY: `gl` is current and `pyramid.live_result` contains freshly blurred pixels.
                unsafe {
                    draw_blur_composite(
                        gl,
                        &proj,
                        &self.programs,
                        &self.pyramid,
                        self.pyramid.live_result.tex,
                        dst,
                        damage,
                        self.clip_origin_phys,
                        self.clip_size_phys,
                        self.corner_radius_phys,
                        self.alpha,
                        self.mask.as_ref(),
                    );
                }
            })
        })
    }

    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// Companion zero-draw damage-halo element implementing `Smithay#1363` explicit `R_phys` damage
/// expansion ahead of `OutputDamageTracker`.
#[derive(Debug, Clone)]
pub struct BlurHaloDamageElement {
    pub id: Id,
    pub commit: CommitCounter,
    pub geometry: Rectangle<i32, Physical>,
}

impl Element for BlurHaloDamageElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        Rectangle::from_size(
            (
                f64::from(self.geometry.size.w.max(1)),
                f64::from(self.geometry.size.h.max(1)),
            )
                .into(),
        )
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        0.0
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl<R: GlesRenderBackend> RenderElement<R> for BlurHaloDamageElement {
    #[inline]
    fn draw(
        &self,
        _frame: &mut R::Frame<'_, '_>,
        _src: Rectangle<f64, BufferCoord>,
        _dst: Rectangle<i32, Physical>,
        _damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        Ok(())
    }

    #[inline]
    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// Persistent per-window/layer cached blur element IDs so `OutputDamageTracker` tracks Xray &
/// Live blur elements stably with 0 idle redraws.
#[derive(Debug, Clone)]
pub struct CachedBlurElementIds {
    pub xray_id: Id,
    pub live_ids: SmallVec<[Id; 4]>,
    xray_meta: Option<(CommitCounter, CommitCounter, u32)>,
    live_meta: SmallVec<[(CommitCounter, u32, Option<CommitCounter>); 4]>,
}

impl Default for CachedBlurElementIds {
    fn default() -> Self {
        Self {
            xray_id: next_blur_element_id(0x00B1_0001_0000_0000),
            live_ids: SmallVec::new(),
            xray_meta: None,
            live_meta: SmallVec::new(),
        }
    }
}

impl CachedBlurElementIds {
    pub fn live_id(&mut self, index: usize) -> Id {
        while self.live_ids.len() <= index {
            self.live_ids.push(next_blur_element_id(0x00B1_0002_0000_0000));
        }
        self.live_ids
            .get(index)
            .cloned()
            .unwrap_or_else(|| next_blur_element_id(0x00B1_0002_0000_0000))
    }

    /// Returns a stable `(Id, CommitCounter)` for an `XrayBlurElement`, incrementing its commit
    /// only when the underlying cached Xray texture commit or quantized radius/alpha changed.
    pub fn xray_id_and_commit(
        &mut self,
        source_xray_commit: CommitCounter,
        radius_bits: u32,
    ) -> (Id, CommitCounter) {
        let next_commit = match self.xray_meta {
            Some((mut returned, prev_src, prev_r)) => {
                if prev_src != source_xray_commit || prev_r != radius_bits {
                    returned.increment();
                }
                returned
            }
            None => CommitCounter::default(),
        };
        self.xray_meta = Some((next_commit, source_xray_commit, radius_bits));
        (self.xray_id.clone(), next_commit)
    }

    /// Returns a stable `(Id, CommitCounter)` for a `LiveBlurElement`, incrementing its commit only
    /// when `radius_bits` or `mask_commit` changes.
    pub fn live_id_and_commit(
        &mut self,
        index: usize,
        radius_bits: u32,
        mask_commit: Option<CommitCounter>,
    ) -> (Id, CommitCounter) {
        let id = self.live_id(index);
        while self.live_meta.len() <= index {
            self.live_meta.push((CommitCounter::default(), u32::MAX, None));
        }
        let commit = if let Some(slot) = self.live_meta.get_mut(index) {
            let (mut returned, prev_r, prev_mask) = *slot;
            if prev_r != radius_bits || prev_mask != mask_commit {
                returned.increment();
                *slot = (returned, radius_bits, mask_commit);
            }
            returned
        } else {
            CommitCounter::default()
        };
        (id, commit)
    }
}

/// Runs explicit `R_phys` damage expansion (`02_WM_SPEC.md` §2.3D / `Smithay#1363`) over any
/// `LiveBlurElement`s in `elements` BEFORE `OutputDamageTracker::render_output` runs.
#[expect(
    clippy::too_many_arguments,
    reason = "Generic scene-graph damage expansion callback interface shared across Winit and KMS backends"
)]
pub fn expand_live_blur_damage_in_scene<E, FWrap, FInspect, FSetScissor>(
    blur_state: &mut OutputBlurState,
    elements: &mut Vec<E>,
    output_geo: Rectangle<i32, Physical>,
    scale: Scale<f64>,
    blur_cfg: &BlurConfig,
    passes: u8,
    fbo_depth: u8,
    mut inspect_live: FInspect,
    mut set_scissor: FSetScissor,
    mut wrap_halo: FWrap,
) where
    E: Element,
    FInspect: FnMut(&E) -> Option<(Id, Rectangle<i32, Physical>)>,
    FSetScissor: FnMut(&mut E, Rectangle<i32, Physical>),
    FWrap: FnMut(BlurHaloDamageElement) -> E,
{
    let r_phys = compute_blur_expand_radius_phys(blur_cfg.offset, fbo_depth, scale.x.max(scale.y));
    let cur_sig = (
        passes,
        (blur_cfg.offset * 100.0).round() as i32,
        (blur_cfg.saturation * 100.0).round() as i32,
        (blur_cfg.noise * 1000.0).round() as i32,
    );
    let cfg_changed = blur_state.last_blur_signature != Some(cur_sig);
    blur_state.last_blur_signature = Some(cur_sig);

    for snap in blur_state.prev_elements.values_mut() {
        snap.seen_this_frame = false;
    }

    // 1. Collect per-element damage rects in front-to-back order.
    let mut element_changes: SmallVec<[(usize, Rectangle<i32, Physical>); 32]> = SmallVec::new();
    for (idx, elem) in elements.iter().enumerate() {
        let id = elem.id().clone();
        let cur_commit = elem.current_commit();
        let cur_geo = elem.geometry(scale);
        let cur_alpha = elem.alpha();

        let is_live = inspect_live(elem).is_some();
        if let Some(prev) = blur_state.prev_elements.get_mut(&id) {
            prev.seen_this_frame = true;
            if prev.geometry != cur_geo || (prev.alpha - cur_alpha).abs() > 1e-4 {
                if let Some(r) = prev.geometry.intersection(output_geo) {
                    element_changes.push((idx, r));
                }
                if let Some(r) = cur_geo.intersection(output_geo) {
                    element_changes.push((idx, r));
                }
                prev.commit = cur_commit;
                prev.geometry = cur_geo;
                prev.alpha = cur_alpha;
            } else if prev.commit != cur_commit {
                if is_live {
                    if let Some(r) = cur_geo.intersection(output_geo) {
                        element_changes.push((idx, r));
                    }
                } else {
                    let dmg = elem.damage_since(scale, Some(prev.commit));
                    if dmg.is_empty() {
                        if let Some(r) = cur_geo.intersection(output_geo) {
                            element_changes.push((idx, r));
                        }
                    } else {
                        for d in dmg.iter() {
                            let mut shifted = *d;
                            shifted.loc += cur_geo.loc;
                            if let Some(r) = shifted.intersection(output_geo) {
                                element_changes.push((idx, r));
                            }
                        }
                    }
                }
                prev.commit = cur_commit;
            }
        } else {
            blur_state.prev_elements.insert(
                id,
                PrevElementSnapshot {
                    commit: cur_commit,
                    geometry: cur_geo,
                    alpha: cur_alpha,
                    seen_this_frame: true,
                },
            );
            if let Some(r) = cur_geo.intersection(output_geo) {
                element_changes.push((idx, r));
            }
        }
    }

    // Disappeared elements behind live blur also damage their previous bounds.
    let mut gone_rects: SmallVec<[Rectangle<i32, Physical>; 16]> = SmallVec::new();
    blur_state.prev_elements.retain(|_, snap| {
        if !snap.seen_this_frame {
            if let Some(r) = snap.geometry.intersection(output_geo) {
                gone_rects.push(r);
            }
            false
        } else {
            true
        }
    });

    // 2. For each `LiveBlurElement`, expand scissor by `R_phys` and place its companion
    //    `BlurHaloDamageElement` immediately BEHIND it in front-to-back order (`idx + 1`) so
    //    `OutputDamageTracker` triggers `needs_capture = true` whenever any underlying/halo
    //    region within `expanded_box` changed, while remaining idle (`0` commit bumps) afterwards.
    let mut halos_to_insert: SmallVec<[(usize, E); 8]> = SmallVec::new();
    for (idx, elem) in elements.iter_mut().enumerate() {
        let Some((live_id, blur_geo)) = inspect_live(elem) else {
            continue;
        };
        let expanded_box = outset_rect_clamped(blur_geo, r_phys, output_geo);
        set_scissor(elem, expanded_box);

        let mut any_dirty = cfg_changed;
        if !any_dirty {
            for &(chg_idx, chg_rect) in &element_changes {
                if chg_idx >= idx && chg_rect.overlaps(expanded_box) {
                    any_dirty = true;
                    break;
                }
            }
        }
        if !any_dirty {
            for &gone_r in &gone_rects {
                if gone_r.overlaps(expanded_box) {
                    any_dirty = true;
                    break;
                }
            }
        }

        let halo_entry = blur_state
            .halo_states
            .entry(live_id)
            .or_insert_with(|| CachedHaloState {
                id: next_blur_element_id(0x00B1_0003_0000_0000),
                commit: CommitCounter::default(),
            });

        if any_dirty {
            halo_entry.commit.increment();
        }
        halos_to_insert.push((
            idx + 1,
            wrap_halo(BlurHaloDamageElement {
                id: halo_entry.id.clone(),
                commit: halo_entry.commit,
                geometry: expanded_box,
            }),
        ));
    }

    // Insert halos at their `idx + 1` (reverse order keeps earlier indices valid).
    for (insert_idx, halo_elem) in halos_to_insert.into_iter().rev() {
        elements.insert(insert_idx.min(elements.len()), halo_elem);
    }
}

/// Same helper specialized for `SmallVec<[E; 64]>` used by TTY KMS backend.
#[expect(
    clippy::too_many_arguments,
    reason = "Generic scene-graph damage expansion callback interface for SmallVec in KMS backend"
)]
pub fn expand_live_blur_damage_in_smallvec<E, FWrap, FInspect, FSetScissor>(
    blur_state: &mut OutputBlurState,
    elements: &mut SmallVec<[E; 64]>,
    output_geo: Rectangle<i32, Physical>,
    scale: Scale<f64>,
    blur_cfg: &BlurConfig,
    passes: u8,
    fbo_depth: u8,
    mut inspect_live: FInspect,
    mut set_scissor: FSetScissor,
    mut wrap_halo: FWrap,
) where
    E: Element,
    FInspect: FnMut(&E) -> Option<(Id, Rectangle<i32, Physical>)>,
    FSetScissor: FnMut(&mut E, Rectangle<i32, Physical>),
    FWrap: FnMut(BlurHaloDamageElement) -> E,
{
    let mut temp = std::mem::take(elements).into_vec();
    expand_live_blur_damage_in_scene(
        blur_state,
        &mut temp,
        output_geo,
        scale,
        blur_cfg,
        passes,
        fbo_depth,
        &mut inspect_live,
        &mut set_scissor,
        &mut wrap_halo,
    );
    *elements = SmallVec::from_vec(temp);
}

#[must_use]
fn outset_rect_clamped(
    rect: Rectangle<i32, Physical>,
    pad: i32,
    bounds: Rectangle<i32, Physical>,
) -> Rectangle<i32, Physical> {
    let x0 = (rect.loc.x - pad).max(bounds.loc.x);
    let y0 = (rect.loc.y - pad).max(bounds.loc.y);
    let x1 = (rect.loc.x + rect.size.w + pad).min(bounds.loc.x + bounds.size.w);
    let y1 = (rect.loc.y + rect.size.h + pad).min(bounds.loc.y + bounds.size.h);
    Rectangle::new((x0, y0).into(), ((x1 - x0).max(0), (y1 - y0).max(0)).into())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use smithay::utils::{Physical, Rectangle};

    use super::{
        AnimatedWallpaperDetector, XrayRebuildPolicy, clamp_blur_passes,
        compute_blur_expand_radius_phys, outset_rect_clamped,
    };

    #[test]
    fn blur_passes_clamp_strictly_prevents_hyprland_11707_overflow() {
        assert_eq!(clamp_blur_passes(999, 1920, 1080), (8, 4));
        assert_eq!(clamp_blur_passes(0, 1920, 1080), (1, 1));
        assert_eq!(clamp_blur_passes(3, 1920, 1080), (3, 3));
        // Tiny 12x12 surface/output clamps to floor(log2(12)) = 3 passes, never exceeding dimension.
        assert_eq!(clamp_blur_passes(8, 12, 12), (3, 3));
        // 2x2 minimum guard clamps cleanly to (1, 1).
        assert_eq!(clamp_blur_passes(99, 1, 1), (1, 1));
    }

    #[test]
    fn damage_expansion_formula_matches_spec_and_clamps_to_output() {
        let r = compute_blur_expand_radius_phys(3.0, 3, 1.5);
        assert_eq!(r, 48);
        let r_extreme = compute_blur_expand_radius_phys(3.0, 4, 1.5);
        assert_eq!(r_extreme, 96);

        let bounds = Rectangle::<i32, Physical>::new((0, 0).into(), (1920, 1080).into());
        let edge_blur = Rectangle::<i32, Physical>::new((10, 10).into(), (200, 150).into());
        let expanded = outset_rect_clamped(edge_blur, 48, bounds);
        assert_eq!(expanded.loc.x, 0);
        assert_eq!(expanded.loc.y, 0);
        assert_eq!(expanded.size.w, 258);
        assert_eq!(expanded.size.h, 208);
    }

    #[test]
    fn animated_wallpaper_detector_throttles_and_resets_cleanly() {
        let mut det = AnimatedWallpaperDetector::default();
        det.record_commit(Duration::from_millis(10));
        assert!(!det.is_animated);
        assert_eq!(
            det.evaluate_policy(Duration::from_millis(10), "throttle-30fps"),
            XrayRebuildPolicy::RebuildNow
        );

        // 4 rapid commits inside 200ms trigger animated mode.
        det.record_commit(Duration::from_millis(20));
        det.record_commit(Duration::from_millis(30));
        det.record_commit(Duration::from_millis(40));
        assert!(det.is_animated);
        det.last_xray_rebuild = Duration::from_millis(40);

        assert_eq!(
            det.evaluate_policy(Duration::from_millis(55), "throttle-30fps"),
            XrayRebuildPolicy::SkipThrottled
        );
        assert_eq!(
            det.evaluate_policy(Duration::from_millis(75), "throttle-30fps"),
            XrayRebuildPolicy::RebuildNow
        );
        assert_eq!(
            det.evaluate_policy(Duration::from_millis(55), "live"),
            XrayRebuildPolicy::FallbackLive
        );
        assert_eq!(
            det.evaluate_policy(Duration::from_millis(55), "disable"),
            XrayRebuildPolicy::Disable
        );

        // After >500ms idle, returns to static wallpaper mode.
        det.record_commit(Duration::from_millis(900));
        assert!(!det.is_animated);
    }
}
