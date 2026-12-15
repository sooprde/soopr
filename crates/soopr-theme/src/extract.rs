use std::{
    fs::{self, File},
    io::{BufReader, Read},
    path::Path,
};

use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images::Image};
use okolors::{KmeansOptions, Okolors, PaletteSize};
use palette::{FromColor, Oklab, Oklch, Srgb};

use crate::{
    ThemeError, ThemePolarity,
    contrast::{
        BarPolarity, PolarityPolicy, RgbColor, cie_relative_luminance, cie_relative_luminance_lin,
        detect_polarity_from_rgb_bytes, lin_to_srgb,
    },
    palette::SemanticPalette,
    template::atomic_write_file,
};

/// Cache schema tag mixed into `blake3` keys so schema upgrades automatically invalidate stale caches.
pub const PALETTE_CACHE_SCHEMA_V1: &[u8] = b"soopr-palette-schema-v3";

/// Target thumbnail dimension (`128x128` RGB8 = `48 KiB`) before single-threaded Oklab quantization.
pub const THUMB_DIM: u32 = 128;

/// Top wallpaper strip height fraction (`~5.5%` -> 7 rows on `128x128`, matching the top bar region).
pub const TOP_STRIP_RATIO: f32 = 0.055;

/// Percentile (`P90`) of linear CIE luminance `Y` sampled across the top strip behind Waybar.
pub const TOP_STRIP_PERCENTILE: f32 = 0.90;

/// Minimum adaptive dark top-bar background opacity (`0.07` over dark night skies).
pub const BAR_BG_ALPHA_MIN: f32 = 0.07;

/// Maximum adaptive dark top-bar background opacity (`0.84` over bright clouds / snow).
pub const BAR_BG_ALPHA_MAX: f32 = 0.84;

/// Minimum adaptive light top-bar background opacity (`0.10` over bright white skies).
pub const BAR_BG_ALPHA_LIGHT_MIN: f32 = 0.10;

/// Maximum adaptive light top-bar background opacity (`0.90` over pitch-black wallpapers).
pub const BAR_BG_ALPHA_LIGHT_MAX: f32 = 0.90;

/// Hard ceiling on decoded wallpaper dimensions.
///
/// `image::open` decodes with `image::Limits::default()`, whose `max_image_width` /
/// `max_image_height` are `None`, so a `672944 B` palette PNG (`65535x65535`) expands to a
/// `12.00 GB` `RgbImage` (measured `19146x` amplification) before `into_rgb8()` allocates a
/// second full-size buffer on top. `8192` covers every realistic wallpaper while capping a
/// worst-case `RGB8` frame at `192 MiB`.
pub const WALLPAPER_MAX_IMAGE_DIM: u32 = 8192;

/// Hard ceiling on decoder allocations for a single wallpaper decode (`512 MiB`).
pub const WALLPAPER_MAX_IMAGE_ALLOC: u64 = 512 * 1024 * 1024;

/// Dominant Oklch cluster paired with its normalized pixel frequency `freq in (0.0, 1.0]`.
#[derive(Debug, Clone, Copy)]
pub struct WeightedOklchCluster {
    pub color: Oklch<f32>,
    pub frequency: f32,
}

/// Decodes `wallpaper_path` to `image::RgbImage` under [`WALLPAPER_MAX_IMAGE_DIM`] /
/// [`WALLPAPER_MAX_IMAGE_ALLOC`], rejecting oversized wallpapers instead of exhausting memory.
fn decode_wallpaper_rgb(wallpaper_path: &Path) -> Result<image::RgbImage, ThemeError> {
    let decode_err = |err: image::ImageError| {
        ThemeError::ImageDecode(format!("{}: {err}", wallpaper_path.display()))
    };

    let mut reader = image::ImageReader::open(wallpaper_path)
        .map_err(|e| ThemeError::Io(format!("{}: {e}", wallpaper_path.display())))?;
    reader = reader
        .with_guessed_format()
        .map_err(|e| ThemeError::Io(format!("{}: {e}", wallpaper_path.display())))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(WALLPAPER_MAX_IMAGE_DIM);
    limits.max_image_height = Some(WALLPAPER_MAX_IMAGE_DIM);
    limits.max_alloc = Some(WALLPAPER_MAX_IMAGE_ALLOC);
    reader.limits(limits);
    let decoded = reader.decode().map_err(decode_err)?;

    Ok(decoded.into_rgb8())
}

/// Streams a wallpaper file through a `64 KiB` `BufReader` into `blake3` mixed with `policy` and `SCHEMA_V1`.
pub fn compute_cache_key_streaming(
    wallpaper_path: &Path,
    policy: PolarityPolicy,
) -> Result<String, ThemeError> {
    let file = File::open(wallpaper_path)
        .map_err(|e| ThemeError::Io(format!("{}: {e}", wallpaper_path.display())))?;
    let mut reader = BufReader::with_capacity(65_536, file);
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0_u8; 65_536];

    loop {
        let read_len = reader
            .read(&mut buf)
            .map_err(|e| ThemeError::Io(format!("{}: {e}", wallpaper_path.display())))?;
        if read_len == 0 {
            break;
        }
        if let Some(slice) = buf.get(..read_len) {
            hasher.update(slice);
        }
    }

    hasher.update(b"|policy=");
    hasher.update(policy.as_str().as_bytes());
    hasher.update(b"|schema=");
    hasher.update(PALETTE_CACHE_SCHEMA_V1);

    Ok(hasher.finalize().to_hex().to_string())
}

/// Downscales an arbitrary RGB8 image to `128x128` using SIMD `Lanczos3` (`fast_image_resize` 6.x)
/// and immediately drops the full-resolution buffer (`03_THEME_SPEC.md` §2.2 Stage 2).
pub fn downscale_to_128_lanczos3(full_img: image::RgbImage) -> Result<image::RgbImage, ThemeError> {
    let width = full_img.width();
    let height = full_img.height();
    if width == 0 || height == 0 {
        return Err(ThemeError::ImageDecode(String::from(
            "wallpaper has zero width or height",
        )));
    }

    if width == THUMB_DIM && height == THUMB_DIM {
        return Ok(full_img);
    }

    let mut raw_pixels = full_img.into_raw();
    let mut dst_image = Image::new(THUMB_DIM, THUMB_DIM, PixelType::U8x3);
    {
        let src_image = Image::from_slice_u8(width, height, &mut raw_pixels, PixelType::U8x3)
            .map_err(|e| ThemeError::Resize(e.to_string()))?;
        let mut resizer = Resizer::new();
        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
        resizer
            .resize(&src_image, &mut dst_image, &options)
            .map_err(|e| ThemeError::Resize(e.to_string()))?;
    }
    // Explicitly release full-resolution 4K/8K RGB buffer immediately after Lanczos3 downscale.
    drop(raw_pixels);

    image::RgbImage::from_raw(THUMB_DIM, THUMB_DIM, dst_image.into_vec()).ok_or_else(|| {
        ThemeError::Resize(String::from("failed to construct 128x128 RgbImage buffer"))
    })
}

/// Single-threaded Oklab Wu + k-means quantization via `okolors` `0.9.0` (no `rayon` threadpool).
pub fn extract_dominant_oklch(thumb_128: &image::RgbImage) -> Result<Vec<Oklch<f32>>, ThemeError> {
    let srgb_palette: Vec<Srgb<f32>> = Okolors::try_from(thumb_128)
        .map_err(|e| ThemeError::Quantization(e.to_string()))?
        .palette_size(PaletteSize::from_u8_clamped(16))
        .lightness_weight(0.45)
        .kmeans_options(KmeansOptions::new().sampling_factor(1.0))
        .sort_by_frequency(true)
        .srgb_palette();

    Ok(srgb_palette
        .into_iter()
        .map(|c| Oklch::from_color(Oklab::from_color(c.into_linear())))
        .collect())
}

/// Quantizes `thumb_128` in Oklab and measures each cluster's normalized pixel share for
/// `C_i * freq_i^0.35` accent scoring.
pub fn extract_weighted_clusters(
    thumb_128: &image::RgbImage,
) -> Result<Vec<WeightedOklchCluster>, ThemeError> {
    let dominant = extract_dominant_oklch(thumb_128)?;
    if dominant.is_empty() {
        return Ok(Vec::new());
    }

    let centroids_lab: Vec<Oklab<f32>> = dominant.iter().copied().map(Oklab::from_color).collect();
    let mut counts = vec![0_u32; centroids_lab.len()];
    let mut total_samples = 0_u32;

    // Sample every 2nd pixel across the 16,384 thumbnail pixels (8,192 Oklab assignments < 0.08 ms).
    let (pixels, _) = thumb_128.as_raw().as_chunks::<3>();
    for (idx, &[r, g, b]) in pixels.iter().enumerate() {
        if idx % 2 != 0 {
            continue;
        }
        let px_lab = Oklab::from_color(Srgb::<u8>::new(r, g, b).into_format::<f32>().into_linear());
        let mut best_idx = 0_usize;
        let mut best_dist = f32::MAX;
        for (c_idx, centroid) in centroids_lab.iter().enumerate() {
            let dl = px_lab.l - centroid.l;
            let da = px_lab.a - centroid.a;
            let db = px_lab.b - centroid.b;
            let dist_sq = dl * dl + da * da + db * db;
            if dist_sq < best_dist {
                best_dist = dist_sq;
                best_idx = c_idx;
            }
        }
        if let Some(slot) = counts.get_mut(best_idx) {
            *slot += 1;
            total_samples += 1;
        }
    }

    let denom = (total_samples.max(1)) as f32;
    let clusters = dominant
        .into_iter()
        .enumerate()
        .map(|(idx, color)| {
            let raw_count = counts.get(idx).copied().unwrap_or(0);
            let frequency = if raw_count > 0 {
                (raw_count as f32) / denom
            } else {
                0.5 / denom
            };
            WeightedOklchCluster { color, frequency }
        })
        .collect();

    Ok(clusters)
}

/// Bidirectional nonlinear sRGB Porter-Duff `SrcOver` top-bar alpha solver:
///
/// - **Dark polarity** (`@bar_fg = #f5f6fa`):
///   `c_wp = lin_to_srgb(y_top)`, `c_bar = lin_to_srgb(wcag_y(bar_bg))`, `c_max = lin_to_srgb(0.145)`
///   `alpha = clamp((c_wp - c_max) / (c_wp - c_bar), 0.07, 0.84)` (`0.07` if `c_wp <= c_bar`).
/// - **Light polarity** (`bar_bg = #f7f8fc` / `#eff1f5`, `@bar_fg = #4c4f69`):
///   `c_wp = lin_to_srgb(y_top)`, `c_bar = lin_to_srgb(wcag_y(bar_bg))`, `c_min = lin_to_srgb(0.630)`
///   `alpha = clamp((c_min - c_wp) / (c_bar - c_wp), 0.10, 0.90)` (`0.10` if `c_wp >= c_bar`).
#[must_use]
pub fn compute_bar_bg_alpha(
    top_luminance_y: f32,
    bar_polarity: ThemePolarity,
    bar_bg: RgbColor,
) -> f32 {
    match bar_polarity {
        ThemePolarity::Dark => {
            if !top_luminance_y.is_finite() {
                return BAR_BG_ALPHA_MIN;
            }
            let c_wp = lin_to_srgb(top_luminance_y);
            let c_bar = lin_to_srgb(cie_relative_luminance(bar_bg));
            if c_wp <= c_bar {
                return BAR_BG_ALPHA_MIN;
            }
            let c_max = lin_to_srgb(0.145);
            let raw = (c_wp - c_max) / (c_wp - c_bar);
            raw.clamp(BAR_BG_ALPHA_MIN, BAR_BG_ALPHA_MAX)
        }
        ThemePolarity::Light => {
            if !top_luminance_y.is_finite() {
                return BAR_BG_ALPHA_LIGHT_MIN;
            }
            let c_wp = lin_to_srgb(top_luminance_y);
            let c_bar = lin_to_srgb(cie_relative_luminance(bar_bg));
            if c_wp >= c_bar {
                return BAR_BG_ALPHA_LIGHT_MIN;
            }
            let c_min = lin_to_srgb(0.630);
            let raw = (c_min - c_wp) / (c_bar - c_wp);
            raw.clamp(BAR_BG_ALPHA_LIGHT_MIN, BAR_BG_ALPHA_LIGHT_MAX)
        }
    }
}

/// Samples the top ~5.5% strip of a downscaled RGB8 thumbnail (7 rows on `128x128` = `896` pixels)
/// and returns the 90th percentile of CIE linear relative luminance `Y_top`.
#[must_use]
pub fn sample_top_strip_luminance(thumb_128: &image::RgbImage) -> f32 {
    let width = thumb_128.width() as usize;
    let height = thumb_128.height() as usize;
    if width == 0 || height == 0 {
        return 0.0;
    }

    let strip_rows = (((height as f32) * TOP_STRIP_RATIO).round() as usize).clamp(1, height);
    let pixel_budget = strip_rows.saturating_mul(width);
    let (pixels, _) = thumb_128.as_raw().as_chunks::<3>();

    let mut luminances = Vec::with_capacity(pixel_budget.min(pixels.len()));
    for &[r, g, b] in pixels.iter().take(pixel_budget) {
        let lin = Srgb::<u8>::new(r, g, b).into_format::<f32>().into_linear();
        luminances.push(cie_relative_luminance_lin(lin));
    }

    if luminances.is_empty() {
        return 0.0;
    }

    luminances.sort_by(f32::total_cmp);
    let last_idx = luminances.len().saturating_sub(1);
    let rank = ((last_idx as f32) * TOP_STRIP_PERCENTILE).round() as usize;
    luminances.get(rank).copied().unwrap_or(0.0)
}

/// Samples `(top_luminance_y, bar_bg_alpha)` from a wallpaper file for an explicit `(bar_polarity, bar_bg)`.
pub fn sample_wallpaper_bar_alpha_for(
    wallpaper_path: &Path,
    bar_polarity: ThemePolarity,
    bar_bg: RgbColor,
) -> Result<(f32, f32), ThemeError> {
    let decoded = decode_wallpaper_rgb(wallpaper_path)?;
    let thumb_128 = downscale_to_128_lanczos3(decoded)?;
    let top_y = sample_top_strip_luminance(&thumb_128);
    Ok((top_y, compute_bar_bg_alpha(top_y, bar_polarity, bar_bg)))
}

/// Samples `(top_luminance_y, bar_bg_alpha)` from a wallpaper file using canonical dark scrim `#11111b`.
pub fn sample_wallpaper_bar_alpha(wallpaper_path: &Path) -> Result<(f32, f32), ThemeError> {
    sample_wallpaper_bar_alpha_for(
        wallpaper_path,
        ThemePolarity::Dark,
        SemanticPalette::CANONICAL_DARK_BAR_SCRIM,
    )
}

/// Runs the full in-memory perceptual extraction pipeline on a decoded [`image::RgbImage`].
pub fn extract_palette_from_rgb_image(
    full_img: image::RgbImage,
    theme_name: &str,
    policy: PolarityPolicy,
) -> Result<SemanticPalette, ThemeError> {
    extract_palette_from_rgb_image_with_bar_polarity(
        full_img,
        theme_name,
        policy,
        BarPolarity::Theme,
    )
}

/// Runs the in-memory perceptual extraction pipeline honoring an explicit [`BarPolarity`] override.
pub fn extract_palette_from_rgb_image_with_bar_polarity(
    full_img: image::RgbImage,
    theme_name: &str,
    policy: PolarityPolicy,
    bar_polarity: BarPolarity,
) -> Result<SemanticPalette, ThemeError> {
    let thumb_128 = downscale_to_128_lanczos3(full_img)?;
    let (polarity, mean_y) = detect_polarity_from_rgb_bytes(thumb_128.as_raw(), policy);
    let top_y = sample_top_strip_luminance(&thumb_128);
    let clusters = extract_weighted_clusters(&thumb_128)?;
    let mut palette =
        SemanticPalette::derive_from_clusters(theme_name, &clusters, polarity, mean_y);
    palette.set_bar_polarity(bar_polarity, Some(top_y));
    Ok(palette)
}

/// Decodes `wallpaper_path` and runs fresh SIMD `Lanczos3` + Oklab quantization bypassing disk cache.
pub fn extract_palette_uncached(
    wallpaper_path: &Path,
    policy: PolarityPolicy,
) -> Result<SemanticPalette, ThemeError> {
    let decoded = decode_wallpaper_rgb(wallpaper_path)?;
    let mut palette = extract_palette_from_rgb_image(decoded, "wallpaper", policy)?;
    palette.wallpapers = vec![wallpaper_path.to_string_lossy().into_owned()];
    Ok(palette)
}

/// Extracts a [`SemanticPalette`] from `wallpaper_path` backed by an atomic `blake3` JSON cache in
/// `cache_dir` (defaults to `~/.cache/soopr/palettes/`).
///
/// Returns `(palette, cache_hit)`.
pub fn extract_palette_cached(
    wallpaper_path: &Path,
    policy: PolarityPolicy,
    cache_dir: &Path,
) -> Result<(SemanticPalette, bool), ThemeError> {
    let hash_hex = compute_cache_key_streaming(wallpaper_path, policy)?;
    let cache_file = cache_dir.join(format!("{hash_hex}.json"));

    if cache_file.is_file()
        && let Ok(cached_bytes) = fs::read(&cache_file)
        && let Ok(mut cached_palette) = serde_json::from_slice::<SemanticPalette>(&cached_bytes)
    {
        cached_palette.enforce_contrast_gates();
        return Ok((cached_palette, true));
    }

    let decoded = decode_wallpaper_rgb(wallpaper_path)?;

    let mut palette = extract_palette_from_rgb_image(decoded, "wallpaper", policy)?;
    palette.wallpapers = vec![wallpaper_path.to_string_lossy().into_owned()];

    if let Ok(serialized) = serde_json::to_vec_pretty(&palette)
        && let Err(err) = atomic_write_file(&cache_file, &serialized)
    {
        tracing::warn!(
            path = %cache_file.display(),
            error = %err,
            "failed to persist palette cache entry (continuing with in-memory palette)"
        );
    }

    Ok((palette, false))
}
