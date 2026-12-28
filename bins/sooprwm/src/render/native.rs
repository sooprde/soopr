//! Native shell surfaces. Only rasterize changed, output-scale strips. Stable
//! Smithay element and blur IDs let ordinary damage tracking handle erasure.
use super::{header_paint::*, *};
use crate::shell::{
    dock::{Action, CAPSULE_RADIUS, Frame, Menu},
    icons::{Icons, utility},
    osd::{Island, Message},
};
use smithay::{
    backend::renderer::{
        ImportMem,
        element::{RenderElement, memory::MemoryBuffer},
    },
    utils::{Buffer, user_data::UserDataMap},
};
use soopr_config::{ThemeConfig, schema::LiquidLevel};
use soopr_core::geometry::LogicalRect as Rect;
use soopr_ipc::ThemeGpuUniforms;
use std::f64::consts::{PI, TAU};

// Share the original 32-unit Cairo paths with the GTK launcher. Embed them
// so painting a dock never requires disk access.
type DockArt = std::collections::HashMap<String, Vec<(String, Vec<f64>)>>;
static DOCK_ART: std::sync::LazyLock<DockArt> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../assets/branding/dock.json")).unwrap_or_default()
});

type Color = [f64; 3];
const WHITE: Color = [1.; 3];
const SHADOW_INK: Color = [0.03, 0.04, 0.07];

fn opacity(theme: &ThemeConfig, dark: bool) -> f32 {
    soopr_ipc::surface_opacity(&theme.surface_style, dark, theme.glass_opacity)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Surface {
    pub(super) bg: Color,
    pub(super) ink: Color,
    accent: Color,
    pub(super) alpha: f64,
    dark: bool,
    level: LiquidLevel,
}

impl Surface {
    /// Cairo stores the high byte of each premultiplied 16-bit component.
    /// GTK4 GPU renderers can instead round directly to eight bits.
    pub(super) fn bar_pixel(self) -> [f32; 4] {
        let [r, g, b] = self.bg;
        [r, g, b, 1.].map(|c| {
            let byte = (c * self.alpha * 65535.).round() as u16 >> 8;
            f32::from(byte) / 255.
        })
    }

    pub(super) fn new(theme: &ThemeGpuUniforms, cfg: &ThemeConfig, level: LiquidLevel) -> Self {
        let [bg, ink] = theme.bar_colors.unwrap_or(if theme.is_dark {
            [[17, 17, 27], [245, 246, 250]]
        } else {
            [[247, 248, 252], [76, 79, 105]]
        });
        let [r, g, b, _] = theme.active_border_start_srgb;
        let [red, green, blue] = bg.map(f64::from);
        let dark = red * 0.2126 + green * 0.7152 + blue * 0.0722 < 140.;
        Self {
            bg: bg.map(|c| f64::from(c) / 255.),
            ink: ink.map(|c| f64::from(c) / 255.),
            accent: [r, g, b].map(f64::from),
            alpha: theme
                .bar_alpha
                .filter(|a| (0.0..=1.0).contains(a))
                .unwrap_or_else(|| f64::from(opacity(cfg, theme.is_dark))),
            dark,
            level,
        }
    }
}

pub(super) struct Content<'a> {
    pub surface: Surface,
    pub frame: Option<&'a Frame>,
    pub preview: PreviewContent<'a>,
    pub icons: &'a Icons,
    pub pill: Option<(&'a Message, Island)>,
}

pub(super) struct PreviewContent<'a> {
    pub state: &'a crate::shell::dock::preview::Preview,
    pub windows: &'a slotmap::SlotMap<WindowId, WindowCore>,
    pub layout: &'a soopr_core::layout::Layout<WindowId>,
    pub minimized: &'a indexmap::IndexMap<WindowId, crate::workspace::MinimizedWindow>,
    pub workspace: soopr_core::id::WorkspaceId,
}

#[derive(Clone, PartialEq)]
struct CardPaint {
    card: crate::shell::dock::preview::Card,
    title: String,
    badge: Option<String>,
    letter: Option<char>,
}

#[derive(Clone, PartialEq)]
struct PreviewPaint {
    cards: Vec<CardPaint>,
    arrows: [Option<Rect>; 2],
}

#[derive(Default)]
pub struct Native {
    preview: Option<Box<Plane<PreviewPaint>>>,
    dock: Plane<Frame>,
    menu: Plane<Menu>,
    osd: Plane<Message>,
    watermark: AHashMap<OutputId, (f64, Sprite)>,
}

#[derive(Debug)]
struct Plane<T> {
    cache: Option<(T, Surface, Rect, f64, Sprite)>,
    blur: CachedBlurElementIds,
    mask: Option<(ErasedContextId, BlurMaskSurfaceInfo)>,
}

impl<T> Default for Plane<T> {
    fn default() -> Self {
        Self {
            cache: None,
            blur: Default::default(),
            mask: None,
        }
    }
}

struct Painter<'a, R: GlesRenderBackend, S> {
    renderer: &'a mut R,
    ctx: &'a SceneRenderCtx,
    sink: &'a mut S,
    style: Surface,
    opacity: f32,
    attached: bool,
}

impl<R: GlesRenderBackend, S: ElementSink<SooprRenderElement<R>>> Painter<'_, R, S>
where
    R::TextureId: Send + Clone + 'static,
{
    fn blit(&mut self, rect: Rect, buf: &Sprite) {
        if self.opacity <= 0.001 {
            return;
        }
        let origin = Point::<f64, Logical>::from((rect.x, rect.y)) - self.ctx.output_loc;
        if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
            self.renderer,
            if self.attached {
                origin
                    .to_physical_precise_round::<_, i32>(self.ctx.scale)
                    .to_f64()
            } else {
                origin.to_physical(self.ctx.scale)
            },
            &buf.buffer,
            Some(self.opacity),
            Some(Rectangle::from_size(buf.source.to_f64())),
            Some(
                (
                    rect.width.round().max(1.) as i32,
                    rect.height.round().max(1.) as i32,
                )
                    .into(),
            ),
            Kind::Unspecified,
        ) {
            self.sink.push(SooprRenderElement::from(element));
        }
    }

    /// Draw only visible cards directly from the client's existing surface
    /// tree. No readback, extra FBO, frame callback or retained client buffer.
    fn thumbnail(&mut self, win: &WindowCore, bounds: Rect) -> bool {
        let surface = win.toplevel.wl_surface();
        if !win.is_mapped || !win.toplevel.alive() || !surface_has_committed_buffer(surface) {
            return false;
        }
        let geo = window_geometry_rect(surface)
            .unwrap_or_else(|| smithay::desktop::utils::bbox_from_surface_tree(surface, (0, 0)));
        if geo.size.w <= 0 || geo.size.h <= 0 {
            return false;
        }
        let ctx = self.ctx;
        let size = geo.size.to_f64();
        let scale = (bounds.width / size.w).min(bounds.height / size.h);
        let (cx, cy) = bounds.center();
        let local = Rect::new(
            cx - size.w * scale / 2. - ctx.output_loc.x,
            cy - size.h * scale / 2. - ctx.output_loc.y,
            size.w * scale,
            size.h * scale,
        );
        let frame = frame_geometry(local, 0, geo.loc, (size.w, size.h), ctx.scale);
        let elements: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
            self.renderer,
            surface,
            frame.surface,
            frame.tree_scale,
            self.opacity,
            Kind::Unspecified,
        );
        let before = self.sink.len();
        for el in elements {
            let inner = ClippedInner::Window(el, frame.tree_scale);
            if let Some(shaders) = &ctx.shaders {
                let clip = ClippedSurfaceElement::new(
                    inner,
                    shaders,
                    SurfaceClip::new(frame.bounds, (7. * ctx.frac_scale) as f32, ctx.frac_scale),
                );
                if let Some(crop) = CropRenderElement::from_element(clip, ctx.scale, frame.content)
                {
                    self.sink.push(SooprRenderElement::from(crop));
                }
            } else if let Some(crop) =
                CropRenderElement::from_element(inner, ctx.scale, frame.content)
            {
                self.sink.push(SooprRenderElement::from(crop));
            }
        }
        self.sink.len() > before
    }

    fn preview(
        &mut self,
        plane: &mut Plane<PreviewPaint>,
        popup: &crate::shell::dock::preview::Popup,
        preview: PreviewContent<'_>,
        icons: &Icons,
    ) {
        let style = self.style;
        let mut paint = PreviewPaint {
            cards: Vec::with_capacity(popup.cards.len()),
            arrows: popup.arrows,
        };
        for &card in &popup.cards {
            let Some(win) = preview.windows.get(card.id) else {
                continue;
            };
            let workspace = preview
                .minimized
                .get(&card.id)
                .map(|m| m.origin)
                .or(win.workspace);
            let badge = workspace
                .filter(|ws| *ws != preview.workspace)
                .and_then(|ws| preview.layout.workspaces.get(ws))
                .map(|ws| match &ws.kind {
                    soopr_core::layout::WorkspaceKind::Regular(n) => format!("WS {n}"),
                    soopr_core::layout::WorkspaceKind::Special(name) => name.clone(),
                });
            let title = if win.title.trim().is_empty() {
                popup.app.clone()
            } else {
                win.title.chars().take(256).collect()
            };
            let mut letter = None;
            if !self.thumbnail(win, card.image()) {
                let (x, y) = card.image().center();
                let side = 44_f64.min(card.image().height - 4.);
                if let Some(icon) = icons.icon(&popup.app, style.dark) {
                    self.blit(Rect::new(x - side / 2., y - side / 2., side, side), icon);
                } else {
                    letter = Some(
                        popup
                            .app
                            .rsplit('.')
                            .next()
                            .and_then(|s| s.chars().next())
                            .unwrap_or('?'),
                    );
                }
            }
            paint.cards.push(CardPaint {
                card,
                title,
                badge,
                letter,
            });
        }
        self.glass(plane, &paint, popup.rect, 18., |c| {
            c.preview(popup.rect, &paint, style)
        });
    }

    fn push_blur(
        &mut self,
        blur: &mut CachedBlurElementIds,
        rect: Rect,
        radius: f64,
        mask: Option<BlurMaskSurfaceInfo>,
    ) {
        let style = self.style;
        if self.opacity > 0.001 && style.alpha < 1. && self.ctx.blur_cfg.enabled {
            let mode = if self.attached {
                self.ctx.bar_mode
            } else if style.level == LiquidLevel::Off && self.ctx.xray_available {
                BlurMode::Xray
            } else {
                BlurMode::Live
            };
            let origin = Point::<f64, Logical>::from((rect.x, rect.y)) - self.ctx.output_loc;
            let size = Size::<f64, Logical>::from((rect.width, rect.height));
            push_full_box_blur(
                mode,
                blur,
                Rectangle::new(
                    origin.to_physical_precise_round(self.ctx.scale),
                    size.to_physical_precise_round(self.ctx.scale),
                ),
                (radius * self.ctx.frac_scale) as f32,
                self.opacity,
                mask.map(|m| MaskInput::surface((m, CommitCounter::default()), self.attached)),
                self.ctx,
                self.sink,
            );
        }
    }

    // Rasterize the same contour as the fill, without the shadow and rim.
    // Keep one mask per plane and invalidate it with the painted sprite.
    fn contour_blur<T>(&mut self, plane: &mut Plane<T>, bounds: Rect, path: impl FnOnce(&Canvas)) {
        if self.style.alpha >= 1. || !self.ctx.blur_cfg.enabled {
            return;
        }
        let ctx = self.ctx;
        if plane.mask.as_ref().is_none_or(|(id, _)| *id != ctx.ctx_id) {
            let Some((pixels, size)) = paint_rgba(bounds, ctx.frac_scale, |c| {
                path(c);
                c.color(WHITE, 1.);
                unsafe {
                    cairo_fill(c.0);
                }
            }) else {
                return;
            };
            let Ok(texture) = self.renderer.as_gles_renderer().import_memory(
                &pixels,
                Fourcc::Argb8888,
                size.into(),
                false,
            ) else {
                return;
            };
            let origin = Point::<f64, Logical>::from((bounds.x, bounds.y)) - ctx.output_loc;
            let dst = Rectangle::new(
                origin.to_physical_precise_round(ctx.scale),
                Size::<f64, Logical>::from((bounds.width, bounds.height))
                    .to_physical_precise_round(ctx.scale),
            );
            plane.mask = Some((
                ctx.ctx_id.clone(),
                BlurMaskSurfaceInfo {
                    src: Rectangle::from_size(texture.size().to_f64()),
                    texture,
                    dst,
                    transform: Transform::Normal,
                    ignore_alpha: 0.46,
                    attachment: None,
                },
            ));
        }
        let mask = plane.mask.as_ref().map(|(_, m)| m.clone());
        self.push_blur(&mut plane.blur, bounds, 0., mask);
    }

    fn glass<T: PartialEq + Clone>(
        &mut self,
        plane: &mut Plane<T>,
        key: &T,
        rect: Rect,
        radius: f64,
        draw: impl FnOnce(&Canvas),
    ) {
        let pad = if self.style.level == LiquidLevel::Off {
            2.
        } else {
            10.
        };
        let bounds = Rect::new(
            rect.x - pad,
            rect.y - pad + 2.,
            rect.width + pad * 2.,
            rect.height + pad * 2.,
        );
        let scale = self.ctx.frac_scale;
        let style = self.style;
        if plane.cache.as_ref().is_none_or(|(previous, s, r, f, _)| {
            previous != key || *s != style || *r != bounds || *f != scale
        }) {
            plane.cache = None;
            plane.cache = paint(bounds, scale, |c| {
                c.liquid_pill(rect, radius, style);
                draw(c);
            })
            .map(|buf| (key.clone(), style, bounds, scale, buf));
        }
        if let Some((_, _, _, _, buf)) = &plane.cache {
            self.blit(bounds, buf);
            self.push_blur(&mut plane.blur, rect, radius, None);
        }
    }
}

/// Two small inverse quarter circles outside the client buffer. Carry
/// their damage IDs and blur masks over to the closing snapshot.
#[derive(Debug, Default)]
pub struct Fillets {
    left: Plane<bool>,
    right: Plane<bool>,
}

fn fillet_radius(depth: f64, span: f64, space: f64) -> f64 {
    14_f64
        .min(depth * 0.32)
        .min(span / 5.)
        .min(space - 12.)
        .floor()
}

impl Fillets {
    pub(super) fn draw<R: GlesRenderBackend>(
        &mut self,
        renderer: &mut R,
        bounds: Rectangle<i32, Physical>,
        opacity: f32,
        ctx: &SceneRenderCtx,
        sink: &mut impl ElementSink<SooprRenderElement<R>>,
    ) where
        R::TextureId: Clone + Send + 'static,
    {
        let bar = ctx.bar_rect;
        let scale = ctx.frac_scale;
        let rect = Rect::new(
            ctx.output_loc.x + f64::from(bounds.loc.x) / scale,
            ctx.output_loc.y + f64::from(bounds.loc.y) / scale,
            f64::from(bounds.size.w) / scale,
            f64::from(bounds.size.h) / scale,
        );
        let rail = bar.height > bar.width;
        let (start, length, edge, span, depth, seam, offset) = if rail {
            (
                bar.y,
                bar.height,
                rect.y,
                rect.height,
                rect.width,
                rect.x,
                ctx.bar_right(),
            )
        } else {
            (
                bar.x,
                bar.width,
                rect.x,
                rect.width,
                rect.height,
                rect.y,
                ctx.bar_bottom(),
            )
        };
        if length <= 0. || (seam - offset).abs() > 0.5 {
            return;
        }
        let mut painter = Painter {
            renderer,
            ctx,
            sink,
            style: ctx.surface,
            opacity,
            attached: true,
        };
        for (plane, left, edge, space) in [
            (&mut self.left, true, edge, edge - start),
            (
                &mut self.right,
                false,
                edge + span,
                start + length - edge - span,
            ),
        ] {
            let radius = fillet_radius(depth, span, space);
            if radius < 1. {
                continue;
            }
            let x = if left {
                edge - (radius * scale).round() / scale
            } else {
                edge
            };
            let bounds = if rail {
                Rect::new(seam, x, radius, radius)
            } else {
                Rect::new(x, seam, radius, radius)
            };
            let path = |c: &Canvas| c.attachment_path(bounds, left, rail);
            if plane
                .cache
                .as_ref()
                .is_none_or(|(vertical, style, r, f, _)| {
                    *vertical != rail || *style != ctx.surface || *r != bounds || *f != scale
                })
            {
                plane.mask = None;
                plane.cache = paint(bounds, scale, |c| {
                    path(c);
                    c.fill_glass(ctx.surface);
                })
                .map(|buf| (rail, ctx.surface, bounds, scale, buf));
            }
            if let Some((_, _, _, _, buf)) = &plane.cache {
                painter.blit(bounds, buf);
                painter.contour_blur(plane, bounds, path);
            }
        }
    }
}

impl Native {
    pub fn remove_output(&mut self, output: OutputId) {
        self.watermark.remove(&output);
    }

    pub fn clear_watermark(&mut self) {
        self.watermark = AHashMap::new();
    }

    pub(super) fn watermark<R: GlesRenderBackend>(
        &mut self,
        renderer: &mut R,
        ctx: &SceneRenderCtx,
        sink: &mut impl ElementSink<SooprRenderElement<R>>,
    ) where
        R::TextureId: Send + Clone + 'static,
    {
        let scale = ctx.frac_scale;
        let bounds = Rect::new(0., 0., 256., 60.);
        if self
            .watermark
            .get(&ctx.output_id)
            .is_none_or(|(f, _)| *f != scale)
        {
            let Some(buf) = paint(bounds, scale, |c| {
                for (text, y, height, font) in [
                    ("Activate Linux", 1., 32., c"Inter Medium 24px"),
                    ("Go to Settings to activate Linux.", 33., 22., c"Inter 15px"),
                ] {
                    for (dy, color, alpha) in [(1., SHADOW_INK, 0.52), (0., WHITE, 0.65)] {
                        c.label(
                            text,
                            Rect::new(1., y + dy, 254., height),
                            (color, alpha),
                            false,
                            font,
                        );
                    }
                }
            }) else {
                return;
            };
            self.watermark.insert(ctx.output_id, (scale, buf));
        }
        if let Some((_, buf)) = self.watermark.get(&ctx.output_id) {
            let size = ctx.output_phys_geo.size;
            let rect = Rect::new(
                ctx.output_loc.x + (f64::from(size.w) / scale - bounds.width - 24.).max(0.),
                ctx.output_loc.y + (f64::from(size.h) / scale - bounds.height - 32.).max(0.),
                bounds.width,
                bounds.height,
            );
            Painter {
                renderer,
                ctx,
                sink,
                style: ctx.surface,
                opacity: ctx.desktop_alpha,
                attached: false,
            }
            .blit(rect, buf);
        }
    }

    pub fn clear_preview(&mut self) {
        self.preview = None;
    }

    pub fn icons_loaded(&mut self) {
        self.dock.cache = None;
        self.dock.mask = None;
    }

    pub(super) fn draw<R: GlesRenderBackend>(
        &mut self,
        renderer: &mut R,
        content: Content<'_>,
        ctx: &SceneRenderCtx,
        sink: &mut impl ElementSink<SooprRenderElement<R>>,
    ) where
        R::TextureId: Send + Clone + 'static,
    {
        let Content {
            surface: s,
            frame,
            preview,
            icons,
            pill,
        } = content;
        let mut painter = Painter {
            renderer,
            ctx,
            sink,
            style: s,
            opacity: ctx.desktop_alpha,
            attached: true,
        };
        if let Some((message, island)) = pill {
            let rect = island.rect;
            let scale = ctx.frac_scale;
            let plane = &mut self.osd;
            if plane.cache.as_ref().is_none_or(|(old, style, r, f, _)| {
                old != message || *style != s || *r != rect || *f != scale
            }) {
                plane.mask = None;
                plane.cache = paint(rect, scale, |c| c.island(message, island, s))
                    .map(|buf| (message.clone(), s, rect, scale, buf));
            }
            if let Some((_, _, _, _, buf)) = &plane.cache {
                painter.blit(rect, buf);
                painter.contour_blur(plane, rect, |c| c.island_path(island));
            }
        } else {
            self.osd.cache = None;
            self.osd.mask = None;
        }
        painter.attached = false;
        if let Some(popup) = preview.state.popup.as_deref() {
            painter.opacity *= preview.state.alpha;
            if painter.opacity > 0.001 {
                let plane = self.preview.get_or_insert_with(Default::default);
                painter.preview(plane, popup, preview, icons);
            }
            painter.opacity = ctx.desktop_alpha;
        } else {
            self.clear_preview();
        }
        let Some(frame) = frame else {
            self.dock.cache = None;
            self.dock.mask = None;
            self.menu.cache = None;
            return;
        };
        if let Some(menu) = &frame.menu {
            painter.glass(&mut self.menu, menu, menu.rect, 16., |c| c.menu(menu, s));
        } else {
            self.menu.cache = None;
        }
        for icon in &frame.icons {
            if let Some(buf) = icons.icon(&icon.app.name, s.dark) {
                let mut rect = icon.rect;
                let (cx, cy) = rect.center();
                let scale = rect.width / f64::from(buf.source.w.max(buf.source.h));
                rect.width = (f64::from(buf.source.w) * scale).round();
                rect.height = (f64::from(buf.source.h) * scale).round();
                rect.x = (cx - rect.width / 2.).round();
                rect.y = (cy - rect.height / 2.).round();
                painter.blit(rect, buf);
            }
        }
        let bounds = if s.level == LiquidLevel::Off {
            Rect::new(
                frame.body.x - 2.,
                frame.body.y - 2.,
                frame.body.width + 4.,
                frame.body.height + 4.,
            )
        } else {
            frame.glass_bounds()
        };
        let scale = ctx.frac_scale;
        if self
            .dock
            .cache
            .as_ref()
            .is_none_or(|(previous, prev_s, prev_r, prev_f, _)| {
                previous != frame || *prev_s != s || *prev_r != bounds || *prev_f != scale
            })
        {
            self.dock.mask = None;
            self.dock.cache = paint(bounds, scale, |c| {
                c.dock_surface(frame, icons, s);
            })
            .map(|buf| (frame.clone(), s, bounds, scale, buf));
        }
        if let Some((_, _, _, _, buf)) = &self.dock.cache {
            painter.blit(bounds, buf);
            let blur_rect = Rect::new(
                frame.body.x,
                frame.body.y - frame.lift,
                frame.body.width,
                frame.body.height + frame.lift,
            );
            if frame.swell > 0.05 {
                painter.contour_blur(&mut self.dock, bounds, |c| {
                    c.dock_contour_path(frame, 0., 0.)
                });
            } else {
                painter.push_blur(&mut self.dock.blur, blur_rect, CAPSULE_RADIUS, None);
            }
        }
    }
}

#[link(name = "cairo")]
unsafe extern "C" {
    fn cairo_arc_negative(cr: Handle, x: f64, y: f64, radius: f64, start: f64, end: f64);
    fn cairo_rotate(cr: Handle, angle: f64);
    fn cairo_translate(cr: Handle, tx: f64, ty: f64);
    fn cairo_new_path(cr: Handle);
    fn cairo_save(cr: Handle);
    fn cairo_set_operator(cr: Handle, op: i32);
    fn cairo_restore(cr: Handle);
    fn cairo_clip(cr: Handle);

}

/// Smithay defaults the source rectangle to the logical destination. Pass
/// the complete raster explicitly for HiDPI surfaces and magnified icons.
#[derive(Debug)]
pub struct Sprite {
    source: Size<i32, Logical>,
    buffer: MemoryRenderBuffer,
}

impl Sprite {
    pub fn new(pixels: &[u8], size: (i32, i32)) -> Self {
        Self {
            source: size.into(),
            buffer: MemoryRenderBuffer::from_slice(
                pixels,
                Fourcc::Argb8888,
                size,
                1,
                Transform::Normal,
                None,
            ),
        }
    }
}

/// One composited strip. The cached raster owns the ID (changes with
/// title/style), while root buffer damage invalidates the entire translucent
/// strip without re-uploading it. Keep it off independent DRM planes.
#[derive(Debug)]
pub struct HeaderElement<R: Renderer> {
    raster: MemoryRenderBufferRenderElement<R>,
    bounds: Rectangle<i32, Physical>,
    commit: CommitCounter,
    clip: Option<(
        smithay::backend::renderer::gles::GlesTexProgram,
        SurfaceClip,
    )>,
}

impl Sprite {
    pub(super) fn header<R: GlesRenderBackend>(
        &self,
        renderer: &mut R,
        bounds: Rectangle<i32, Physical>,
        alpha: f32,
        commit: CommitCounter,
        clip: Option<(&CompiledShaders, SurfaceClip)>,
    ) -> Result<HeaderElement<R>, R::Error>
    where
        R::TextureId: Send + Clone + 'static,
    {
        let raster = MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            bounds.loc.to_f64(),
            &self.buffer,
            Some(alpha),
            Some(Rectangle::from_size(self.source.to_f64())),
            None,
            Kind::Unspecified,
        )?;
        Ok(HeaderElement {
            raster,
            bounds,
            commit,
            clip: clip
                .filter(|(_, clip)| clip.touches_corner(bounds))
                .map(|(sh, clip)| (sh.clipped_surface.clone(), clip)),
        })
    }
}

impl<R: Renderer> Element for HeaderElement<R> {
    fn id(&self) -> &Id {
        self.raster.id()
    }
    fn current_commit(&self) -> CommitCounter {
        self.commit
    }
    fn geometry(&self, _: Scale<f64>) -> Rectangle<i32, Physical> {
        self.bounds
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.raster.src()
    }
    fn alpha(&self) -> f32 {
        self.raster.alpha()
    }
}

impl<R: GlesRenderBackend> RenderElement<R> for HeaderElement<R>
where
    R::TextureId: 'static,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        let Some((program, clip)) = &self.clip else {
            return self.raster.draw(frame, src, dst, damage, opaque, cache);
        };
        R::with_gles_frame(frame, |gf| {
            gf.override_default_tex_program(program.clone(), clip.uniforms(dst));
            Ok(())
        })?;
        let result = self.raster.draw(frame, src, dst, damage, opaque, cache);
        R::with_gles_frame(frame, |gf| {
            gf.clear_tex_program_override();
            Ok(())
        })?;
        result
    }
}

struct Canvas(Handle);

fn paint_rgba(
    bounds: Rect,
    scale: f64,
    draw: impl FnOnce(&Canvas),
) -> Option<(MemoryBuffer, (i32, i32))> {
    let w = (bounds.width * scale).ceil() as i32;
    let h = (bounds.height * scale).ceil() as i32;
    if !(1..=32767).contains(&w) || !(1..=4096).contains(&h) || w * h > 4_194_304 {
        return None;
    }
    // Paint straight into Smithay storage, including for wide preview strips.
    let mut pixels = MemoryBuffer::new(Fourcc::Argb8888, (w, h));
    // SAFETY: ARGB32 backing memory is bounded above and exclusively borrowed
    // until both Cairo references are destroyed. Canvas never escapes draw.
    let status = unsafe {
        let surface = cairo_image_surface_create_for_data(pixels.as_mut_ptr(), 0, w, h, w * 4);
        let cr = cairo_create(surface);
        cairo_scale(
            cr,
            f64::from(w) / bounds.width,
            f64::from(h) / bounds.height,
        );
        cairo_translate(cr, -bounds.x, -bounds.y);
        cairo_set_line_cap(cr, 1);
        cairo_set_line_join(cr, 1);
        draw(&Canvas(cr));
        let status = cairo_status(cr);
        cairo_destroy(cr);
        cairo_surface_destroy(surface);
        status
    };
    (status == 0).then_some((pixels, (w, h)))
}

fn paint(bounds: Rect, scale: f64, draw: impl FnOnce(&Canvas)) -> Option<Sprite> {
    paint_rgba(bounds, scale, draw).map(|(pixels, size)| Sprite {
        source: size.into(),
        buffer: MemoryRenderBuffer::from_memory(pixels, 1, Transform::Normal, None),
    })
}

// All drawing methods operate on the live context scoped to paint().
impl Canvas {
    fn color(&self, [r, g, b]: Color, alpha: f64) {
        unsafe {
            cairo_set_source_rgba(self.0, r, g, b, alpha);
        }
    }

    fn path(&self, r: Rect, radius: f64) {
        let radius = radius.min(r.width / 2.).min(r.height / 2.).max(0.);
        let (l, t, b, right) = (
            r.x + radius,
            r.y + radius,
            r.y + r.height - radius,
            r.x + r.width - radius,
        );
        unsafe {
            cairo_new_path(self.0);
            cairo_arc(self.0, l, t, radius, PI, 1.5 * PI);
            cairo_arc(self.0, right, t, radius, 1.5 * PI, TAU);
            cairo_arc(self.0, right, b, radius, 0., 0.5 * PI);
            cairo_arc(self.0, l, b, radius, 0.5 * PI, PI);
            cairo_close_path(self.0);
        }
    }

    fn dock_contour_path(&self, frame: &Frame, inset: f64, y_offset: f64) {
        let left = frame.body.x + inset;
        let right = frame.body.x + frame.body.width - inset;
        let r = (CAPSULE_RADIUS - inset).min((right - left) / 2.);
        let bottom = frame.body.y + frame.body.height + y_offset - inset - r;
        let y = |x| frame.contour_at(x, inset) + y_offset;
        // Parameterize each cap by the cube root of the distance from
        // the edge. This resolves the vertical tangent without differencing
        // an infinite slope or forcing a horizontal tangent at the seam.
        let cap_x = |i: i32| r * (f64::from(i) / 32.).powi(3);
        unsafe {
            cairo_new_path(self.0);
            cairo_move_to(self.0, left, y(left));
            for i in 1..=32 {
                let x = left + cap_x(i);
                cairo_line_to(self.0, x, y(x));
            }
            let span = (right - left - 2. * r).max(0.);
            let steps = if frame.domes.is_empty() {
                1
            } else {
                (span / 3.).ceil() as i32
            };
            for i in 1..=steps {
                let x = left + r + span * f64::from(i) / f64::from(steps);
                cairo_line_to(self.0, x, y(x));
            }
            for i in (0..32).rev() {
                let x = right - cap_x(i);
                cairo_line_to(self.0, x, y(x));
            }
            cairo_arc(self.0, right - r, bottom, r, 0., 0.5 * PI);
            cairo_arc(self.0, left + r, bottom, r, 0.5 * PI, PI);
            cairo_close_path(self.0);
        }
    }

    fn fill_glass(&self, s: Surface) {
        self.color(s.bg, s.alpha);
        unsafe {
            cairo_fill(self.0);
        }
    }

    fn liquid_pill(&self, rect: Rect, radius: f64, s: Surface) {
        if s.level != LiquidLevel::Off {
            let base_shadow = if s.dark { 0.055 } else { 0.042 };
            for (spread, dy, weight) in [
                (1.2, 1.8, 1.35),
                (2.8, 3.0, 1.0),
                (4.8, 4.2, 0.68),
                (7.2, 5.4, 0.36),
            ] {
                let sr = Rect::new(
                    rect.x - spread,
                    rect.y - spread * 0.55 + dy,
                    rect.width + spread * 2.,
                    rect.height + spread * 1.6,
                );
                self.path(sr, radius + spread);
                self.stroke(SHADOW_INK, base_shadow * weight, 2.2);
            }
        }

        self.path(rect, radius);
        self.fill_glass(s);
    }

    fn stroke(&self, color: Color, alpha: f64, width: f64) {
        self.color(color, alpha);
        unsafe {
            cairo_set_line_width(self.0, width);
            cairo_stroke(self.0);
        }
    }

    fn round(&self, r: Rect, radius: f64, color: Color, alpha: f64) {
        self.color(color, alpha);
        self.path(r, radius);
        unsafe {
            cairo_fill(self.0);
        }
    }

    fn line(&self, a: (f64, f64), b: (f64, f64), color: Color, alpha: f64, width: f64) {
        unsafe {
            cairo_new_path(self.0);
            cairo_move_to(self.0, a.0, a.1);
            cairo_line_to(self.0, b.0, b.1);
        }
        self.stroke(color, alpha, width);
    }

    fn text(&self, s: &str, r: Rect, ink: Color, alpha: f64, center: bool) {
        self.label(s, r, (ink, alpha), center, c"Inter Medium 13px");
    }

    fn label(
        &self,
        s: &str,
        r: Rect,
        (ink, alpha): (Color, f64),
        center: bool,
        font: &std::ffi::CStr,
    ) {
        if r.width < 6. || s.is_empty() {
            return;
        }
        // SAFETY: Pango copies length-delimited UTF-8. No markup is interpreted.
        unsafe {
            let layout = pango_cairo_create_layout(self.0);
            let font = pango_font_description_from_string(font.as_ptr());
            pango_layout_set_font_description(layout, font);
            pango_font_description_free(font);
            pango_layout_set_text(layout, s.as_ptr().cast(), s.len() as i32);
            pango_layout_set_single_paragraph_mode(layout, 1);
            pango_layout_set_width(layout, (r.width * 1024.) as i32);
            pango_layout_set_ellipsize(layout, 3);
            let (mut w, mut h) = (0, 0);
            pango_layout_get_pixel_size(layout, &mut w, &mut h);
            let x = if center {
                r.x + (r.width - f64::from(w)) / 2.
            } else {
                r.x
            };
            self.color(ink, alpha);
            cairo_move_to(
                self.0,
                x.round(),
                (r.y + (r.height - f64::from(h)) / 2.).round(),
            );
            pango_cairo_show_layout(self.0, layout);
            // Pango leaves a current point. Do not join it to the next rounded shape.
            cairo_new_path(self.0);
            g_object_unref(layout);
        }
    }

    fn dock_surface(&self, frame: &Frame, icons: &Icons, s: Surface) {
        let body = frame.body;
        if s.level == LiquidLevel::Off {
            self.liquid_pill(body, CAPSULE_RADIUS, s);
            self.dock_foreground(frame, icons, s);
            return;
        }

        // 1. Soft multi-ring ambient drop shadow separating the capsule from white backgrounds.
        let shadow_base = if s.dark { 0.058 } else { 0.046 };
        for (inset, dy, weight, lw) in [
            (-1.2, 2.0, 1.40, 2.2),
            (-2.8, 3.2, 1.05, 2.5),
            (-4.8, 4.4, 0.72, 2.8),
            (-7.2, 5.6, 0.38, 3.2),
        ] {
            self.dock_contour_path(frame, inset, dy);
            self.stroke(SHADOW_INK, shadow_base * weight, lw);
        }

        // Replace any overlapping shadow pixels so even the shoulders have
        // the exact premultiplied Waybar tint.
        self.dock_contour_path(frame, 0., 0.);
        unsafe {
            const CAIRO_OPERATOR_SOURCE: i32 = 1;
            cairo_save(self.0);
            cairo_set_operator(self.0, CAIRO_OPERATOR_SOURCE);
            self.fill_glass(s);
            cairo_restore(self.0);
        }

        self.dock_foreground(frame, icons, s);
    }

    fn dock_foreground(&self, frame: &Frame, icons: &Icons, s: Surface) {
        let body = frame.body;
        if let Some(r) = frame.search {
            self.round(r, 18., s.ink, if frame.search_hover { 0.14 } else { 0.075 });
            if r.width > 25. {
                let (x, y) = (r.x + 17., r.y + 17.);
                unsafe {
                    cairo_new_path(self.0);
                    cairo_arc(self.0, x, y, 5., 0., TAU);
                }
                self.stroke(s.ink, 0.90, 1.65);
                self.line((x + 4., y + 4.), (x + 8., y + 8.), s.ink, 0.90, 1.65);
                self.text(
                    "Search...",
                    Rect::new(x + 15., r.y, r.width - 34., r.height),
                    s.ink,
                    0.90,
                    false,
                );
            }
        }
        for x in &frame.separators {
            self.round(
                Rect::new(*x, body.y + 17. - frame.lift * 0.35, 1., 30.),
                0.5,
                s.ink,
                0.13,
            );
        }
        for (index, icon) in frame.icons.iter().enumerate() {
            let r = icon.rect;
            if icons.icon(&icon.app.name, s.dark).is_none() {
                if utility(&icon.app.name) {
                    if frame.hovered_icon == Some(index)
                        || icon.app.window.is_some_and(|w| w.focused)
                    {
                        self.round(r, r.width * 0.28, s.ink, 0.09);
                    }
                    self.utility(&icon.app.name, r, s);
                } else {
                    let letter = icon
                        .app
                        .name
                        .rsplit('.')
                        .next()
                        .and_then(|v| v.chars().next())
                        .unwrap_or('?');
                    self.text(&letter.to_uppercase().to_string(), r, s.ink, 1., true);
                }
            }
            if let Some(w) = icon.app.window {
                let (width, alpha): (f64, f64) = if w.minimized {
                    (5., 0.50)
                } else if w.focused {
                    (17., 1.)
                } else {
                    (9., 0.76)
                };
                let width = width.min(r.width);
                self.round(
                    Rect::new((r.center().0 - width / 2.).round(), body.y + 55., width, 3.),
                    1.5,
                    s.accent,
                    alpha,
                );
            }
        }
    }

    fn utility(&self, name: &str, r: Rect, s: Surface) {
        let u = r.width / 32.;
        let at = |x: f64, y: f64| (r.x + x * u, r.y + y * u);
        let name = crate::shell::dock::key(name);
        if let Some(shapes) = DOCK_ART.get(&name) {
            for (shape, args) in shapes {
                match (shape.as_str(), args.as_slice()) {
                    ("line", &[x, y, x2, y2]) => {
                        self.line(at(x, y), at(x2, y2), s.ink, 0.95, 1.65 * u)
                    }
                    ("dot", &[x, y, radius]) => {
                        let (left, top) = at(x - radius, y - radius);
                        self.round(
                            Rect::new(left, top, 2. * radius * u, 2. * radius * u),
                            radius * u,
                            s.ink,
                            1.,
                        );
                    }
                    ("rect", &[x, y, w, h, radius]) => {
                        let (left, top) = at(x, y);
                        self.path(Rect::new(left, top, w * u, h * u), radius * u);
                        self.stroke(s.ink, 1., 1.7 * u);
                    }
                    ("arc", &[x, y, radius, start, end]) => {
                        let (cx, cy) = at(x, y);
                        unsafe {
                            cairo_new_path(self.0);
                            cairo_arc(
                                self.0,
                                cx,
                                cy,
                                radius * u,
                                start.to_radians(),
                                end.to_radians(),
                            );
                        }
                        self.stroke(s.ink, 1., 1.7 * u);
                    }
                    _ => {}
                }
            }
            return;
        }
        let symbol = match name.as_str() {
            "soopr-monitor" => "∿",
            "soopr-clock" => "◷",
            "soopr-power" => "⏻",
            "soopr-wallpaper-picker" => "▧",
            _ => "S",
        };
        self.text(symbol, r, s.ink, 1., true);
    }

    fn preview(&self, rect: Rect, paint: &PreviewPaint, s: Surface) {
        self.path(rect, 18.);
        self.stroke(s.ink, 0.16, 1.);
        for (arrow, glyph) in paint.arrows.iter().zip(["‹", "›"]) {
            if let Some(r) = arrow {
                self.label(glyph, *r, (s.ink, 0.9), true, c"Inter Medium 22px");
            }
        }
        for CardPaint {
            card,
            title,
            badge,
            letter,
        } in &paint.cards
        {
            let r = card.rect;
            self.round(
                r,
                12.,
                if card.hovered { s.accent } else { s.ink },
                if card.hovered { 0.17 } else { 0.055 },
            );
            let image = card.image();
            self.round(image, 7., SHADOW_INK, 0.12);
            if let Some(ch) = letter {
                let (cx, cy) = image.center();
                let side = 44_f64.min(image.height - 4.);
                self.round(
                    Rect::new(cx - side / 2., cy - side / 2., side, side),
                    10.,
                    s.accent,
                    0.25,
                );
                self.label(
                    &ch.to_uppercase().to_string(),
                    image,
                    (s.ink, 0.85),
                    true,
                    c"Inter Medium 26px",
                );
            }
            let button = card.close();
            let mut right = button.x - 4.;
            if let Some(label) = badge {
                let badge = Rect::new(right - 38., r.y + 7., 38., 18.);
                self.round(badge, 7., s.accent, 0.21);
                self.label(label, badge, (s.ink, 0.96), true, c"Inter Medium 10px");
                right = badge.x - 5.;
            }
            self.text(
                title,
                Rect::new(r.x + 9., r.y, right - r.x - 9., 32.),
                s.ink,
                0.97,
                false,
            );
            if card.hovered {
                let (bg, fg, alpha) = if card.closing {
                    ([0.87, 0.19, 0.23], WHITE, 0.96)
                } else {
                    (s.ink, s.ink, 0.10)
                };
                self.round(button, 9., bg, alpha);
                let (x, y) = button.center();
                for dy in [-4., 4.] {
                    self.line((x - 4., y - dy), (x + 4., y + dy), fg, 0.95, 1.6);
                }
            }
        }
    }

    fn menu(&self, m: &Menu, s: Surface) {
        for (i, action) in m.app.actions().into_iter().enumerate() {
            let r = m.row(i);
            if m.hover == Some(action) {
                self.round(r, 9., s.accent, 0.29);
            }
            let active = m.app.window.is_some_and(|w| match action {
                Action::Sticky => w.sticky,
                Action::Top => w.top,
                _ => false,
            });
            let label = match action {
                Action::Launch => "New Window",
                Action::Minimize => "Minimize",
                Action::Restore => "Restore",
                Action::Pin => "Pin to Dock",
                Action::Unpin => "Unpin",
                Action::Sticky => "Sticky",
                Action::Top => "Always on Top",
                Action::Close => "Close",
                Action::Focus => "Focus",
            };
            self.text(
                label,
                Rect::new(r.x + 10., r.y, r.width - 32., r.height),
                s.ink,
                if action.enabled(&m.app) { 1. } else { 0.4 },
                false,
            );
            if active {
                self.text(
                    "✓",
                    Rect::new(r.x + r.width - 24., r.y, 20., r.height),
                    s.accent,
                    1.,
                    true,
                );
            }
        }
    }

    fn attachment_path(&self, r: Rect, first: bool, rail: bool) {
        if rail {
            // Rotate both the tint and its blur mask. The right shoulder
            // becomes the upper shoulder after a quarter turn.
            unsafe {
                cairo_save(self.0);
                cairo_translate(self.0, r.x, r.y + r.height);
                cairo_rotate(self.0, -0.5 * PI);
                self.fillet_path(Rect::new(0., 0., r.height, r.width), !first);
                cairo_restore(self.0);
            }
        } else {
            self.fillet_path(r, first);
        }
    }

    fn fillet_path(&self, r: Rect, left: bool) {
        unsafe {
            cairo_new_path(self.0);
            if left {
                cairo_move_to(self.0, r.x + r.width, r.y);
                cairo_arc_negative(self.0, r.x, r.y + r.height, r.height, 0., -0.5 * PI);
            } else {
                cairo_move_to(self.0, r.x, r.y);
                cairo_arc_negative(
                    self.0,
                    r.x + r.width,
                    r.y + r.height,
                    r.height,
                    1.5 * PI,
                    PI,
                );
            }
            cairo_close_path(self.0);
        }
    }

    fn island_path(&self, island: Island) {
        self.flared_path(island.rect);
    }

    fn flared_path(&self, r: Rect) {
        let (x, y, w, h) = (r.x, r.y, r.width, r.height);
        let lip = (h * 0.32).min(14.).min(w / 5.);
        let bottom = (h - lip).min(19.).min(w * 0.5 - lip);
        // The first and last arcs turn inward from the horizontal bar.
        unsafe {
            cairo_new_path(self.0);
            cairo_move_to(self.0, x, y);
            cairo_line_to(self.0, x + w, y);
            cairo_arc_negative(self.0, x + w, y + lip, lip, 1.5 * PI, PI);
            cairo_arc(
                self.0,
                x + w - lip - bottom,
                y + h - bottom,
                bottom,
                0.,
                PI * 0.5,
            );
            cairo_arc(
                self.0,
                x + lip + bottom,
                y + h - bottom,
                bottom,
                PI * 0.5,
                PI,
            );
            cairo_arc_negative(self.0, x, y + lip, lip, 0., -PI * 0.5);
            cairo_close_path(self.0);
        }
    }

    fn island(&self, msg: &Message, island: Island, s: Surface) {
        self.island_path(island);
        self.fill_glass(s);
        let r = island.rect;
        let body = Rect::new(r.x + 14., r.y, r.width - 28., r.height);
        if body.width <= 0. || body.height <= 0. {
            return;
        }
        unsafe {
            cairo_save(self.0);
            self.island_path(island);
            cairo_clip(self.0);
        }
        // Keep the label, track and percentage together even during the
        // narrow part of the spring and on small logical outputs.
        let fit = (body.width / 220.).min(body.height / 30.).min(1.);
        let alpha = ((body.width - 80.) / 110.).clamp(0., 1.);
        if alpha > 0. {
            unsafe {
                cairo_translate(self.0, body.x, body.y);
                cairo_scale(self.0, fit, fit);
            }
            self.osd(
                msg,
                Rect::new(0., 0., body.width / fit, body.height / fit),
                s,
                alpha,
            );
        }
        unsafe {
            cairo_restore(self.0);
        }
    }

    fn osd(&self, msg: &Message, r: Rect, s: Surface, alpha: f64) {
        if let Some(pct) = msg.percent {
            self.text(
                &msg.label,
                Rect::new(r.x + 18., r.y, 94., r.height),
                s.ink,
                alpha,
                false,
            );
            if r.width > 175. {
                let track = Rect::new(r.x + 116., r.y + r.height / 2. - 3., r.width - 174., 6.);
                self.round(track, 3., s.ink, alpha * 0.23);
                if pct > 0 {
                    self.round(
                        Rect {
                            width: track.width * f64::from(pct)
                                / if msg.boosted() { 200. } else { 100. },
                            ..track
                        },
                        3.,
                        if msg.boosted() {
                            if s.dark {
                                [1., 0.69, 0.24]
                            } else {
                                [0.86, 0.39, 0.06]
                            }
                        } else {
                            s.accent
                        },
                        alpha,
                    );
                }
                self.text(
                    &msg.percentage(),
                    Rect::new(r.x + r.width - 56., r.y, 46., r.height),
                    s.ink,
                    alpha,
                    true,
                );
            }
        } else {
            let text = if msg.label.is_empty() {
                msg.value.clone()
            } else {
                format!("{}   {}", msg.label, msg.value)
            };
            self.text(
                &text,
                Rect::new(r.x + 14., r.y, r.width - 28., r.height),
                s.ink,
                alpha,
                true,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::dock::{Dock, Scene, apps};
    use soopr_config::schema::DockConfig;
    use soopr_ipc::WorkspaceMode;
    use std::time::Duration;

    fn sample_argb_over_white(pixels: &[u8], stride_w: i32, x: i32, y: i32) -> (u8, [f64; 3]) {
        let idx = ((y * stride_w + x) * 4) as usize;
        // Little-endian Cairo ARGB32: [B, G, R, A] premultiplied.
        let b = f64::from(pixels.get(idx).copied().unwrap_or(0));
        let g = f64::from(pixels.get(idx + 1).copied().unwrap_or(0));
        let r = f64::from(pixels.get(idx + 2).copied().unwrap_or(0));
        let a = pixels.get(idx + 3).copied().unwrap_or(0);
        let inv = 1.0 - f64::from(a) / 255.0;
        (a, [r + 255.0 * inv, g + 255.0 * inv, b + 255.0 * inv])
    }

    #[test]
    fn bar_css_and_native_pixels_match_all_presets() -> Result<(), Box<dyn std::error::Error>> {
        use soopr_theme::{PolarityPolicy, SemanticPalette, render_template_str};
        let msg = Message {
            kind: soopr_ipc::OsdKind::Custom,
            label: String::new(),
            value: "Test".into(),
            percent: None,
        };
        // A stale local opacity must not override the applied CSS token.
        let cfg = ThemeConfig {
            glass_opacity: Some(0.9),
            ..Default::default()
        };
        for preset in ["dark", "light", "catppuccin-mocha", "catppuccin-latte"] {
            let mut palette = SemanticPalette::load_preset(preset, &[], PolarityPolicy::Auto)?;
            for custom in [None, Some(0.38679)] {
                palette.set_surface_style("glass", custom);
                let s = Surface::new(&palette.to_gpu_uniforms(), &cfg, LiquidLevel::Full);
                let (rgb, alpha) = palette.bar_surface();
                assert_eq!(s.bg, [rgb.r, rgb.g, rgb.b].map(|v| f64::from(v) / 255.));
                assert_eq!(s.alpha, alpha);
                for (source, key) in [
                    (
                        include_str!("../../../../assets/templates/waybar.css.j2"),
                        "bar_bg",
                    ),
                    (
                        include_str!("../../../../assets/templates/gtk4.css.j2"),
                        "soopr_bar_bg",
                    ),
                    (
                        include_str!("../../../../assets/templates/swaync.css.j2"),
                        "cc_bar_bg",
                    ),
                ] {
                    let css = render_template_str(source, &palette, None)?;
                    assert!(css.contains(&format!(
                        "@define-color {key} rgba({}, {alpha});",
                        rgb.rgb_csv()
                    )));
                }
                let rect = Rect::new(0., 0., 292., 46.);
                let (island, (w, _)) =
                    paint_rgba(rect, 1.25, |c| c.island(&msg, Island { rect }, s))
                        .ok_or("island")?;
                let pixel = sample_argb_over_white(&island, w, w / 2, 0);
                assert_eq!(pixel.0, (alpha * 255.).round() as u8);
                let [r, g, b, a] = s.bar_pixel().map(|v| (v * 255.).round() as u8);
                let start = (w / 2 * 4) as usize;
                assert_eq!(island.get(start..start + 4), Some([b, g, r, a].as_slice()));
                assert_eq!(pixel, sample_argb_over_white(&island, w, 24, 12));
                let lip = Rect::new(0., 0., 14., 14.);
                for scale in [1., 1.25, 1.5, 1.75] {
                    for rail in [false, true] {
                        for first in [true, false] {
                            let (buf, (w, h)) = paint_rgba(lip, scale, |c| {
                                c.attachment_path(lip, first, rail);
                                c.fill_glass(s);
                            })
                            .ok_or("fillet")?;
                            let side = if first { w - 1 } else { 0 };
                            let (x, y) = if rail { (0, side) } else { (side, 0) };
                            assert_eq!(pixel, sample_argb_over_white(&buf, w, x, y));
                            assert_eq!(0, sample_argb_over_white(&buf, w, w - 1 - x, h - 1 - y).0);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn popup_fillets_share_the_surface_tint_and_curve_inward() -> Result<(), String> {
        let rect = Rect::new(0., 0., 14., 14.);
        let cfg = ThemeConfig {
            glass_opacity: Some(0.48),
            ..Default::default()
        };
        let surface = Surface::new(&Default::default(), &cfg, LiquidLevel::Full);
        for left in [true, false] {
            let (pixels, (w, _)) = paint_rgba(rect, 1., |c| {
                c.fillet_path(rect, left);
                c.fill_glass(surface);
            })
            .ok_or("missing fillet")?;
            let x = if left { 9 } else { 4 };
            assert!((121..=124).contains(&sample_argb_over_white(&pixels, w, x, 0).0));
            assert_eq!(sample_argb_over_white(&pixels, w, x, 11).0, 0);
        }
        Ok(())
    }

    #[test]
    fn rail_fillets_meet_the_square_edge_above_and_below() -> Result<(), String> {
        for clearance in [264. - 10., 36. - 10.] {
            assert_eq!(super::fillet_radius(340., 420., clearance), 14.);
        }
        let bounds = Rect::new(44., 100., 14., 14.);
        for first in [true, false] {
            let (pixels, (w, h)) = paint_rgba(bounds, 1.5, |canvas| {
                canvas.attachment_path(bounds, first, true);
                canvas.color(WHITE, 1.);
                unsafe {
                    cairo_fill(canvas.0);
                }
            })
            .ok_or("rail mask")?;
            let y = if first { h - 1 } else { 0 };
            assert_eq!(sample_argb_over_white(&pixels, w, 0, y).0, 255);
            assert_eq!(sample_argb_over_white(&pixels, w, w - 1, h - 1 - y).0, 0);
        }
        Ok(())
    }

    #[test]
    fn left_island_flares_at_the_bezel_and_keeps_a_46px_body() -> Result<(), String> {
        let output = Rect::new(1200., 30., 1000., 800.);
        let bar = Rect::new(1208., 40., 36., 780.);
        let island = Island::layout(bar, output, 1., true, 1.).ok_or("island")?;
        let rect = island.rect;
        assert_eq!(rect.y, output.y);
        assert_eq!(rect.center().0, output.center().0);
        let (pixels, (w, h)) = paint_rgba(rect, 1., |c| {
            c.island_path(island);
            c.color(WHITE, 1.);
            unsafe {
                cairo_fill(c.0);
            }
        })
        .ok_or("island mask")?;
        for x in [8, w - 9] {
            assert!(sample_argb_over_white(&pixels, w, x, 0).0 > 200);
            assert_eq!(sample_argb_over_white(&pixels, w, x, 22).0, 0);
        }
        assert_eq!(
            (0..h)
                .filter(|&y| sample_argb_over_white(&pixels, w, w / 2, y).0 > 0)
                .count(),
            46
        );
        Ok(())
    }

    #[test]
    fn island_is_flush_with_bar_and_flared_only_at_the_top() -> Result<(), String> {
        let bar = Rect::new(120., 8., 1024., 27.);
        let output = Rect::new(0., 0., 1264., 800.);
        assert_eq!(Island::layout(bar, output, 1., false, 0.), None);
        let island = Island::layout(bar, output, 1., false, 1.).ok_or("missing island")?;
        let rect = island.rect;
        assert_eq!(rect.y, 35.);
        assert_eq!(rect.center().0, bar.center().0);
        let (pixels, (w, _)) = paint_rgba(rect, 1., |c| {
            c.island_path(island);
            c.color(WHITE, 1.);
            unsafe {
                cairo_fill(c.0);
            }
        })
        .ok_or("island mask")?;
        for x in [8, w - 9] {
            assert!(sample_argb_over_white(&pixels, w, x, 0).0 > 200);
            assert_eq!(sample_argb_over_white(&pixels, w, x, 22).0, 0);
        }
        assert_eq!(sample_argb_over_white(&pixels, w, w / 2, 45).0, 255);
        Ok(())
    }

    #[test]
    fn fractional_source_covers_the_full_raster_and_theme_follows_waybar() -> Result<(), String> {
        let rect = Rect::new(0., 0., 312., 48.);
        let sprite = paint(rect, 1.2, |c| c.round(rect, 24., WHITE, 0.48)).ok_or("paint failed")?;
        assert_eq!(sprite.source, Size::from((375, 58)));
        let mut cfg = ThemeConfig::default();
        let theme = ThemeGpuUniforms {
            bar_colors: Some([[32, 38, 50], [247, 248, 249]]),
            ..Default::default()
        };
        let s = Surface::new(&theme, &cfg, LiquidLevel::Subtle);
        assert_eq!(s.bg, [32., 38., 50.].map(|v| v / 255.));
        assert_eq!(s.ink, [247., 248., 249.].map(|v| v / 255.));
        assert!(s.dark);
        for (style, dark, light) in [
            ("glass", 0.55, 0.55),
            ("frosted", 0.74, 0.80),
            ("solid", 1., 1.),
        ] {
            cfg.surface_style = style.into();
            assert_eq!(opacity(&cfg, true), dark);
            assert_eq!(opacity(&cfg, false), light);
        }
        cfg.glass_opacity = Some(0.37);
        assert_eq!(opacity(&cfg, true), 0.37);
        Ok(())
    }

    #[test]
    fn shared_dock_shapes_scale_without_tiles() -> Result<(), String> {
        let surface = Surface::new(&Default::default(), &Default::default(), LiquidLevel::Full);
        let rect = Rect::new(0., 0., 32., 32.);
        for name in ["soopr-settings", "soopr-files", "soopy"] {
            assert!(DOCK_ART.contains_key(name));
            for scale in [1., 1.25, 1.5, 2.] {
                let (pixels, (w, _)) =
                    paint_rgba(rect, scale, |c| c.utility(name, rect, surface)).ok_or("icon")?;
                assert_eq!(w, (32. * scale) as i32);
                assert_eq!(sample_argb_over_white(&pixels, w, 0, 0).0, 0);
                assert!(
                    pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|[_, _, _, a]| *a >= 240)
                );
                assert!(
                    pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|[_, _, _, a]| (1..240).contains(a))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn dock_pill_and_utility_icons_have_no_stroked_edges() -> Result<(), String> {
        let cfg = DockConfig::default();
        let mut dock = Dock::default();
        dock.update(
            Scene {
                area: Rect::new(0., 0., 1280., 800.),
                cfg: &cfg,
                mode: WorkspaceMode::Floating,
                level: LiquidLevel::Full,
                animate: false,
                pointer: (0., 0.),
                wall: Duration::ZERO,
                now: Duration::ZERO,
            },
            apps(&cfg, std::iter::empty()),
            std::iter::empty(),
        );
        let frame = dock.frame.as_ref().ok_or("no dock")?;
        let bounds = frame.glass_bounds();
        let pill = frame.search.ok_or("no pill")?;
        for level in [LiquidLevel::Full, LiquidLevel::Off] {
            let theme = ThemeConfig {
                glass_opacity: Some(0.37),
                ..Default::default()
            };
            let surface = Surface::new(&Default::default(), &theme, level);
            let (pixels, (w, _)) = paint_rgba(bounds, 1., |c| {
                c.dock_surface(frame, &Icons::default(), surface)
            })
            .ok_or("paint")?;
            let pixel = |x: f64, y: f64| {
                sample_argb_over_white(&pixels, w, (x - bounds.x) as i32, (y - bounds.y) as i32)
            };
            let glass = pixel(pill.center().0, frame.body.y + 6.);
            assert_eq!(
                glass.0,
                (surface.bar_pixel().last().ok_or("alpha")? * 255.).round() as u8
            );
            assert_eq!(pixel(pill.center().0, frame.body.y + 1.), glass);
            let fill = pixel(pill.center().0, pill.y + 3.);
            assert!(fill.0 > glass.0);
            assert_eq!(pixel(pill.center().0, pill.y), fill);
            assert_eq!(pixel(pill.center().0, pill.y - 1.), glass);
            for icon in frame.icons.iter().filter(|i| utility(&i.app.name)) {
                assert_eq!(pixel(icon.rect.center().0, icon.rect.y), glass);
                assert_eq!(pixel(icon.rect.x, icon.rect.center().1), glass);
            }
        }
        Ok(())
    }

    #[test]
    fn liquid_glass_dock_renders_curved_dome_and_white_backdrop_contrast() -> Result<(), String> {
        let dock_cfg = DockConfig::default();
        let area = Rect::new(0., 0., 1280., 800.);
        let mut dock = Dock::default();
        dock.update(
            Scene {
                area,
                cfg: &dock_cfg,
                mode: WorkspaceMode::Floating,
                level: LiquidLevel::Full,
                animate: false,
                pointer: (640., 200.),
                wall: Duration::ZERO,
                now: Duration::ZERO,
            },
            apps(&dock_cfg, std::iter::empty()),
            std::iter::empty(),
        );
        let target = dock
            .frame
            .as_ref()
            .and_then(|f| f.icons.first())
            .ok_or("missing icon")?
            .rect
            .center();
        for step in 1..=90 {
            dock.update(
                Scene {
                    area,
                    cfg: &dock_cfg,
                    mode: WorkspaceMode::Floating,
                    level: LiquidLevel::Full,
                    animate: true,
                    pointer: target,
                    wall: Duration::from_millis(step * 16),
                    now: Duration::from_millis(step * 16),
                },
                apps(&dock_cfg, std::iter::empty()),
                std::iter::empty(),
            );
        }
        let frame = dock.frame.as_ref().ok_or("missing hovered frame")?;
        let bounds = frame.glass_bounds();
        let icons = Icons::default();
        let theme_cfg = ThemeConfig::default();

        for (is_dark, bar_colors) in [
            (true, [[17, 17, 27], [235, 238, 250]]),
            (false, [[247, 248, 252], [76, 79, 105]]),
        ] {
            let theme = ThemeGpuUniforms {
                is_dark,
                bar_colors: Some(bar_colors),
                ..Default::default()
            };
            let surface = Surface::new(&theme, &theme_cfg, LiquidLevel::Full);
            let (pixels, (w, _h)) = paint_rgba(bounds, 1.0, |c| {
                c.dock_surface(frame, &icons, surface);
            })
            .ok_or("dock paint failed")?;

            // 1. Curved liquid dome wraps above resting `body.y` at the hovered icon,
            //    while staying transparent above the un-hovered search side of the capsule.
            let dome_x = (target.0 - bounds.x).round() as i32;
            let dome_y = ((frame.body.y - frame.lift - 8.0) - bounds.y).round() as i32;
            let (dome_alpha, _) = sample_argb_over_white(&pixels, w, dome_x, dome_y);
            assert!(
                dome_alpha > 80,
                "expected frosted glass dome above hovered icon"
            );

            let flat_x = ((frame.body.x + 36.0) - bounds.x).round() as i32;
            let far_above_y = ((frame.body.y - frame.lift - 14.0) - bounds.y).round() as i32;
            let (flat_alpha, _) = sample_argb_over_white(&pixels, w, flat_x, far_above_y);
            assert_eq!(flat_alpha, 0, "un-hovered region must not grow a rigid box");

            // 2. Drop shadow below `body.y + body.height` visibly separates from #ffffff white.
            let shadow_x = (frame.body.center().0 - bounds.x).round() as i32;
            let shadow_y = ((frame.body.y + frame.body.height + 3.0) - bounds.y).round() as i32;
            let (shadow_a, shadow_rgb) = sample_argb_over_white(&pixels, w, shadow_x, shadow_y);
            assert!(shadow_a > 0 && shadow_rgb[0] < 252.0);

            // The top edge has the same tint as the unadorned glass below it.
            let sample_x = ((frame.body.x + 48.) - bounds.x).round() as i32;
            let top = (frame.contour_y(frame.body.x + 48.) - bounds.y).ceil() as i32;
            let pixel = |y| sample_argb_over_white(&pixels, w, sample_x, y);
            assert_eq!(pixel(top + 1), pixel(top + 6));
        }
        Ok(())
    }
}
