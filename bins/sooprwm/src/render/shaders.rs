use std::{ffi::CString, sync::Arc};

use ahash::AHashMap;
use smithay::{
    backend::renderer::{
        Color32F, ErasedContextId, Frame, ImportAll, ImportMem, Renderer,
        gles::{
            GlesError, GlesFrame, GlesPixelProgram, GlesRenderer, GlesTexProgram, GlesTexture,
            UniformName, UniformType, ffi,
        },
        multigpu::Error as MultiError,
    },
    utils::{Physical, Rectangle},
};

use crate::backend::tty::kms::{TtyGbmBackend, TtyRenderer};

/// Single-pass rounded corners & CSD shadow margin crop (`02_WM_SPEC.md` §2.3A).
pub const CLIPPED_SURFACE_FRAG: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;

#if defined(SOLID)
uniform vec4 u_solid;
#elif defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

// Shared with Smithay's vertex shader. Positions are physical pixels.
uniform mat3 tex_matrix;
uniform vec2 u_geo_size;
uniform vec2 u_geo_offset;
uniform float u_corner_radius;
uniform float u_border_alpha;
uniform vec4 u_bar_tint;
uniform float u_left_rail;
uniform float u_scale;

float rounded_box_sdf(vec2 p, vec2 half_size, float r) {
    vec2 q = abs(p) - half_size + vec2(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

void main() {
#if defined(SOLID)
    vec4 color = u_solid;
#else
    vec4 color = texture2D(tex, v_coords);
#endif
#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0);
#endif

    // Smithay maps destination pixels to UV with orthogonal scaled axes.
    // Undo that exact map, including viewport crop, rotation and EGL Y-flip.
    vec2 uv = v_coords - tex_matrix[2].xy;
    vec2 x = tex_matrix[0].xy;
    vec2 y = tex_matrix[1].xy;
    vec2 local_pos = vec2(dot(uv, x), dot(uv, y)) / vec2(dot(x, x), dot(y, y)) - u_geo_offset;
    vec2 half_size = u_geo_size * 0.5;
    float r = min(u_corner_radius, min(half_size.x, half_size.y));

    // The two corners against the bar meet the native concave fillets.
    if (u_bar_tint.a > 0.0 && (u_left_rail > 0.5 ? local_pos.x < half_size.x : local_pos.y < half_size.y)) {
        r = 0.0;
    }
    float dist = rounded_box_sdf(local_pos - half_size, half_size, r);
    float clip_mask = smoothstep(-0.5, 0.5, -dist);

    // The ring is blended over the client. Without compensation the
    // inner arc's partial coverage is multiplied twice (a dark hairline).
    if (u_border_alpha > 0.0 && clip_mask > 0.0 && clip_mask < 1.0) {
        clip_mask /= mix(1.0, clip_mask, u_border_alpha);
    }

    // Normalize only flat glass, preserving text, widgets, transparent
    // margins and outer corner coverage. GTK can partially cover the last
    // column at fractional scale even on the square part of a popup.
    if (u_bar_tint.a > 0.0 && color.a > 0.0) {
        vec2 edge = half_size - abs(local_pos - half_size);
        // Split the square side and the adjacent native sprite at a
        // single physical pixel boundary. Only the outer curve needs AA.
        bool rail = u_left_rail > 0.5;
        float depth = rail ? local_pos.x : local_pos.y;
        float extent = rail ? u_geo_size.x : u_geo_size.y;
        float lateral = rail ? edge.y : edge.x;
        bool square = depth >= 0.0 && depth < extent - 20.0 * u_scale;
        if (square) {
            clip_mask = step(0.0, lateral);
        }
        bool side = square && min(lateral, depth) < 1.0;
        float coverage = color.a / u_bar_tint.a;
        vec3 delta = abs(color.rgb - u_bar_tint.rgb * coverage);
        if ((abs(color.a - u_bar_tint.a) < 1.5 / 255.0 || (side && coverage < 1.0))
            && all(lessThan(delta, vec3(1.6 / 255.0)))) {
            color = u_bar_tint;
        }
    }
    color *= (alpha * clip_mask);

#if defined(DEBUG_FLAGS)
    if (tint == 1.0) {
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
    }
#endif
    gl_FragColor = color;
}
"#;

/// Hollow perceptual Oklab gradient border (`02_WM_SPEC.md` §2.3B; no `#version 100` header).
pub const BORDER_FRAG: &str = r#"precision highp float;

varying vec2 v_coords;
uniform vec2 size;
uniform float alpha;
#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform vec4 u_box_logical;
uniform float u_border_width;
uniform float u_outer_radius;
uniform vec4 u_fill;
uniform float u_scale;
uniform vec2 u_grad_dir;
uniform vec4 u_oklab_start;
uniform vec4 u_oklab_end;

float rounded_box_sdf(vec2 p, vec2 b, float r) {
    vec2 q = abs(p) - b + vec2(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

vec3 oklab_to_srgb_nonlinear(vec3 lab) {
    float l_ = lab.x + 0.3963377774 * lab.y + 0.2158037573 * lab.z;
    float m_ = lab.x - 0.1055613458 * lab.y - 0.0638541728 * lab.z;
    float s_ = lab.x - 0.0894841775 * lab.y - 1.2914855480 * lab.z;

    float l = l_ * l_ * l_;
    float m = m_ * m_ * m_;
    float s = s_ * s_ * s_;

    vec3 lin = vec3(
         4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s
    );
    vec3 lin_clamped = max(lin, vec3(0.0));
    vec3 lo = lin_clamped * 12.92;
    vec3 hi = 1.055 * pow(max(lin_clamped, vec3(1e-5)), vec3(1.0 / 2.4)) - 0.055;
    return mix(lo, hi, step(vec3(0.0031308), lin_clamped));
}

void main() {
    vec2 pos = v_coords * floor(size * u_scale + 0.5) / u_scale;
    vec2 half_outer = u_box_logical.zw * 0.5;
    vec2 center = (pos - u_box_logical.xy) - half_outer;
    float half_px = 0.5 / max(u_scale, 0.5);

    float outer_r = min(u_outer_radius, min(half_outer.x, half_outer.y));
    float d_outer = rounded_box_sdf(center, half_outer, outer_r);
    float mask_outer = smoothstep(-half_px, half_px, -d_outer);
    if (mask_outer <= 0.0) {
        gl_FragColor = vec4(0.0);
        return;
    }

    vec2 half_inner = max(half_outer - vec2(u_border_width), vec2(0.0));
    float inner_r = max(outer_r - u_border_width, 0.0);
    float d_inner = rounded_box_sdf(center, half_inner, inner_r);
    float mask_inner = smoothstep(-half_px, half_px, -d_inner);

    float ring_alpha = mask_outer * (1.0 - mask_inner);
    if (ring_alpha <= 0.0) {
        gl_FragColor = u_fill;
        return;
    }

    vec2 box_uv = clamp((pos - u_box_logical.xy) / max(u_box_logical.zw, vec2(1e-4)), 0.0, 1.0);
    float t = clamp(dot(box_uv - vec2(0.5), u_grad_dir) + 0.5, 0.0, 1.0);
    vec4 pm_lab = mix(u_oklab_start, u_oklab_end, t);
    float a_out = pm_lab.w * ring_alpha * alpha;
    vec3 unpremul_lab = pm_lab.xyz / max(pm_lab.w, 1e-4);
    vec3 srgb = oklab_to_srgb_nonlinear(unpremul_lab);

    vec4 color = vec4(srgb * a_out, a_out) + u_fill * mask_inner;
#if defined(DEBUG_FLAGS)
    if (tint == 1.0) {
        color = vec4(0.2, 0.0, 0.2, 0.2) + color * 0.8;
    }
#endif
    gl_FragColor = color;
}
"#;

/// Analytic 4-sample `erf()` Gaussian drop shadow (`02_WM_SPEC.md` §2.3C; zero FBOs).
pub const SHADOW_FRAG: &str = r#"precision highp float;

varying vec2 v_coords;
uniform vec2 size;
uniform float alpha;
#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform vec4 u_shadow_box_logical;
uniform vec4 u_win_box_logical;
uniform float u_sigma;
uniform float u_shadow_radius;
uniform float u_win_radius;
uniform float u_scale;
uniform vec4 u_shadow_color;

float rounded_box_sdf(vec2 p, vec2 b, float r) {
    vec2 q = abs(p) - b + vec2(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

float erf_approx(float x) {
    float s = sign(x);
    float a = abs(x);
    float t = 1.0 / (1.0 + 0.3275911 * a);
    float poly = (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t;
    return s * (1.0 - poly * exp(-a * a));
}

void main() {
    vec2 pos = v_coords * floor(size * u_scale + 0.5) / u_scale;

    // Fast cutout inside opaque/clipped interior window + border footprint.
    vec2 win_half = u_win_box_logical.zw * 0.5;
    vec2 win_center = (pos - u_win_box_logical.xy) - win_half;
    float win_r = min(u_win_radius, min(win_half.x, win_half.y));
    float d_win = rounded_box_sdf(win_center, win_half, win_r);
    float half_px = 0.5 / max(u_scale, 0.5);
    float win_mask = smoothstep(-half_px, half_px, -d_win);
    if (win_mask >= 1.0) {
        gl_FragColor = vec4(0.0);
        return;
    }

    vec2 shadow_half = max(u_shadow_box_logical.zw * 0.5, vec2(1.0));
    vec2 p = pos - (u_shadow_box_logical.xy + shadow_half);
    float sigma = max(u_sigma, 0.5);
    float inv_s2 = 1.0 / (sigma * 1.41421356);
    float sr = min(u_shadow_radius, min(shadow_half.x, shadow_half.y));

    float y_low = max(-shadow_half.y, p.y - 3.0 * sigma);
    float y_high = min(shadow_half.y, p.y + 3.0 * sigma);
    float shadow_val = 0.0;

    if (y_high > y_low) {
        float step_y = (y_high - y_low) * 0.25;
        float corner_y = shadow_half.y - sr;
        for (int i = 0; i < 4; i++) {
            float y0 = y_low + float(i) * step_y;
            float y1 = y0 + step_y;
            float y_mid = 0.5 * (y0 + y1);

            float wx = shadow_half.x;
            if (abs(y_mid) > corner_y && sr > 0.0) {
                float dy = abs(y_mid) - corner_y;
                wx = (shadow_half.x - sr) + sqrt(max(sr * sr - dy * dy, 0.0));
            }

            float ix = 0.5 * (erf_approx((wx - p.x) * inv_s2) + erf_approx((wx + p.x) * inv_s2));
            float wy = 0.5 * (erf_approx((y1 - p.y) * inv_s2) - erf_approx((y0 - p.y) * inv_s2));
            shadow_val += ix * wy;
        }
    }

    float out_alpha = clamp(shadow_val, 0.0, 1.0) * (1.0 - win_mask) * u_shadow_color.a * alpha;
    vec4 color = vec4(u_shadow_color.rgb * out_alpha, out_alpha);

#if defined(DEBUG_FLAGS)
    if (tint == 1.0) {
        color = vec4(0.0, 0.0, 0.25, 0.2) + color * 0.8;
    }
#endif
    gl_FragColor = color;
}
"#;

/// Dual Kawase 5-tap downsample `GlesTexProgram` (`#version 100` + `//_DEFINES_`, `02_WM_SPEC.md` §2.3D).
pub const BLUR_DOWN_FRAG: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;

#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform vec2 u_half_pixel;
uniform float u_offset;

void main() {
    vec2 d = u_half_pixel * u_offset;
    vec4 sum = texture2D(tex, v_coords) * 4.0;
    sum += texture2D(tex, v_coords - d);
    sum += texture2D(tex, v_coords + d);
    sum += texture2D(tex, v_coords + vec2(d.x, -d.y));
    sum += texture2D(tex, v_coords - vec2(d.x, -d.y));
    vec4 color = (sum / 8.0) * alpha;

#if defined(NO_ALPHA)
    color = vec4(color.rgb, alpha);
#endif
#if defined(DEBUG_FLAGS)
    if (tint == 1.0) {
        color = vec4(0.0, 0.15, 0.2, 0.2) + color * 0.8;
    }
#endif
    gl_FragColor = color;
}
"#;

/// Dual Kawase 8-tap upsample `GlesTexProgram` with saturation & dither (`#version 100` + `//_DEFINES_`).
pub const BLUR_UP_FRAG: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;

#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform vec2 u_half_pixel;
uniform float u_offset;
uniform float u_saturation;
uniform float u_noise;

float hash12(vec2 p) {
    vec3 p3 = fract(vec3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}

void main() {
    vec2 d = u_half_pixel * u_offset;
    vec4 sum = texture2D(tex, v_coords + vec2(-d.x * 2.0, 0.0));
    sum += texture2D(tex, v_coords + vec2(-d.x, d.y)) * 2.0;
    sum += texture2D(tex, v_coords + vec2(0.0, d.y * 2.0));
    sum += texture2D(tex, v_coords + vec2(d.x, d.y)) * 2.0;
    sum += texture2D(tex, v_coords + vec2(d.x * 2.0, 0.0));
    sum += texture2D(tex, v_coords + vec2(d.x, -d.y)) * 2.0;
    sum += texture2D(tex, v_coords + vec2(0.0, -d.y * 2.0));
    sum += texture2D(tex, v_coords + vec2(-d.x, -d.y)) * 2.0;

    vec4 color = sum / 12.0;
    float luma = dot(color.rgb, vec3(0.2126, 0.7152, 0.0722));
    color.rgb = clamp(mix(vec3(luma), color.rgb, u_saturation), 0.0, 1.0);
    float dither = (hash12(gl_FragCoord.xy) - 0.5) * u_noise;
    color.rgb = clamp(color.rgb + vec3(dither), 0.0, 1.0);
    color *= alpha;

#if defined(NO_ALPHA)
    color = vec4(color.rgb, alpha);
#endif
#if defined(DEBUG_FLAGS)
    if (tint == 1.0) {
        color = vec4(0.15, 0.15, 0.0, 0.2) + color * 0.8;
    }
#endif
    gl_FragColor = color;
}
"#;

const RAW_QUAD_VERT: &str = r#"#version 100
attribute vec2 a_pos;
varying vec2 v_uv;
void main() {
    v_uv = a_pos * 0.5 + 0.5;
    gl_Position = vec4(a_pos, 0.0, 1.0);
}
"#;

const RAW_KAWASE_DOWN_FRAG: &str = r#"#version 100
precision highp float;
uniform sampler2D u_tex;
uniform vec2 u_half_pixel;
uniform float u_offset;
uniform vec2 u_uv_min;
uniform vec2 u_uv_max;
varying vec2 v_uv;

vec2 c_uv(vec2 uv) {
    return clamp(uv, u_uv_min, u_uv_max);
}

void main() {
    vec2 d = u_half_pixel * u_offset;
    vec4 sum = texture2D(u_tex, c_uv(v_uv)) * 4.0;
    sum += texture2D(u_tex, c_uv(v_uv - d));
    sum += texture2D(u_tex, c_uv(v_uv + d));
    sum += texture2D(u_tex, c_uv(v_uv + vec2(d.x, -d.y)));
    sum += texture2D(u_tex, c_uv(v_uv - vec2(d.x, -d.y)));
    gl_FragColor = vec4((sum / 8.0).rgb, 1.0);
}
"#;

const RAW_KAWASE_UP_FRAG: &str = r#"#version 100
precision highp float;
uniform sampler2D u_tex;
uniform vec2 u_half_pixel;
uniform float u_offset;
uniform vec2 u_uv_min;
uniform vec2 u_uv_max;
uniform float u_saturation;
uniform float u_noise;
uniform float u_apply_finish;
varying vec2 v_uv;

vec2 c_uv(vec2 uv) {
    return clamp(uv, u_uv_min, u_uv_max);
}

float hash12(vec2 p) {
    vec3 p3 = fract(vec3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}

void main() {
    vec2 d = u_half_pixel * u_offset;
    vec4 sum = texture2D(u_tex, c_uv(v_uv + vec2(-d.x * 2.0, 0.0)));
    sum += texture2D(u_tex, c_uv(v_uv + vec2(-d.x, d.y))) * 2.0;
    sum += texture2D(u_tex, c_uv(v_uv + vec2(0.0, d.y * 2.0)));
    sum += texture2D(u_tex, c_uv(v_uv + vec2(d.x, d.y))) * 2.0;
    sum += texture2D(u_tex, c_uv(v_uv + vec2(d.x * 2.0, 0.0)));
    sum += texture2D(u_tex, c_uv(v_uv + vec2(d.x, -d.y))) * 2.0;
    sum += texture2D(u_tex, c_uv(v_uv + vec2(0.0, -d.y * 2.0)));
    sum += texture2D(u_tex, c_uv(v_uv + vec2(-d.x, -d.y))) * 2.0;

    vec3 rgb = (sum / 12.0).rgb;
    if (u_apply_finish > 0.5) {
        float luma = dot(rgb, vec3(0.2126, 0.7152, 0.0722));
        rgb = clamp(mix(vec3(luma), rgb, u_saturation), 0.0, 1.0);
        float dither = (hash12(gl_FragCoord.xy) - 0.5) * u_noise;
        rgb = clamp(rgb + vec3(dither), 0.0, 1.0);
    }
    gl_FragColor = vec4(rgb, 1.0);
}
"#;

const RAW_BLUR_COMPOSITE_VERT: &str = r#"#version 100
attribute vec2 a_unit_pos;
uniform mat3 u_projection;
uniform vec4 u_quad_phys;
uniform vec2 u_clip_origin_phys;
uniform mat3 u_mask_tex_mat;
varying vec2 v_screen_uv;
varying vec2 v_local_phys;
varying vec2 v_mask_uv;

void main() {
    vec2 phys_pos = a_unit_pos * u_quad_phys.zw + u_quad_phys.xy;
    vec3 clip_pos = u_projection * vec3(phys_pos, 1.0);
    gl_Position = vec4(clip_pos, 1.0);
    v_screen_uv = clip_pos.xy * 0.5 + 0.5;
    v_local_phys = phys_pos - u_clip_origin_phys;
    v_mask_uv = (u_mask_tex_mat * vec3(v_local_phys, 1.0)).xy;
}
"#;

const RAW_BLUR_COMPOSITE_FRAG: &str = r#"#version 100
precision highp float;
uniform sampler2D u_blur_tex;
uniform vec4 u_blur_uv;
uniform sampler2D u_mask_tex;
uniform vec2 u_clip_size_phys;
uniform float u_corner_radius_phys;
uniform float u_alpha;
uniform float u_has_mask;
uniform float u_seam;
uniform float u_ignore_alpha;
varying vec2 v_screen_uv;
varying vec2 v_local_phys;
varying vec2 v_mask_uv;

float rounded_box_sdf(vec2 p, vec2 half_size, float r) {
    vec2 q = abs(p) - half_size + vec2(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

void main() {
    vec2 half_size = u_clip_size_phys * 0.5;
    float r = min(u_corner_radius_phys, min(half_size.x, half_size.y));
    if (u_seam > 0.5 && (u_seam > 1.5 ? v_local_phys.x < half_size.x : v_local_phys.y < half_size.y)) {
        r = 0.0;
    }
    float dist = rounded_box_sdf(v_local_phys - half_size, half_size, r);
    float clip_mask = smoothstep(-0.5, 0.5, -dist);
    if (clip_mask <= 0.0) {
        gl_FragColor = vec4(0.0);
        return;
    }

    float mask_factor = 1.0;
    if (u_has_mask > 0.5) {
        float surf_a = texture2D(u_mask_tex, v_mask_uv).a;
        mask_factor = smoothstep(u_ignore_alpha, min(u_ignore_alpha + 0.04, 1.0), surf_a);
        if (mask_factor <= 0.0) {
            gl_FragColor = vec4(0.0);
            return;
        }
    }

    vec4 blur_col = texture2D(u_blur_tex, clamp(v_screen_uv * u_blur_uv.xy + u_blur_uv.zw, vec2(0.0), vec2(1.0)));
    float a = clip_mask * mask_factor * u_alpha;
    gl_FragColor = vec4(blur_col.rgb * a, a);
}
"#;

const RAW_TEX_BLIT_VERT: &str = r#"#version 100
attribute vec2 a_unit_pos;
uniform mat3 u_projection;
uniform mat3 u_tex_mat;
uniform vec4 u_quad_phys;
varying vec2 v_uv;

void main() {
    vec2 local_pos = a_unit_pos * u_quad_phys.zw;
    vec2 phys_pos = local_pos + u_quad_phys.xy;
    v_uv = (u_tex_mat * vec3(local_pos, 1.0)).xy;
    gl_Position = vec4(u_projection * vec3(phys_pos, 1.0), 1.0);
}
"#;

const RAW_TEX_BLIT_FRAG: &str = r#"#version 100
precision highp float;
uniform sampler2D u_tex;
varying vec2 v_uv;
void main() {
    gl_FragColor = texture2D(u_tex, v_uv);
}
"#;

const RAW_TEX_BLIT_EXTERNAL_FRAG: &str = r#"#version 100
#extension GL_OES_EGL_image_external : require
precision highp float;
uniform samplerExternalOES u_tex;
varying vec2 v_uv;
void main() {
    gl_FragColor = texture2D(u_tex, v_uv);
}
"#;

/// Uniform abstraction bridging Winit (`GlesRenderer`) and bare-metal TTY (`MultiRenderer`).
pub trait GlesRenderBackend: Renderer + ImportAll + ImportMem {
    fn as_gles_renderer(&mut self) -> &mut GlesRenderer;
    fn gles_context_id(&self) -> ErasedContextId;
    #[expect(
        dead_code,
        reason = "Trait hook for mapping GlesError to backend-specific Renderer::Error"
    )]
    fn map_gles_error(err: GlesError) -> Self::Error;
    fn extract_gles_texture(&self, tex: &Self::TextureId) -> Option<GlesTexture>;
    fn with_gles_frame<T>(
        frame: &mut Self::Frame<'_, '_>,
        f: impl FnOnce(&mut GlesFrame<'_, '_>) -> Result<T, GlesError>,
    ) -> Result<T, Self::Error>;
    fn with_gles_frame_damage<T>(
        frame: &mut Self::Frame<'_, '_>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        f: impl FnOnce(&mut GlesFrame<'_, '_>) -> Result<T, GlesError>,
    ) -> Result<T, Self::Error>;
}

impl GlesRenderBackend for GlesRenderer {
    #[inline]
    fn as_gles_renderer(&mut self) -> &mut GlesRenderer {
        self
    }

    #[inline]
    fn gles_context_id(&self) -> ErasedContextId {
        Renderer::context_id(self).erased()
    }

    #[inline]
    fn map_gles_error(err: GlesError) -> Self::Error {
        err
    }

    #[inline]
    fn extract_gles_texture(&self, tex: &Self::TextureId) -> Option<GlesTexture> {
        Some(tex.clone())
    }

    #[inline]
    fn with_gles_frame<T>(
        frame: &mut Self::Frame<'_, '_>,
        f: impl FnOnce(&mut GlesFrame<'_, '_>) -> Result<T, GlesError>,
    ) -> Result<T, Self::Error> {
        f(frame)
    }

    #[inline]
    fn with_gles_frame_damage<T>(
        frame: &mut Self::Frame<'_, '_>,
        _dst: Rectangle<i32, Physical>,
        _damage: &[Rectangle<i32, Physical>],
        f: impl FnOnce(&mut GlesFrame<'_, '_>) -> Result<T, GlesError>,
    ) -> Result<T, Self::Error> {
        f(frame)
    }
}

impl GlesRenderBackend for TtyRenderer<'_> {
    #[inline]
    fn as_gles_renderer(&mut self) -> &mut GlesRenderer {
        self.as_mut()
    }

    #[inline]
    fn gles_context_id(&self) -> ErasedContextId {
        self.as_ref().context_id().erased()
    }

    #[inline]
    fn map_gles_error(err: GlesError) -> Self::Error {
        MultiError::Render(err)
    }

    #[inline]
    fn extract_gles_texture(&self, tex: &Self::TextureId) -> Option<GlesTexture> {
        let gles_ctx = self.as_ref().context_id();
        tex.get::<TtyGbmBackend>(&gles_ctx)
    }

    #[inline]
    fn with_gles_frame<T>(
        frame: &mut Self::Frame<'_, '_>,
        f: impl FnOnce(&mut GlesFrame<'_, '_>) -> Result<T, GlesError>,
    ) -> Result<T, Self::Error> {
        f(frame.as_mut()).map_err(MultiError::Render)
    }

    #[inline]
    fn with_gles_frame_damage<T>(
        frame: &mut Self::Frame<'_, '_>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        f: impl FnOnce(&mut GlesFrame<'_, '_>) -> Result<T, GlesError>,
    ) -> Result<T, Self::Error> {
        if !damage.is_empty() {
            // Ensure hybrid multi-GPU `MultiFrame::damage` tracks custom GL/PixelShader draws.
            frame.draw_solid(dst, damage, Color32F::TRANSPARENT)?;
        }
        f(frame.as_mut()).map_err(MultiError::Render)
    }
}

/// Raw GLES2 program & uniform locations for offscreen `PyramidFbo` passes and blur composition.
#[derive(Debug, Clone, Copy)]
pub struct RawDownProgram {
    pub program: ffi::types::GLuint,
    pub attrib_pos: ffi::types::GLint,
    pub u_tex: ffi::types::GLint,
    pub u_half_pixel: ffi::types::GLint,
    pub u_offset: ffi::types::GLint,
    pub u_uv_min: ffi::types::GLint,
    pub u_uv_max: ffi::types::GLint,
}

#[derive(Debug, Clone, Copy)]
pub struct RawUpProgram {
    pub program: ffi::types::GLuint,
    pub attrib_pos: ffi::types::GLint,
    pub u_tex: ffi::types::GLint,
    pub u_half_pixel: ffi::types::GLint,
    pub u_offset: ffi::types::GLint,
    pub u_uv_min: ffi::types::GLint,
    pub u_uv_max: ffi::types::GLint,
    pub u_saturation: ffi::types::GLint,
    pub u_noise: ffi::types::GLint,
    pub u_apply_finish: ffi::types::GLint,
}

#[derive(Debug, Clone, Copy)]
pub struct RawCompositeProgram {
    pub program: ffi::types::GLuint,
    pub attrib_unit_pos: ffi::types::GLint,
    pub u_projection: ffi::types::GLint,
    pub u_quad_phys: ffi::types::GLint,
    pub u_clip_origin_phys: ffi::types::GLint,
    pub u_clip_size_phys: ffi::types::GLint,
    pub u_corner_radius_phys: ffi::types::GLint,
    pub u_alpha: ffi::types::GLint,
    pub u_blur_uv: ffi::types::GLint,
    pub u_blur_tex: ffi::types::GLint,
    pub u_mask_tex: ffi::types::GLint,
    pub u_mask_tex_mat: ffi::types::GLint,
    pub u_seam: ffi::types::GLint,
    pub u_has_mask: ffi::types::GLint,
    pub u_ignore_alpha: ffi::types::GLint,
}

#[derive(Debug, Clone, Copy)]
pub struct RawBlitProgram {
    pub program: ffi::types::GLuint,
    pub attrib_unit_pos: ffi::types::GLint,
    pub u_projection: ffi::types::GLint,
    pub u_tex_mat: ffi::types::GLint,
    pub u_quad_phys: ffi::types::GLint,
    pub u_tex: ffi::types::GLint,
}

#[derive(Debug, Clone)]
pub struct KawaseRawPrograms {
    pub down: RawDownProgram,
    pub up: RawUpProgram,
    pub composite: RawCompositeProgram,
    pub blit_2d: RawBlitProgram,
    pub blit_external: Option<RawBlitProgram>,
}

impl KawaseRawPrograms {
    fn compile(gl: &ffi::Gles2) -> Result<Self, GlesError> {
        // SAFETY: `gl` is a valid GLES2 context made current by `GlesRenderer::with_context`.
        unsafe {
            let down_prog = link_raw_program(gl, RAW_QUAD_VERT, RAW_KAWASE_DOWN_FRAG)?;
            let up_prog = link_raw_program(gl, RAW_QUAD_VERT, RAW_KAWASE_UP_FRAG)?;
            let comp_prog = link_raw_program(gl, RAW_BLUR_COMPOSITE_VERT, RAW_BLUR_COMPOSITE_FRAG)?;
            let blit_2d_prog = link_raw_program(gl, RAW_TEX_BLIT_VERT, RAW_TEX_BLIT_FRAG)?;
            let blit_external_prog =
                link_raw_program(gl, RAW_TEX_BLIT_VERT, RAW_TEX_BLIT_EXTERNAL_FRAG).ok();

            let down = RawDownProgram {
                program: down_prog,
                attrib_pos: gl.GetAttribLocation(down_prog, c"a_pos".as_ptr()),
                u_tex: gl.GetUniformLocation(down_prog, c"u_tex".as_ptr()),
                u_half_pixel: gl.GetUniformLocation(down_prog, c"u_half_pixel".as_ptr()),
                u_offset: gl.GetUniformLocation(down_prog, c"u_offset".as_ptr()),
                u_uv_min: gl.GetUniformLocation(down_prog, c"u_uv_min".as_ptr()),
                u_uv_max: gl.GetUniformLocation(down_prog, c"u_uv_max".as_ptr()),
            };

            let up = RawUpProgram {
                program: up_prog,
                attrib_pos: gl.GetAttribLocation(up_prog, c"a_pos".as_ptr()),
                u_tex: gl.GetUniformLocation(up_prog, c"u_tex".as_ptr()),
                u_half_pixel: gl.GetUniformLocation(up_prog, c"u_half_pixel".as_ptr()),
                u_offset: gl.GetUniformLocation(up_prog, c"u_offset".as_ptr()),
                u_uv_min: gl.GetUniformLocation(up_prog, c"u_uv_min".as_ptr()),
                u_uv_max: gl.GetUniformLocation(up_prog, c"u_uv_max".as_ptr()),
                u_saturation: gl.GetUniformLocation(up_prog, c"u_saturation".as_ptr()),
                u_noise: gl.GetUniformLocation(up_prog, c"u_noise".as_ptr()),
                u_apply_finish: gl.GetUniformLocation(up_prog, c"u_apply_finish".as_ptr()),
            };

            let composite = RawCompositeProgram {
                program: comp_prog,
                attrib_unit_pos: gl.GetAttribLocation(comp_prog, c"a_unit_pos".as_ptr()),
                u_projection: gl.GetUniformLocation(comp_prog, c"u_projection".as_ptr()),
                u_quad_phys: gl.GetUniformLocation(comp_prog, c"u_quad_phys".as_ptr()),
                u_clip_origin_phys: gl
                    .GetUniformLocation(comp_prog, c"u_clip_origin_phys".as_ptr()),
                u_clip_size_phys: gl.GetUniformLocation(comp_prog, c"u_clip_size_phys".as_ptr()),
                u_corner_radius_phys: gl
                    .GetUniformLocation(comp_prog, c"u_corner_radius_phys".as_ptr()),
                u_alpha: gl.GetUniformLocation(comp_prog, c"u_alpha".as_ptr()),
                u_blur_uv: gl.GetUniformLocation(comp_prog, c"u_blur_uv".as_ptr()),
                u_blur_tex: gl.GetUniformLocation(comp_prog, c"u_blur_tex".as_ptr()),
                u_mask_tex: gl.GetUniformLocation(comp_prog, c"u_mask_tex".as_ptr()),
                u_mask_tex_mat: gl.GetUniformLocation(comp_prog, c"u_mask_tex_mat".as_ptr()),
                u_seam: gl.GetUniformLocation(comp_prog, c"u_seam".as_ptr()),
                u_has_mask: gl.GetUniformLocation(comp_prog, c"u_has_mask".as_ptr()),
                u_ignore_alpha: gl.GetUniformLocation(comp_prog, c"u_ignore_alpha".as_ptr()),
            };

            let make_blit = |program: ffi::types::GLuint| RawBlitProgram {
                program,
                attrib_unit_pos: gl.GetAttribLocation(program, c"a_unit_pos".as_ptr()),
                u_projection: gl.GetUniformLocation(program, c"u_projection".as_ptr()),
                u_tex_mat: gl.GetUniformLocation(program, c"u_tex_mat".as_ptr()),
                u_quad_phys: gl.GetUniformLocation(program, c"u_quad_phys".as_ptr()),
                u_tex: gl.GetUniformLocation(program, c"u_tex".as_ptr()),
            };

            Ok(Self {
                down,
                up,
                composite,
                blit_2d: make_blit(blit_2d_prog),
                blit_external: blit_external_prog.map(make_blit),
            })
        }
    }

    pub fn destroy(&self, gl: &ffi::Gles2) {
        // SAFETY: Programs belong to the current GLES context.
        unsafe {
            gl.DeleteProgram(self.down.program);
            gl.DeleteProgram(self.up.program);
            gl.DeleteProgram(self.composite.program);
            gl.DeleteProgram(self.blit_2d.program);
            if let Some(ext) = self.blit_external {
                gl.DeleteProgram(ext.program);
            }
        }
    }
}

/// Complete compiled custom shader suite cached per GLES context (`GlesRenderer`).
#[derive(Debug, Clone)]
pub struct CompiledShaders {
    pub clipped_surface: GlesTexProgram,
    pub clipped_solid: GlesPixelProgram,
    pub border: GlesPixelProgram,
    pub shadow: GlesPixelProgram,
    #[expect(
        dead_code,
        reason = "Compiled Smithay GlesTexProgram kept alongside raw FBO pass shaders per M5a contract"
    )]
    pub blur_down: GlesTexProgram,
    #[expect(
        dead_code,
        reason = "Compiled Smithay GlesTexProgram kept alongside raw FBO pass shaders per M5a contract"
    )]
    pub blur_up: GlesTexProgram,
    pub kawase_raw: Arc<KawaseRawPrograms>,
}

impl CompiledShaders {
    pub fn compile(renderer: &mut GlesRenderer) -> Result<Self, GlesError> {
        let mut clip_uniforms = vec![
            UniformName::new("u_geo_size", UniformType::_2f),
            UniformName::new("u_bar_tint", UniformType::_4f),
            UniformName::new("u_left_rail", UniformType::_1f),
            UniformName::new("u_geo_offset", UniformType::_2f),
            UniformName::new("u_corner_radius", UniformType::_1f),
            UniformName::new("u_border_alpha", UniformType::_1f),
            UniformName::new("u_scale", UniformType::_1f),
        ];
        let clipped_surface =
            renderer.compile_custom_texture_shader(CLIPPED_SURFACE_FRAG, &clip_uniforms)?;
        // wp_single_pixel_buffer uses draw_solid and bypasses texture overrides.
        clip_uniforms.push(UniformName::new("u_solid", UniformType::_4f));
        let clipped_solid = renderer.compile_custom_pixel_shader(
            CLIPPED_SURFACE_FRAG.replacen("#version 100", "#define SOLID", 1),
            &clip_uniforms,
        )?;

        let border = renderer.compile_custom_pixel_shader(
            BORDER_FRAG,
            &[
                UniformName::new("u_box_logical", UniformType::_4f),
                UniformName::new("u_border_width", UniformType::_1f),
                UniformName::new("u_outer_radius", UniformType::_1f),
                UniformName::new("u_fill", UniformType::_4f),
                UniformName::new("u_scale", UniformType::_1f),
                UniformName::new("u_grad_dir", UniformType::_2f),
                UniformName::new("u_oklab_start", UniformType::_4f),
                UniformName::new("u_oklab_end", UniformType::_4f),
            ],
        )?;

        let shadow = renderer.compile_custom_pixel_shader(
            SHADOW_FRAG,
            &[
                UniformName::new("u_shadow_box_logical", UniformType::_4f),
                UniformName::new("u_win_box_logical", UniformType::_4f),
                UniformName::new("u_sigma", UniformType::_1f),
                UniformName::new("u_shadow_radius", UniformType::_1f),
                UniformName::new("u_win_radius", UniformType::_1f),
                UniformName::new("u_scale", UniformType::_1f),
                UniformName::new("u_shadow_color", UniformType::_4f),
            ],
        )?;

        let blur_down = renderer.compile_custom_texture_shader(
            BLUR_DOWN_FRAG,
            &[
                UniformName::new("u_half_pixel", UniformType::_2f),
                UniformName::new("u_offset", UniformType::_1f),
            ],
        )?;

        let blur_up = renderer.compile_custom_texture_shader(
            BLUR_UP_FRAG,
            &[
                UniformName::new("u_half_pixel", UniformType::_2f),
                UniformName::new("u_offset", UniformType::_1f),
                UniformName::new("u_saturation", UniformType::_1f),
                UniformName::new("u_noise", UniformType::_1f),
            ],
        )?;

        let kawase_raw = renderer.with_context(KawaseRawPrograms::compile)??;

        Ok(Self {
            clipped_surface,
            clipped_solid,
            border,
            shadow,
            blur_down,
            blur_up,
            kawase_raw: Arc::new(kawase_raw),
        })
    }
}

/// Per-`ErasedContextId` shader cache stored in `CoreState`.
#[derive(Debug, Default)]
pub struct ShaderRegistry {
    contexts: AHashMap<ErasedContextId, CompiledShaders>,
}

impl ShaderRegistry {
    pub fn get_or_compile(
        &mut self,
        renderer: &mut GlesRenderer,
    ) -> Result<&CompiledShaders, GlesError> {
        let ctx_id = Renderer::context_id(renderer).erased();
        if !self.contexts.contains_key(&ctx_id) {
            let compiled = CompiledShaders::compile(renderer)?;
            self.contexts.insert(ctx_id.clone(), compiled);
        }
        self.contexts
            .get(&ctx_id)
            .ok_or(GlesError::ShaderCompileError)
    }

    pub fn destroy_context(&mut self, renderer: &mut GlesRenderer) {
        let ctx_id = Renderer::context_id(renderer).erased();
        if let Some(removed) = self.contexts.remove(&ctx_id) {
            let _ = renderer.with_context(|gl| {
                removed.kawase_raw.destroy(gl);
            });
        }
    }

    pub fn clear_all(&mut self) {
        self.contexts.clear();
    }
}

unsafe fn compile_raw_shader(
    gl: &ffi::Gles2,
    kind: ffi::types::GLenum,
    src: &str,
) -> Result<ffi::types::GLuint, GlesError> {
    let Ok(c_src) = CString::new(src) else {
        return Err(GlesError::ShaderCompileError);
    };
    // SAFETY: `gl` is current and `c_src` is NUL-terminated.
    unsafe {
        let shader = gl.CreateShader(kind);
        if shader == 0 {
            return Err(GlesError::CreateShaderObject);
        }
        let ptr = c_src.as_ptr();
        let len = i32::try_from(src.len()).unwrap_or(i32::MAX);
        gl.ShaderSource(shader, 1, &ptr, &len);
        gl.CompileShader(shader);

        let mut ok = 0_i32;
        gl.GetShaderiv(shader, ffi::COMPILE_STATUS, &mut ok);
        if ok == i32::from(ffi::FALSE) {
            let mut max_len = 0_i32;
            gl.GetShaderiv(shader, ffi::INFO_LOG_LENGTH, &mut max_len);
            if max_len > 1 {
                let cap = usize::try_from(max_len).unwrap_or(0);
                let mut buf = vec![0_u8; cap];
                let mut written = 0_i32;
                gl.GetShaderInfoLog(shader, max_len, &mut written, buf.as_mut_ptr().cast());
                let msg_len = usize::try_from(written.max(0)).unwrap_or(0).min(buf.len());
                if let Some(slice) = buf.get(..msg_len) {
                    tracing::error!(log = %String::from_utf8_lossy(slice), "Raw GLES shader compile error");
                }
            }
            gl.DeleteShader(shader);
            return Err(GlesError::ShaderCompileError);
        }
        Ok(shader)
    }
}

unsafe fn link_raw_program(
    gl: &ffi::Gles2,
    vert_src: &str,
    frag_src: &str,
) -> Result<ffi::types::GLuint, GlesError> {
    // SAFETY: `gl` is current and shader handles are deleted after linking.
    unsafe {
        let vert = compile_raw_shader(gl, ffi::VERTEX_SHADER, vert_src)?;
        let frag = match compile_raw_shader(gl, ffi::FRAGMENT_SHADER, frag_src) {
            Ok(f) => f,
            Err(err) => {
                gl.DeleteShader(vert);
                return Err(err);
            }
        };
        let prog = gl.CreateProgram();
        if prog == 0 {
            gl.DeleteShader(vert);
            gl.DeleteShader(frag);
            return Err(GlesError::ProgramLinkError);
        }
        gl.AttachShader(prog, vert);
        gl.AttachShader(prog, frag);
        gl.LinkProgram(prog);
        gl.DetachShader(prog, vert);
        gl.DetachShader(prog, frag);
        gl.DeleteShader(vert);
        gl.DeleteShader(frag);

        let mut ok = 0_i32;
        gl.GetProgramiv(prog, ffi::LINK_STATUS, &mut ok);
        if ok == i32::from(ffi::FALSE) {
            gl.DeleteProgram(prog);
            return Err(GlesError::ProgramLinkError);
        }
        Ok(prog)
    }
}

#[cfg(test)]
mod tests {
    use super::{BLUR_DOWN_FRAG, BLUR_UP_FRAG, BORDER_FRAG, CLIPPED_SURFACE_FRAG, SHADOW_FRAG};

    #[test]
    fn glsl_es_100_contracts_match_smithay_loader_rules() {
        // `GlesTexProgram`: MUST contain `#version 100` and exact `//_DEFINES_`.
        for tex_src in [CLIPPED_SURFACE_FRAG, BLUR_DOWN_FRAG, BLUR_UP_FRAG] {
            assert!(tex_src.starts_with("#version 100\n"));
            assert!(tex_src.lines().any(|l| l == "//_DEFINES_"));
            assert!(tex_src.contains("defined(EXTERNAL)"));
            assert!(tex_src.contains("defined(NO_ALPHA)"));
            assert!(tex_src.contains("defined(DEBUG_FLAGS)"));
        }

        // `GlesPixelProgram`: MUST NOT contain `#version`.
        for px_src in [BORDER_FRAG, SHADOW_FRAG] {
            assert!(!px_src.contains("#version"));
            assert!(px_src.contains("uniform vec2 size;"));
            assert!(px_src.contains("defined(DEBUG_FLAGS)"));
        }

        // UB guard in `border.frag`: pow base strictly clamped >= 1e-5.
        assert!(BORDER_FRAG.contains("pow(max(lin_clamped, vec3(1e-5))"));
    }
}
