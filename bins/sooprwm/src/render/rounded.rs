use smallvec::SmallVec;
use smithay::{
    backend::renderer::{
        ImportAll, Renderer, Texture,
        element::{
            Element, Id, Kind, RenderElement, UnderlyingStorage,
            surface::{WaylandSurfaceRenderElement, WaylandSurfaceTexture},
            texture::TextureRenderElement,
            utils::RescaleRenderElement,
        },
        gles::{GlesTexProgram, GlesTexture, Uniform},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{
        Buffer as BufferCoord, Logical, Physical, Point, Rectangle, Scale, Size, Transform,
        user_data::UserDataMap,
    },
};
use soopr_core::geometry::LogicalRect;

use crate::render::shaders::GlesRenderBackend;

/// Lightweight `Arc`-backed texture snapshot captured from a mapped window's main surface so
/// `window_close` animations run at full 60–240 FPS with zero offscreen FBO allocations.
#[derive(Debug, Clone)]
pub struct CachedSurfaceSnapshot {
    pub texture: GlesTexture,
    pub buffer_scale: i32,
    pub buffer_transform: Transform,
    pub src_logical: Rectangle<f64, Logical>,
    pub dst_logical: Size<i32, Logical>,
    pub geo_size_logical: (f64, f64),
    pub win_geo_offset: Point<i32, Logical>,
    pub corner_radius_logical: f64,
}

/// Inner element variants supported by [`ClippedSurfaceElement`].
#[derive(Debug)]
pub enum ClippedInner<R: Renderer> {
    Surface(WaylandSurfaceRenderElement<R>),
    RescaledSurface(RescaleRenderElement<WaylandSurfaceRenderElement<R>>),
    #[expect(
        dead_code,
        reason = "Variant retained for rounded texture clipping on cached textures"
    )]
    Texture(TextureRenderElement<R::TextureId>),
}

impl<R: Renderer + ImportAll> Element for ClippedInner<R> {
    fn id(&self) -> &Id {
        match self {
            Self::Surface(el) => el.id(),
            Self::RescaledSurface(el) => el.id(),
            Self::Texture(el) => el.id(),
        }
    }

    fn current_commit(&self) -> CommitCounter {
        match self {
            Self::Surface(el) => el.current_commit(),
            Self::RescaledSurface(el) => el.current_commit(),
            Self::Texture(el) => el.current_commit(),
        }
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        match self {
            Self::Surface(el) => el.geometry(scale),
            Self::RescaledSurface(el) => el.geometry(scale),
            Self::Texture(el) => el.geometry(scale),
        }
    }

    fn transform(&self) -> Transform {
        match self {
            Self::Surface(el) => el.transform(),
            Self::RescaledSurface(el) => el.transform(),
            Self::Texture(el) => el.transform(),
        }
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        match self {
            Self::Surface(el) => el.src(),
            Self::RescaledSurface(el) => el.src(),
            Self::Texture(el) => el.src(),
        }
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        match self {
            Self::Surface(el) => el.damage_since(scale, commit),
            Self::RescaledSurface(el) => el.damage_since(scale, commit),
            Self::Texture(el) => el.damage_since(scale, commit),
        }
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        match self {
            Self::Surface(el) => el.opaque_regions(scale),
            Self::RescaledSurface(el) => el.opaque_regions(scale),
            Self::Texture(el) => el.opaque_regions(scale),
        }
    }

    fn alpha(&self) -> f32 {
        match self {
            Self::Surface(el) => el.alpha(),
            Self::RescaledSurface(el) => el.alpha(),
            Self::Texture(el) => el.alpha(),
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Surface(el) => el.kind(),
            Self::RescaledSurface(el) => el.kind(),
            Self::Texture(el) => el.kind(),
        }
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        match self {
            Self::Surface(el) => el.location(scale),
            Self::RescaledSurface(el) => el.location(scale),
            Self::Texture(el) => el.location(scale),
        }
    }
}

impl<R> RenderElement<R> for ClippedInner<R>
where
    R: Renderer + ImportAll,
    R::TextureId: Texture + 'static,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        match self {
            Self::Surface(el) => el.draw(frame, src, dst, damage, opaque_regions, cache),
            Self::RescaledSurface(el) => el.draw(frame, src, dst, damage, opaque_regions, cache),
            Self::Texture(el) => {
                RenderElement::<R>::draw(el, frame, src, dst, damage, opaque_regions, cache)
            }
        }
    }

    fn underlying_storage(&self, renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        match self {
            Self::Surface(el) => el.underlying_storage(renderer),
            Self::RescaledSurface(el) => el.underlying_storage(renderer),
            Self::Texture(el) => el.underlying_storage(renderer),
        }
    }
}

/// Single-pass rounded-corner + CSD-margin-clipping surface render element (`02_WM_SPEC.md` §2.3A).
#[derive(Debug)]
pub struct ClippedSurfaceElement<R: Renderer> {
    inner: ClippedInner<R>,
    program: GlesTexProgram,
    uniforms: Vec<Uniform<'static>>,
    corner_radius_logical: f64,
    /// Clipped window-geometry box in `inner.geometry(scale)`-local logical coordinates.
    clip_local_logical: LogicalRect,
}

impl<R: Renderer + ImportAll> ClippedSurfaceElement<R> {
    #[must_use]
    pub fn new(
        inner: ClippedInner<R>,
        program: GlesTexProgram,
        uniforms: Vec<Uniform<'static>>,
        corner_radius_logical: f64,
        clip_local_logical: LogicalRect,
    ) -> Self {
        Self {
            inner,
            program,
            uniforms,
            corner_radius_logical: corner_radius_logical.max(0.0),
            clip_local_logical,
        }
    }
}

impl<R: Renderer + ImportAll> Element for ClippedSurfaceElement<R> {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        self.inner.src()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        if self.inner.alpha() < 1.0 {
            return OpaqueRegions::default();
        }
        let inner_opaque = self.inner.opaque_regions(scale);
        if inner_opaque.is_empty() {
            return OpaqueRegions::default();
        }

        let clip_phys = Rectangle::<f64, Logical>::new(
            (self.clip_local_logical.x, self.clip_local_logical.y).into(),
            (
                self.clip_local_logical.width.max(0.0),
                self.clip_local_logical.height.max(0.0),
            )
                .into(),
        )
        .to_physical_precise_round::<_, i32>(scale);

        let r_phys = (self.corner_radius_logical * scale.x.max(scale.y))
            .ceil()
            .max(0.0) as i32;

        if r_phys == 0 {
            let clipped: SmallVec<[Rectangle<i32, Physical>; 8]> = inner_opaque
                .iter()
                .filter_map(|r| r.intersection(clip_phys))
                .collect();
            return OpaqueRegions::from_slice(&clipped);
        }

        // Cross interior strictly avoiding all 4 `r_phys x r_phys` rounded corner zones.
        let horiz = Rectangle::new(
            (clip_phys.loc.x, clip_phys.loc.y + r_phys).into(),
            (clip_phys.size.w, (clip_phys.size.h - 2 * r_phys).max(0)).into(),
        );
        let vert = Rectangle::<i32, Physical>::new(
            (clip_phys.loc.x + r_phys, clip_phys.loc.y).into(),
            ((clip_phys.size.w - 2 * r_phys).max(0), clip_phys.size.h).into(),
        );

        let mut safe_regions: SmallVec<[Rectangle<i32, Physical>; 16]> = SmallVec::new();
        for reg in inner_opaque.iter() {
            if horiz.size.w > 0
                && horiz.size.h > 0
                && let Some(h_part) = reg.intersection(horiz)
            {
                safe_regions.push(h_part);
            }
            if vert.size.w > 0 && vert.size.h > 0 {
                // Avoid duplicating the center overlap already added from `horiz`.
                let top_strip = Rectangle::new(
                    (vert.loc.x, clip_phys.loc.y).into(),
                    (vert.size.w, r_phys.min(clip_phys.size.h)).into(),
                );
                let bot_y = clip_phys.loc.y + (clip_phys.size.h - r_phys).max(r_phys);
                let bot_h = (clip_phys.loc.y + clip_phys.size.h - bot_y).max(0);
                let bot_strip =
                    Rectangle::new((vert.loc.x, bot_y).into(), (vert.size.w, bot_h).into());
                if top_strip.size.w > 0
                    && top_strip.size.h > 0
                    && let Some(t_part) = reg.intersection(top_strip)
                {
                    safe_regions.push(t_part);
                }
                if bot_strip.size.w > 0
                    && bot_strip.size.h > 0
                    && let Some(b_part) = reg.intersection(bot_strip)
                {
                    safe_regions.push(b_part);
                }
            }
        }
        OpaqueRegions::from_slice(&safe_regions)
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }
}

impl<R> RenderElement<R> for ClippedSurfaceElement<R>
where
    R: GlesRenderBackend,
    R::TextureId: Texture + 'static,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        R::with_gles_frame(frame, |gf| {
            gf.override_default_tex_program(self.program.clone(), self.uniforms.clone());
            Ok(())
        })?;

        let draw_res = self
            .inner
            .draw(frame, src, dst, damage, opaque_regions, cache);

        let _ = R::with_gles_frame(frame, |gf| {
            gf.clear_tex_program_override();
            Ok(())
        });

        draw_res
    }

    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        // Rounded-corner shader applies custom GLES clipping; never promote directly to plane scanout.
        None
    }
}

/// Computes `clipped_surface.frag` uniforms mapping buffer UV `v_coords` into `window_geometry`
/// coordinates in logical pixels (`02_WM_SPEC.md` §2.3A).
#[expect(
    clippy::too_many_arguments,
    reason = "Explicit geometric parameters for surface-to-window_geometry mapping"
)]
#[must_use]
pub fn compute_clipped_surface_uniforms(
    geo_size_logical: (f64, f64),
    buffer_logical_size: (f64, f64),
    view_src: Rectangle<f64, Logical>,
    view_dst: (f64, f64),
    win_geo_offset: (f64, f64),
    subsurface_offset: (f64, f64),
    anim_scale: (f64, f64),
    buffer_transform: Transform,
    corner_radius_logical: f64,
    output_scale: f64,
    attachment: Option<([f32; 4], bool)>,
) -> Vec<Uniform<'static>> {
    let sx = anim_scale.0.max(0.05);
    let sy = anim_scale.1.max(0.05);

    let src_w = view_src.size.w.max(1e-3);
    let src_h = view_src.size.h.max(1e-3);
    let vp_scale_x = (view_dst.0.max(1.0) / src_w) * sx;
    let vp_scale_y = (view_dst.1.max(1.0) / src_h) * sy;

    let mut tex_to_geo_x = (buffer_logical_size.0.max(1.0) * vp_scale_x) as f32;
    let mut tex_to_geo_y = (buffer_logical_size.1.max(1.0) * vp_scale_y) as f32;

    let mut geo_off_x = ((view_src.loc.x * (view_dst.0 / src_w) + win_geo_offset.0
        - subsurface_offset.0)
        * sx) as f32;
    let mut geo_off_y = ((view_src.loc.y * (view_dst.1 / src_h) + win_geo_offset.1
        - subsurface_offset.1)
        * sy) as f32;

    // Handle flipped transforms cleanly so offscreen/flipped textures clip right-side up.
    match buffer_transform {
        Transform::Flipped => {
            geo_off_x -= tex_to_geo_x;
            tex_to_geo_x = -tex_to_geo_x;
        }
        Transform::Flipped180 => {
            geo_off_y -= tex_to_geo_y;
            tex_to_geo_y = -tex_to_geo_y;
        }
        Transform::_180 => {
            geo_off_x -= tex_to_geo_x;
            geo_off_y -= tex_to_geo_y;
            tex_to_geo_x = -tex_to_geo_x;
            tex_to_geo_y = -tex_to_geo_y;
        }
        _ => {}
    }

    let geo_w = (geo_size_logical.0 * sx).max(1.0) as f32;
    let geo_h = (geo_size_logical.1 * sy).max(1.0) as f32;
    let scaled_r = (corner_radius_logical * sx.min(sy)).max(0.0) as f32;

    let (bar_tint, rail) = attachment.unwrap_or_default();
    vec![
        Uniform::new("u_bar_tint", bar_tint),
        Uniform::new("u_left_rail", if rail { 1_f32 } else { 0_f32 }),
        Uniform::new("u_geo_size", (geo_w, geo_h)),
        Uniform::new("u_tex_to_geo", (tex_to_geo_x, tex_to_geo_y)),
        Uniform::new("u_geo_offset", (geo_off_x, geo_off_y)),
        Uniform::new("u_corner_radius", scaled_r),
        Uniform::new("u_scale", output_scale.max(0.5) as f32),
    ]
}

/// Extracts a lightweight `CachedSurfaceSnapshot` from a mapped `WaylandSurfaceRenderElement`.
#[must_use]
pub fn capture_surface_snapshot<R: GlesRenderBackend>(
    renderer: &R,
    elem: &WaylandSurfaceRenderElement<R>,
    geo_size_logical: (f64, f64),
    win_geo_offset: Point<i32, Logical>,
    corner_radius_logical: f64,
) -> Option<CachedSurfaceSnapshot> {
    let WaylandSurfaceTexture::Texture(tex_id) = elem.texture() else {
        return None;
    };
    let gles_tex = renderer.extract_gles_texture(tex_id)?;
    let view = elem.view();
    let tex_dims = gles_tex.size();
    if tex_dims.w <= 0 || tex_dims.h <= 0 {
        return None;
    }
    let scale = if view.dst.w > 0 && view.dst.h > 0 {
        1
    } else {
        return None;
    };
    let buf_logical = elem.buffer_size();
    let b_scale = (tex_dims.w / buf_logical.w.max(1)).max(scale);

    Some(CachedSurfaceSnapshot {
        texture: gles_tex,
        buffer_scale: b_scale,
        buffer_transform: elem.transform(),
        src_logical: view.src,
        dst_logical: view.dst,
        geo_size_logical: (geo_size_logical.0.max(1.0), geo_size_logical.1.max(1.0)),
        win_geo_offset,
        corner_radius_logical,
    })
}

/// Generates a unique `Id` for a closing-window texture snapshot element.
#[must_use]
pub fn next_closing_element_id() -> Id {
    Id::new()
}

/// Render element drawing a closing window's cached `GlesTexture` snapshot with `clipped_surface.frag`.
#[derive(Debug, Clone)]
pub struct ClosingSnapshotElement {
    pub id: Id,
    pub commit: CommitCounter,
    pub snapshot: CachedSurfaceSnapshot,
    pub phys_geometry: Rectangle<i32, Physical>,
    pub alpha: f32,
    pub program: GlesTexProgram,
    pub uniforms: Vec<Uniform<'static>>,
}

impl Element for ClosingSnapshotElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        let tex_logical = self
            .snapshot
            .texture
            .size()
            .to_logical(self.snapshot.buffer_scale, self.snapshot.buffer_transform);
        self.snapshot.src_logical.to_buffer(
            f64::from(self.snapshot.buffer_scale),
            self.snapshot.buffer_transform,
            &tex_logical.to_f64(),
        )
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.phys_geometry
    }

    fn transform(&self) -> Transform {
        self.snapshot.buffer_transform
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

impl<R> RenderElement<R> for ClosingSnapshotElement
where
    R: GlesRenderBackend,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        R::with_gles_frame_damage(frame, dst, damage, |gf| {
            gf.render_texture_from_to(
                &self.snapshot.texture,
                src,
                dst,
                damage,
                opaque_regions,
                self.snapshot.buffer_transform,
                self.alpha,
                Some(&self.program),
                &self.uniforms,
            )
        })
    }

    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}
