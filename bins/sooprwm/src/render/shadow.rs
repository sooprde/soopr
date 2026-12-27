use smithay::{
    backend::renderer::{
        ErasedContextId,
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        gles::{GlesPixelProgram, GlesRenderer, Uniform, element::PixelShaderElement},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{
        Buffer as BufferCoord, Logical, Physical, Point, Rectangle, Scale, Transform,
        user_data::UserDataMap,
    },
};
use soopr_config::ShadowConfig;
use soopr_core::geometry::LogicalRect;

use crate::render::{border::align_logical_area_4px, shaders::GlesRenderBackend};

/// Quantized uniform snapshot driving `shadow.frag` (`02_WM_SPEC.md` §2.3C, 0 FBOs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShadowParams {
    pub area: Rectangle<i32, Logical>,
    pub shadow_box_logical: [f32; 4],
    pub win_box_logical: [f32; 4],
    pub sigma: f32,
    pub shadow_radius: f32,
    pub win_radius: f32,
    pub scale: f32,
    pub shadow_color: [f32; 4],
    pub alpha: f32,
}

impl ShadowParams {
    #[must_use]
    pub fn compute(
        window_rect_local: LogicalRect,
        corner_radius_logical: f64,
        cfg: &ShadowConfig,
        shadow_color_srgb: [f32; 4],
        is_focused: bool,
        anim_opacity: f32,
        output_scale: f64,
    ) -> Self {
        let sigma = (cfg.radius.max(0.0) * 0.5).max(0.5);
        let pad = (3.0 * sigma).ceil() + 2.0;

        let min_half = window_rect_local.width.min(window_rect_local.height) * 0.45;
        let spread = cfg.spread.max(-min_half);
        let [off_x, off_y] = cfg.offset;

        let sx = window_rect_local.x - spread + off_x;
        let sy = window_rect_local.y - spread + off_y;
        let sw = (window_rect_local.width + 2.0 * spread).max(2.0);
        let sh = (window_rect_local.height + 2.0 * spread).max(2.0);

        let min_x = (sx - pad).min(window_rect_local.x - 2.0);
        let min_y = (sy - pad).min(window_rect_local.y - 2.0);
        let max_x = (sx + sw + pad).max(window_rect_local.x + window_rect_local.width + 2.0);
        let max_y = (sy + sh + pad).max(window_rect_local.y + window_rect_local.height + 2.0);

        let area = align_logical_area_4px(min_x, min_y, max_x, max_y);
        let origin = area
            .loc
            .to_physical_precise_round::<_, i32>(output_scale)
            .to_f64()
            .to_logical(output_scale);
        let area_x = origin.x;
        let area_y = origin.y;

        let [sr, sg, sb, sa] = shadow_color_srgb;
        let base_op = if is_focused {
            cfg.opacity_active
        } else {
            cfg.opacity_inactive
        };
        let theme_scale = (sa.clamp(0.0, 1.0) / 0.45).clamp(0.0, 1.5);
        let eff_alpha = (base_op.clamp(0.0, 1.0) * theme_scale).clamp(0.0, 1.0);

        let r = corner_radius_logical.max(0.0);
        let shadow_radius = (r + spread).max(0.0) as f32;

        Self {
            area,
            shadow_box_logical: [
                (sx - area_x) as f32,
                (sy - area_y) as f32,
                sw as f32,
                sh as f32,
            ],
            win_box_logical: [
                (window_rect_local.x - area_x) as f32,
                (window_rect_local.y - area_y) as f32,
                window_rect_local.width.max(1.0) as f32,
                window_rect_local.height.max(1.0) as f32,
            ],
            sigma: sigma as f32,
            shadow_radius,
            win_radius: r as f32,
            scale: output_scale.max(0.5) as f32,
            shadow_color: [
                sr.clamp(0.0, 1.0),
                sg.clamp(0.0, 1.0),
                sb.clamp(0.0, 1.0),
                eff_alpha,
            ],
            alpha: anim_opacity.clamp(0.0, 1.0),
        }
    }

    #[must_use]
    pub fn to_uniforms(self) -> Vec<Uniform<'static>> {
        vec![
            Uniform::new("u_shadow_box_logical", self.shadow_box_logical),
            Uniform::new("u_win_box_logical", self.win_box_logical),
            Uniform::new("u_sigma", self.sigma),
            Uniform::new("u_shadow_radius", self.shadow_radius),
            Uniform::new("u_win_radius", self.win_radius),
            Uniform::new("u_scale", self.scale),
            Uniform::new("u_shadow_color", self.shadow_color),
        ]
    }
}

/// Persistent per-window cached analytic `erf()` shadow element preserving stable `Id` & `CommitCounter`.
#[derive(Debug, Default)]
pub struct CachedShadowVisual {
    elem: Option<PixelShaderElement>,
    last_context: Option<ErasedContextId>,
    last_params: Option<ShadowParams>,
}

impl CachedShadowVisual {
    pub fn build_element(
        &mut self,
        ctx_id: &ErasedContextId,
        program: &GlesPixelProgram,
        params: ShadowParams,
    ) -> ShadowElement {
        let ctx_changed = self.last_context.as_ref() != Some(ctx_id);
        let alpha_changed = self
            .last_params
            .is_some_and(|p| (p.alpha - params.alpha).abs() > 1e-4);

        if self.elem.is_none() || ctx_changed || alpha_changed {
            let elem = PixelShaderElement::new(
                program.clone(),
                params.area,
                None,
                params.alpha,
                params.to_uniforms(),
                Kind::Unspecified,
            );
            self.elem = Some(elem.clone());
            self.last_context = Some(ctx_id.clone());
            self.last_params = Some(params);
            return ShadowElement(elem);
        }

        if let Some(ref mut elem) = self.elem {
            if self.last_params != Some(params) {
                elem.resize(params.area, None);
                elem.update_uniforms(params.to_uniforms());
                self.last_params = Some(params);
            }
            ShadowElement(elem.clone())
        } else {
            let elem = PixelShaderElement::new(
                program.clone(),
                params.area,
                None,
                params.alpha,
                params.to_uniforms(),
                Kind::Unspecified,
            );
            self.elem = Some(elem.clone());
            self.last_params = Some(params);
            ShadowElement(elem)
        }
    }
}

/// RenderElement wrapper for `shadow.frag` supporting both `GlesRenderer` and `TtyRenderer`.
#[derive(Debug, Clone)]
pub struct ShadowElement(pub PixelShaderElement);

impl Element for ShadowElement {
    #[inline]
    fn id(&self) -> &Id {
        self.0.id()
    }

    #[inline]
    fn current_commit(&self) -> CommitCounter {
        self.0.current_commit()
    }

    #[inline]
    fn src(&self) -> Rectangle<f64, BufferCoord> {
        self.0.src()
    }

    #[inline]
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.0.geometry(scale)
    }

    #[inline]
    fn transform(&self) -> Transform {
        self.0.transform()
    }

    #[inline]
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.0.damage_since(scale, commit)
    }

    #[inline]
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.0.opaque_regions(scale)
    }

    #[inline]
    fn alpha(&self) -> f32 {
        self.0.alpha()
    }

    #[inline]
    fn kind(&self) -> Kind {
        self.0.kind()
    }

    #[inline]
    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.0.location(scale)
    }
}

impl<R> RenderElement<R> for ShadowElement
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
        cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        R::with_gles_frame_damage(frame, dst, damage, |gf| {
            RenderElement::<GlesRenderer>::draw(
                &self.0,
                gf,
                src,
                dst,
                damage,
                opaque_regions,
                cache,
            )
        })
    }

    #[inline]
    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use soopr_config::ShadowConfig;
    use soopr_core::geometry::LogicalRect;

    use super::ShadowParams;

    #[test]
    fn shadow_params_enforce_minimum_sigma_and_4px_aligned_bounds() {
        let cfg = ShadowConfig {
            radius: 0.0,
            ..ShadowConfig::default()
        };
        let win = LogicalRect::new(100.0, 80.0, 600.0, 400.0);
        let p = ShadowParams::compute(win, 10.0, &cfg, [0.04, 0.04, 0.06, 0.45], true, 1.0, 1.5);
        assert!(p.sigma >= 0.5);
        assert_eq!(p.area.loc.x.rem_euclid(4), 0);
        assert_eq!(p.area.loc.y.rem_euclid(4), 0);
        assert_eq!(p.area.size.w.rem_euclid(4), 0);
        assert_eq!(p.area.size.h.rem_euclid(4), 0);
        assert!(p.area.size.w > 600 && p.area.size.h > 400);
    }
}
