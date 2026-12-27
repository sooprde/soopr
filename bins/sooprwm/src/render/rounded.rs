use smallvec::SmallVec;
use smithay::{
    backend::renderer::{
        ImportAll, Renderer, Texture,
        element::{
            Element, Id, Kind, RenderElement, UnderlyingStorage,
            surface::{WaylandSurfaceRenderElement, WaylandSurfaceTexture},
            utils::RescaleRenderElement,
        },
        gles::{GlesPixelProgram, GlesTexProgram, GlesTexture, Uniform},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{
        Buffer as BufferCoord, Logical, Physical, Point, Rectangle, Scale, Size, Transform,
        user_data::UserDataMap,
    },
};

use crate::render::shaders::{CompiledShaders, GlesRenderBackend};

/// Lightweight `Arc`-backed texture snapshot captured from a mapped window's main surface so
/// `window_close` animations run at full 60–240 FPS with zero offscreen FBO allocations.
#[derive(Debug, Clone)]
pub struct CachedSurfaceSnapshot {
    pub texture: GlesTexture,
    pub buffer_transform: Transform,
    pub src: Rectangle<f64, BufferCoord>,
    pub dst_logical: Size<i32, Logical>,
    pub geo_size_logical: (f64, f64),
    pub win_geo_offset: Point<i32, Logical>,
    pub frame_size: (f64, f64),
    pub corner_radius_logical: f64,
    pub border_width: f64,
}

/// Inner element variants supported by [`ClippedSurfaceElement`].
#[derive(Debug)]
pub enum ClippedInner<R: Renderer> {
    Surface(WaylandSurfaceRenderElement<R>),
    RescaledSurface(RescaleRenderElement<WaylandSurfaceRenderElement<R>>),
    /// The same scale used for surface-tree offsets, including animated resizing.
    Window(WaylandSurfaceRenderElement<R>, Scale<f64>),
}

impl<R: Renderer + ImportAll> Element for ClippedInner<R> {
    fn id(&self) -> &Id {
        match self {
            Self::Surface(el) => el.id(),
            Self::RescaledSurface(el) => el.id(),
            Self::Window(el, _) => el.id(),
        }
    }

    fn current_commit(&self) -> CommitCounter {
        match self {
            Self::Surface(el) => el.current_commit(),
            Self::RescaledSurface(el) => el.current_commit(),
            Self::Window(el, _) => el.current_commit(),
        }
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        match self {
            Self::Surface(el) => el.geometry(scale),
            Self::RescaledSurface(el) => el.geometry(scale),
            Self::Window(el, tree) => el.geometry(*tree),
        }
    }

    fn transform(&self) -> Transform {
        match self {
            Self::Surface(el) => el.transform(),
            Self::RescaledSurface(el) => el.transform(),
            Self::Window(el, _) => el.transform(),
        }
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        match self {
            Self::Surface(el) => el.src(),
            Self::RescaledSurface(el) => el.src(),
            Self::Window(el, _) => el.src(),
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
            Self::Window(el, tree) => el.damage_since(*tree, commit),
        }
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        match self {
            Self::Surface(el) => el.opaque_regions(scale),
            Self::RescaledSurface(el) => el.opaque_regions(scale),
            Self::Window(el, tree) => el.opaque_regions(*tree),
        }
    }

    fn alpha(&self) -> f32 {
        match self {
            Self::Surface(el) => el.alpha(),
            Self::RescaledSurface(el) => el.alpha(),
            Self::Window(el, _) => el.alpha(),
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Self::Surface(el) => el.kind(),
            Self::RescaledSurface(el) => el.kind(),
            Self::Window(el, _) => el.kind(),
        }
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        match self {
            Self::Surface(el) => el.location(scale),
            Self::RescaledSurface(el) => el.location(scale),
            Self::Window(el, tree) => el.location(*tree),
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
            Self::Window(el, _) => el.draw(frame, src, dst, damage, opaque_regions, cache),
        }
    }

    fn underlying_storage(&self, renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        match self {
            Self::Surface(el) => el.underlying_storage(renderer),
            Self::RescaledSurface(el) => el.underlying_storage(renderer),
            Self::Window(el, _) => el.underlying_storage(renderer),
        }
    }
}

/// A single rounded rectangle in output-local physical pixels. Its origin
/// stays fixed when a subsurface or the SSD content crop changes the draw dst.
#[derive(Debug, Clone, Copy)]
pub struct SurfaceClip {
    pub bounds: Rectangle<i32, Physical>,
    pub radius: f32,
    pub border_alpha: f32,
    pub scale: f64,
    pub attachment: Option<([f32; 4], bool)>,
}

impl SurfaceClip {
    pub fn new(bounds: Rectangle<i32, Physical>, radius: f32, scale: f64) -> Self {
        Self {
            bounds,
            radius,
            border_alpha: 0.,
            scale,
            attachment: None,
        }
    }

    /// Rectangular cropping already handles straight edges. Only fragments
    /// intersecting one of the frame's corner squares need the SDF.
    pub fn touches_corner(self, visible: Rectangle<i32, Physical>) -> bool {
        let r = self.radius.ceil() as i32;
        let p = visible.loc - self.bounds.loc;
        r > 0
            && (p.x < r || p.x + visible.size.w > self.bounds.size.w - r)
            && (p.y < r || p.y + visible.size.h > self.bounds.size.h - r)
    }

    pub fn uniforms(self, dst: Rectangle<i32, Physical>) -> Vec<Uniform<'static>> {
        let offset = self.bounds.loc - dst.loc;
        let size = self.bounds.size;
        let (tint, rail) = self.attachment.unwrap_or_default();
        vec![
            Uniform::new("u_bar_tint", tint),
            Uniform::new("u_left_rail", if rail { 1_f32 } else { 0_f32 }),
            Uniform::new("u_geo_size", (size.w as f32, size.h as f32)),
            Uniform::new("u_geo_offset", (offset.x as f32, offset.y as f32)),
            Uniform::new("u_corner_radius", self.radius),
            Uniform::new("u_border_alpha", self.border_alpha),
            Uniform::new("u_scale", self.scale as f32),
        ]
    }
}

#[derive(Debug)]
enum ClipProgram {
    Texture(GlesTexProgram),
    Solid(GlesPixelProgram, [f32; 4]),
}

#[derive(Debug)]
pub struct ClippedSurfaceElement<R: Renderer> {
    inner: ClippedInner<R>,
    program: ClipProgram,
    clip: SurfaceClip,
}

impl<R: Renderer + ImportAll> ClippedSurfaceElement<R> {
    pub fn new(inner: ClippedInner<R>, shaders: &CompiledShaders, clip: SurfaceClip) -> Self {
        let texture = match &inner {
            ClippedInner::Surface(el) | ClippedInner::Window(el, _) => Some(el.texture()),
            ClippedInner::RescaledSurface(_) => None,
        };
        let program = match texture {
            Some(WaylandSurfaceTexture::SolidColor(color)) => {
                ClipProgram::Solid(shaders.clipped_solid.clone(), color.components())
            }
            _ => ClipProgram::Texture(shaders.clipped_surface.clone()),
        };
        Self {
            inner,
            program,
            clip,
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

        let mut clip_phys = self.clip.bounds;
        clip_phys.loc -= self.inner.geometry(scale).loc;
        let r_phys = self.clip.radius.ceil() as i32;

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
        let mut uniforms = self.clip.uniforms(dst);
        match &self.program {
            ClipProgram::Solid(program, color) => {
                uniforms.push(Uniform::new("u_solid", *color));
                let size = dst.size.to_logical(1).to_buffer(1, Transform::Normal);
                return R::with_gles_frame_damage(frame, dst, damage, |gf| {
                    gf.render_pixel_shader_to(
                        program,
                        Rectangle::from_size(size.to_f64()),
                        dst,
                        size,
                        Some(damage),
                        self.alpha(),
                        &uniforms,
                    )
                });
            }
            ClipProgram::Texture(program) => R::with_gles_frame(frame, |gf| {
                gf.override_default_tex_program(program.clone(), uniforms);
                Ok(())
            })?,
        }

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

/// Extracts a lightweight `CachedSurfaceSnapshot` from a mapped `WaylandSurfaceRenderElement`.
#[must_use]
pub fn capture_surface_snapshot<R: GlesRenderBackend>(
    renderer: &R,
    elem: &WaylandSurfaceRenderElement<R>,
    geo_size_logical: (f64, f64),
    win_geo_offset: Point<i32, Logical>,
    frame_size: (f64, f64),
    corner_radius_logical: f64,
    border_width: f64,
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
    if view.dst.w <= 0 || view.dst.h <= 0 {
        return None;
    }

    Some(CachedSurfaceSnapshot {
        texture: gles_tex,
        buffer_transform: elem.transform(),
        src: elem.src(),
        dst_logical: view.dst,
        geo_size_logical: (geo_size_logical.0.max(1.0), geo_size_logical.1.max(1.0)),
        win_geo_offset,
        frame_size,
        corner_radius_logical,
        border_width,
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
    pub clip: SurfaceClip,
}

impl Element for ClosingSnapshotElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        self.snapshot.src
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
                &self.clip.uniforms(dst),
            )
        })
    }

    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}
