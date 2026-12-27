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
use soopr_core::geometry::LogicalRect;

use crate::render::shaders::GlesRenderBackend;

/// Converts nonlinear sRGB `[r, g, b, a]` to premultiplied Oklab `[L*a, A*a, B*a, a]`
/// on the CPU (`02_WM_SPEC.md` §2.3B).
#[must_use]
pub fn srgb_to_premultiplied_oklab(rgba: [f32; 4]) -> [f32; 4] {
    let [sr, sg, sb, sa] = rgba;
    let to_lin = |c: f32| -> f64 {
        let clamped = f64::from(if c.is_finite() {
            c.clamp(0.0, 1.0)
        } else {
            0.0
        });
        if clamped <= 0.04045 {
            clamped / 12.92
        } else {
            ((clamped + 0.055) / 1.055).powf(2.4)
        }
    };

    let r = to_lin(sr);
    let g = to_lin(sg);
    let b = to_lin(sb);
    let alpha = if sa.is_finite() {
        sa.clamp(0.0, 1.0)
    } else {
        1.0
    };

    let l = 0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b;
    let m = 0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b;
    let s = 0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b;

    let l_ = l.cbrt();
    let m_ = m.cbrt();
    let s_ = s.cbrt();

    let big_l = (0.210_454_255_3 * l_ + 0.793_617_785_0 * m_ - 0.004_072_046_8 * s_) as f32;
    let big_a = (1.977_998_495_1 * l_ - 2.428_592_205_0 * m_ + 0.450_593_709_9 * s_) as f32;
    let big_b = (0.025_904_037_1 * l_ + 0.782_771_766_2 * m_ - 0.808_675_766_0 * s_) as f32;

    [big_l * alpha, big_a * alpha, big_b * alpha, alpha]
}

/// Aligns a floating-point logical bounding box outward to multiples of `4` logical pixels so
/// `area.to_physical_precise_round(scale)` maps to exact integers at `1.0x`, `1.25x`, `1.5x`, `1.75x`,
/// and `2.0x` fractional scales with zero subpixel drift (`02_WM_SPEC.md` §2.2 item 2).
#[must_use]
pub fn align_logical_area_4px(
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
) -> Rectangle<i32, Logical> {
    let x0 = (min_x.floor() as i32).div_euclid(4) * 4;
    let y0 = (min_y.floor() as i32).div_euclid(4) * 4;
    let x1 = ((max_x.ceil() as i32) + 3).div_euclid(4) * 4;
    let y1 = ((max_y.ceil() as i32) + 3).div_euclid(4) * 4;
    let w = (x1 - x0).max(4);
    let h = (y1 - y0).max(4);
    Rectangle::new((x0, y0).into(), (w, h).into())
}

/// Quantized uniform snapshot driving `border.frag`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BorderParams {
    pub area: Rectangle<i32, Logical>,
    pub box_logical: [f32; 4],
    pub border_width: f32,
    pub outer_radius: f32,
    pub fill: [f32; 4],
    pub scale: f32,
    pub grad_dir: [f32; 2],
    pub oklab_start: [f32; 4],
    pub oklab_end: [f32; 4],
    pub alpha: f32,
}

impl BorderParams {
    #[expect(
        clippy::too_many_arguments,
        reason = "Constructs normalized logical shader parameters from snapped layout/animation state"
    )]
    #[must_use]
    pub fn compute(
        window_rect_local: LogicalRect,
        border_width_logical: f64,
        corner_radius_logical: f64,
        angle_deg: f64,
        start_srgb: [f32; 4],
        end_srgb: [f32; 4],
        alpha: f32,
        output_scale: f64,
    ) -> Self {
        let bw = border_width_logical.max(0.0);
        let area = align_logical_area_4px(
            window_rect_local.x - 1.,
            window_rect_local.y - 1.,
            window_rect_local.x + window_rect_local.width + 1.,
            window_rect_local.y + window_rect_local.height + 1.,
        );
        let origin = area
            .loc
            .to_physical_precise_round::<_, i32>(output_scale)
            .to_f64()
            .to_logical(output_scale);
        let box_x = (window_rect_local.x - origin.x) as f32;
        let box_y = (window_rect_local.y - origin.y) as f32;
        let box_w = window_rect_local.width.max(1.) as f32;
        let box_h = window_rect_local.height.max(1.) as f32;
        let outer_radius = corner_radius_logical.max(0.) as f32;
        let angle_rad = if angle_deg.is_finite() {
            angle_deg.to_radians()
        } else {
            45.0_f64.to_radians()
        };

        Self {
            area,
            box_logical: [box_x, box_y, box_w, box_h],
            border_width: bw as f32,
            outer_radius,
            fill: [0.; 4],
            scale: output_scale.max(0.5) as f32,
            grad_dir: [angle_rad.cos() as f32, angle_rad.sin() as f32],
            oklab_start: srgb_to_premultiplied_oklab(start_srgb),
            oklab_end: srgb_to_premultiplied_oklab(end_srgb),
            alpha: alpha.clamp(0.0, 1.0),
        }
    }

    #[must_use]
    pub fn to_uniforms(self) -> Vec<Uniform<'static>> {
        vec![
            Uniform::new("u_box_logical", self.box_logical),
            Uniform::new("u_border_width", self.border_width),
            Uniform::new("u_outer_radius", self.outer_radius),
            Uniform::new("u_fill", self.fill),
            Uniform::new("u_scale", self.scale),
            Uniform::new("u_grad_dir", self.grad_dir),
            Uniform::new("u_oklab_start", self.oklab_start),
            Uniform::new("u_oklab_end", self.oklab_end),
        ]
    }
}

/// Persistent per-window cached `PixelShaderElement` preserving stable damage `Id` & `CommitCounter`
/// across idle frames so static windows cause 0 damage/redraws.
#[derive(Debug, Default)]
pub struct CachedBorderVisual {
    elem: Option<PixelShaderElement>,
    last_context: Option<ErasedContextId>,
    last_params: Option<BorderParams>,
}

impl CachedBorderVisual {
    pub fn build_element(
        &mut self,
        ctx_id: &ErasedContextId,
        program: &GlesPixelProgram,
        params: BorderParams,
    ) -> BorderElement {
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
            return BorderElement(elem);
        }

        if let Some(ref mut elem) = self.elem {
            if self.last_params != Some(params) {
                elem.resize(params.area, None);
                elem.update_uniforms(params.to_uniforms());
                self.last_params = Some(params);
            }
            BorderElement(elem.clone())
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
            BorderElement(elem)
        }
    }
}

/// RenderElement wrapper around `PixelShaderElement` implementing `RenderElement<R>` for both
/// `GlesRenderer` (Winit) and `TtyRenderer` (`MultiRenderer`).
#[derive(Debug, Clone)]
pub struct BorderElement(pub PixelShaderElement);

impl Element for BorderElement {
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

impl<R> RenderElement<R> for BorderElement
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
    use smithay::utils::Scale;

    use super::{align_logical_area_4px, srgb_to_premultiplied_oklab};

    fn oklab_to_srgb_cpu(lab: [f32; 3]) -> [f32; 3] {
        let [big_l, big_a, big_b] = lab;
        let l_ = f64::from(big_l)
            + 0.396_337_777_4 * f64::from(big_a)
            + 0.215_803_757_3 * f64::from(big_b);
        let m_ = f64::from(big_l)
            - 0.105_561_345_8 * f64::from(big_a)
            - 0.063_854_172_8 * f64::from(big_b);
        let s_ = f64::from(big_l)
            - 0.089_484_177_5 * f64::from(big_a)
            - 1.291_485_548_0 * f64::from(big_b);

        let l = l_ * l_ * l_;
        let m = m_ * m_ * m_;
        let s = s_ * s_ * s_;

        let lin = [
            4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s,
            -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s,
            -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701_0 * s,
        ];
        let to_srgb = |c: f64| -> f32 {
            let cl = c.max(0.0);
            if cl < 0.0031308 {
                (cl * 12.92) as f32
            } else {
                (1.055 * cl.max(1e-5).powf(1.0 / 2.4) - 0.055) as f32
            }
        };
        let [lr, lg, lb] = lin;
        [to_srgb(lr), to_srgb(lg), to_srgb(lb)]
    }

    #[test]
    fn oklab_premultiplied_roundtrip_is_accurate_and_zero_safe() {
        for sample in [
            [0.0, 0.0, 0.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
            [0.48, 0.64, 0.97, 1.0],
            [0.73, 0.60, 0.97, 0.75],
            [0.97, 0.46, 0.56, 0.5],
        ] {
            let [l, a, b, alpha] = srgb_to_premultiplied_oklab(sample);
            assert!(l.is_finite() && a.is_finite() && b.is_finite());
            let [rr, rg, rb] = oklab_to_srgb_cpu([l / alpha, a / alpha, b / alpha]);
            let [sr, sg, sb, _] = sample;
            assert!((rr - sr).abs() < 2e-4);
            assert!((rg - sg).abs() < 2e-4);
            assert!((rb - sb).abs() < 2e-4);
        }

        let zero_alpha = srgb_to_premultiplied_oklab([0.5, 0.2, 0.8, 0.0]);
        assert_eq!(zero_alpha, [0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn four_pixel_logical_alignment_eliminates_fractional_scale_drift() {
        let area = align_logical_area_4px(10.3, 15.8, 812.4, 614.2);
        assert_eq!(area.loc.x.rem_euclid(4), 0);
        assert_eq!(area.loc.y.rem_euclid(4), 0);
        assert_eq!(area.size.w.rem_euclid(4), 0);
        assert_eq!(area.size.h.rem_euclid(4), 0);

        for raw in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let phys = area.to_physical_precise_round::<_, i32>(Scale::from(raw));
            assert!((f64::from(phys.loc.x) - f64::from(area.loc.x) * raw).abs() < 1e-6);
            assert!((f64::from(phys.size.w) - f64::from(area.size.w) * raw).abs() < 1e-6);
        }
    }
}
