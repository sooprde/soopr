//! A diagonal RGB color matrix applied to the final damaged pixels. Smithay's
//! solid shader supplies the gains, GLES destination blending does the multiply.
use super::shaders::GlesRenderBackend;
use smithay::{
    backend::renderer::{
        element::{Element, Id, RenderElement},
        gles::ffi,
        utils::CommitCounter,
    },
    utils::{Buffer, Physical, Rectangle, Scale, user_data::UserDataMap},
};

// Logarithmic black-body approximation for the warm side of daylight,
// normalized at 6500 K so enabling the neutral setting is a true no-op.
fn gains(kelvin: u16) -> [f32; 4] {
    let t = f32::from(kelvin.clamp(2500, 6500)) / 100.;
    let green = |t: f32| 99.4708 * t.ln() - 161.11957;
    let blue = |t: f32| 138.51773 * (t - 10.).ln() - 305.0448;
    [1., green(t) / green(65.), blue(t) / blue(65.), 1.]
}

#[derive(Debug, Clone)]
pub struct NightLight {
    id: Id,
    commit: CommitCounter,
    geometry: Rectangle<i32, Physical>,
    temperature: u16,
    color: [f32; 4],
}

impl Default for NightLight {
    fn default() -> Self {
        Self {
            id: Id::new(),
            commit: CommitCounter::default(),
            geometry: Rectangle::default(),
            temperature: 6500,
            color: [1.; 4],
        }
    }
}

impl NightLight {
    pub fn element(&mut self, geometry: Rectangle<i32, Physical>, temperature: u16) -> Self {
        if self.temperature != temperature {
            self.temperature = temperature;
            self.color = gains(temperature);
            self.commit.increment();
        }
        self.geometry = geometry;
        self.clone()
    }
}

impl Element for NightLight {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.commit
    }
    fn geometry(&self, _: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(
            (
                f64::from(self.geometry.size.w),
                f64::from(self.geometry.size.h),
            )
                .into(),
        )
    }
}

impl<R: GlesRenderBackend> RenderElement<R> for NightLight {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        _: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _: &[Rectangle<i32, Physical>],
        _: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        R::with_gles_frame_damage(frame, dst, damage, |gf| {
            // SAFETY: the current GLES context belongs to this frame. Use
            // GlesFrame's inherent shader method to keep blending enabled.
            gf.with_context(|gl| unsafe {
                gl.Enable(ffi::BLEND);
                gl.BlendFunc(ffi::ZERO, ffi::SRC_COLOR);
            })?;
            let result = gf.draw_solid(dst, damage, self.color.into());
            // SAFETY: restore premultiplied source-over even on draw failure.
            gf.with_context(|gl| unsafe { gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA) })?;
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn neutral_is_identity_and_warming_preserves_red_and_alpha() {
        assert_eq!(gains(6500), [1.; 4]);
        assert_eq!(gains(9000), gains(6500));
        assert_eq!(gains(0), gains(2500));
        let mut previous = (0., 0.);
        for k in 2500..=6500 {
            let [r, g, b, a] = gains(k);
            assert_eq!((r, a), (1., 1.));
            assert!(b <= g && g <= 1. && g >= previous.0 && b >= previous.1);
            previous = (g, b);
        }
    }
}
