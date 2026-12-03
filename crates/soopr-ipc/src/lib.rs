#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use serde::{Deserialize, Serialize};

/// Pre-validated sRGB uniform colors pushed from `sooprtheme` to `sooprwm` GPU shaders.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThemeGpuUniforms {
    pub theme_name: String,
    pub is_dark: bool,
    pub active_border_start_srgb: [f32; 4],
    pub active_border_end_srgb: [f32; 4],
    pub inactive_border_srgb: [f32; 4],
    pub urgent_border_srgb: [f32; 4],
    pub shadow_color_srgb: [f32; 4],
    pub backdrop_srgb: [f32; 4],
}

impl Default for ThemeGpuUniforms {
    fn default() -> Self {
        Self {
            theme_name: String::from("soopr-default-dark"),
            is_dark: true,
            active_border_start_srgb: [0.48, 0.64, 0.97, 1.0],
            active_border_end_srgb: [0.73, 0.60, 0.97, 1.0],
            inactive_border_srgb: [0.23, 0.25, 0.32, 1.0],
            urgent_border_srgb: [0.97, 0.46, 0.56, 1.0],
            shadow_color_srgb: [0.04, 0.04, 0.06, 0.45],
            backdrop_srgb: [0.09, 0.09, 0.12, 1.0],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ThemeGpuUniforms;

    #[test]
    fn theme_uniforms_roundtrip_ndjson() -> Result<(), serde_json::Error> {
        let orig = ThemeGpuUniforms::default();
        let line = serde_json::to_string(&orig)?;
        assert!(!line.contains('\n'));
        let decoded: ThemeGpuUniforms = serde_json::from_str(&line)?;
        assert_eq!(orig, decoded);
        Ok(())
    }
}
