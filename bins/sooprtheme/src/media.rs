//! One admission path for the chooser, extraction, session restore and playback.
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader,
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
};
use soopr_theme::{ThemeError, atomic_write_file, is_supported_wallpaper_file};
use std::{
    fs::File,
    io::{BufReader, Cursor, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub type Result<T> = std::result::Result<T, ThemeError>;
pub fn error(e: impl std::fmt::Display) -> ThemeError {
    ThemeError::ImageDecode(e.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Motion {
    Animation(ImageFormat),
    Video(&'static str, Option<(u64, std::time::Duration)>),
}

pub struct Media {
    pub poster: PathBuf,
    pub sample: image::RgbImage,
    pub motion: Option<Motion>,
    pub size: (u32, u32),
}

fn limits() -> image::Limits {
    let mut l = image::Limits::default();
    l.max_image_width = Some(8192);
    l.max_image_height = Some(8192);
    l.max_alloc = Some(256 << 20);
    l
}

fn open(path: &Path) -> Result<BufReader<File>> {
    Ok(BufReader::new(File::open(path).map_err(error)?))
}

pub fn animation(path: &Path, format: ImageFormat) -> Result<Option<image::Frames<'static>>> {
    match format {
        ImageFormat::Gif => {
            let mut d = GifDecoder::new(open(path)?).map_err(error)?;
            d.set_limits(limits()).map_err(error)?;
            check_size(d.dimensions(), true)?;
            Ok(Some(d.into_frames()))
        }
        ImageFormat::Png => {
            let d = PngDecoder::with_limits(open(path)?, limits()).map_err(error)?;
            check_size(d.dimensions(), false)?;
            if d.is_apng().map_err(error)? {
                check_size(d.dimensions(), true)?;
                Ok(Some(d.apng().map_err(error)?.into_frames()))
            } else {
                Ok(None)
            }
        }
        ImageFormat::WebP => {
            let mut d = WebPDecoder::new(open(path)?).map_err(error)?;
            d.set_limits(limits()).map_err(error)?;
            check_size(d.dimensions(), d.has_animation())?;
            Ok(d.has_animation().then(|| d.into_frames()))
        }
        _ => Ok(None),
    }
}

fn check_size((w, h): (u32, u32), moving: bool) -> Result<()> {
    if w.min(h) == 0 || w.max(h) > 8192 || (moving && w * h > 4096 * 2160) {
        return Err(error(
            "Unsupported dimensions (8192 per side, up to 4K for motion)",
        ));
    }
    Ok(())
}

fn movie_input(cmd: &mut Command, path: &Path, format: &str) {
    // Explicit local demuxers only. Never autodetect playlists, concat scripts,
    // document formats or network protocols, even for a renamed file.
    cmd.args(["-protocol_whitelist", "file", "-f", format, "-i"])
        .arg(path);
}

fn bounded(program: &str) -> Command {
    let mut cmd = Command::new("timeout");
    cmd.args(["--foreground", "-k", "1", "8", program, "-v", "error"])
        .stdin(Stdio::null());
    cmd
}

pub enum VideoOutput {
    Playback { hardware: bool },
    Poster,
    Samples,
}

pub fn video_command(path: &Path, format: &str, size: (u32, u32), output: VideoOutput) -> Command {
    let mut cmd = if matches!(output, VideoOutput::Playback { .. }) {
        Command::new("ffmpeg")
    } else {
        bounded("ffmpeg")
    };
    cmd.args(["-nostdin", "-xerror", "-threads", "4", "-an", "-sn", "-dn"]);
    if let VideoOutput::Playback { hardware } = output {
        cmd.args(["-loglevel", "quiet", "-stream_loop", "-1"]);
        if hardware {
            cmd.args(["-hwaccel", "auto"]);
        }
    }
    movie_input(&mut cmd, path, format);
    cmd.args([
        "-map",
        "0:V:0",
        "-an",
        "-sn",
        "-dn",
        "-filter_threads",
        "2",
        "-vf",
    ])
    .arg(match output {
        // Keep short clips with a brief fade-in. Then sample by media
        // time, even on high-rate sources. Limit both duration and count.
        VideoOutput::Samples => format!(
            "trim=duration=3,select='lt(n,4)+gte(t-prev_selected_t,0.25)',scale={}:{}",
            size.0, size.1
        ),
        _ => format!("scale={}:{}", size.0, size.1),
    })
    .args([
        "-threads",
        "1",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "bgra",
    ]);
    match output {
        VideoOutput::Playback { .. } => {
            // Preserve demuxer precision for VFR and long-running loops.
            cmd.args([
                "-enc_time_base",
                "demux",
                "-stats_mux_pre",
                "pipe:2",
                "-stats_mux_pre_fmt",
                "{pts} {tb}",
            ]);
        }
        VideoOutput::Poster => {
            cmd.args(["-frames:v", "1"]);
        }
        VideoOutput::Samples => {
            cmd.args(["-frames:v", "14"]);
        }
    }
    cmd.args(["-f", "rawvideo", "pipe:1"]).stdin(Stdio::null());
    cmd
}

fn movie(path: &Path, ext: &str) -> Result<(DynamicImage, Option<Motion>)> {
    let mut magic = [0; 12];
    open(path)?.read_exact(&mut magic).map_err(error)?;
    let format = match ext {
        "mkv" | "webm" if magic.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) => "matroska",
        "mov" | "mp4" | "avif"
            if matches!(magic.get(4..8), Some(b"ftyp" | b"moov" | b"wide" | b"mdat")) =>
        {
            "mov"
        }
        _ => return Err(error("Invalid video container")),
    };
    let mut cmd = bounded("ffprobe");
    cmd.args([
        "-select_streams", "V:0", "-read_intervals", "%+#2", "-count_packets",
        "-show_entries",
        "stream=width,height,codec_name,nb_frames,nb_read_packets,avg_frame_rate,r_frame_rate,sample_aspect_ratio:stream_side_data=rotation:format_tags=major_brand",
        "-of", "json",
    ]);
    movie_input(&mut cmd, path, format);
    let out = cmd.output().map_err(error)?;
    if !out.status.success() {
        return Err(error("Invalid or unreadable media"));
    }
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(error)?;
    let stream = info
        .pointer("/streams/0")
        .ok_or_else(|| error("No video track"))?;
    let number = |key: &str| {
        stream
            .get(key)
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| error("Invalid video size"))
    };
    let (mut w, mut h) = (number("width")?, number("height")?);
    let avif = info
        .pointer("/format/tags/major_brand")
        .and_then(|v| v.as_str())
        == Some("avif");
    let codec = stream
        .get("codec_name")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if avif != (ext == "avif")
        || (avif && codec != "av1")
        || !matches!(
            codec,
            "h264" | "hevc" | "vp8" | "vp9" | "av1" | "mpeg4" | "prores" | "mjpeg"
        )
    {
        return Err(error("Unsupported wallpaper codec or container"));
    }
    check_size((w, h), !avif)?;
    if let Some((a, b)) = stream
        .get("sample_aspect_ratio")
        .and_then(|v| v.as_str())
        .and_then(|v| v.split_once(':'))
        && let (Ok(x), Ok(y)) = (a.parse::<u32>(), b.parse::<u32>())
        && x > 0
        && y > 0
    {
        w = (f64::from(w) * f64::from(x) / f64::from(y)).round() as u32;
    }
    if stream
        .pointer("/side_data_list/0/rotation")
        .and_then(|v| v.as_i64())
        .is_some_and(|r| r % 180 != 0)
    {
        std::mem::swap(&mut w, &mut h);
    }
    check_size((w, h), !avif)?;
    let output = video_command(path, format, (w, h), VideoOutput::Poster)
        .output()
        .map_err(error)?;
    if !output.status.success() || output.stdout.len() != (w * h * 4) as usize {
        return Err(error("Cannot decode first frame"));
    }
    let mut bytes = output.stdout;
    for p in bytes.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    let img = image::RgbaImage::from_raw(w, h, bytes).ok_or_else(|| error("Incomplete frame"))?;
    let count = |name: &str| stream.get(name)?.as_str()?.parse::<u64>().ok();
    let frames = count("nb_frames");
    let moving = !avif && frames.or_else(|| count("nb_read_packets")) != Some(1);
    // Equal nominal rates do not prove CFR (notably in Matroska).
    // Only correct audio padding at a known constant-rate loop boundary.
    let interval = stream
        .get("avg_frame_rate")
        .filter(|rate| Some(*rate) == stream.get("r_frame_rate"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.split_once('/'))
        .and_then(|(a, b)| {
            Some(f64::from(b.parse::<u32>().ok()?) / f64::from(a.parse::<u32>().ok()?))
        })
        .filter(|v| (1. / 240.0..=60.).contains(v))
        .map(std::time::Duration::from_secs_f64);
    Ok((
        DynamicImage::ImageRgba8(img),
        moving.then_some(Motion::Video(format, frames.zip(interval))),
    ))
}

pub fn decode(path: &Path) -> Result<(DynamicImage, Option<Motion>)> {
    if !is_supported_wallpaper_file(path) || path.to_string_lossy().contains(['\n', '\r']) {
        return Err(error("Choose a supported local image or video"));
    }
    let ext = path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let len = path.metadata().map_err(error)?.len();
    let video = matches!(ext.as_str(), "mp4" | "mov" | "mkv" | "webm");
    if len == 0 || len > if video { 4_u64 << 30 } else { 64 << 20 } {
        return Err(error("Empty or oversized wallpaper"));
    }
    if video || ext == "avif" {
        return movie(path, &ext);
    }
    let mut reader = ImageReader::new(open(path)?)
        .with_guessed_format()
        .map_err(error)?;
    reader.limits(limits());
    let format = reader.format().ok_or_else(|| error("Unrecognized image"))?;
    if !matches!(
        (format, ext.as_str()),
        (ImageFormat::Png, "apng" | "png")
            | (ImageFormat::Jpeg, "jpg" | "jpeg")
            | (ImageFormat::Gif, "gif")
            | (ImageFormat::WebP, "webp")
            | (ImageFormat::Bmp, "bmp")
            | (ImageFormat::Tiff, "tiff" | "tif")
    ) {
        return Err(error("File type does not match extension"));
    }
    if let Some(mut frames) = animation(path, format)? {
        let first = frames
            .next()
            .ok_or_else(|| error("Empty animation"))?
            .map_err(error)?
            .into_buffer();
        check_size(first.dimensions(), true)?;
        let moving = frames.next().transpose().map_err(error)?.is_some();
        return Ok((
            DynamicImage::ImageRgba8(first),
            moving.then_some(Motion::Animation(format)),
        ));
    }
    let img = reader.decode().map_err(error)?;
    check_size((img.width(), img.height()), false)?;
    Ok((img, None))
}

// Restore and cycle only need admission. The selected file is sampled once
// when the daemon prepares the actual theme transaction.
pub fn valid(path: &Path) -> bool {
    decode(path).is_ok()
}

pub fn thumbnail(path: &Path) -> Result<()> {
    let (img, _) = decode(&path.canonicalize().map_err(error)?)?;
    let mut buf = Cursor::new(Vec::new());
    img.thumbnail(864, 488)
        .write_to(&mut buf, ImageFormat::Png)
        .map_err(error)?;
    std::io::Write::write_all(&mut std::io::stdout(), buf.get_ref()).map_err(error)
}

// Keep original pixels in separate strips, so the existing hue bins and
// Oklab extractor see their frequencies (and all frames' top edges) without
// blending unrelated colors into grey. Fall back to the poster on failure.
fn representative(path: &Path, motion: Motion, first: image::RgbImage) -> image::RgbImage {
    let mut samples = Vec::new();
    match motion {
        Motion::Video(format, _) => {
            if let Ok(out) = video_command(path, format, (64, 64), VideoOutput::Samples).output() {
                for frame in out.stdout.as_chunks::<{ 64 * 64 * 4 }>().0 {
                    let rgb = frame
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .flat_map(|&[b, g, r, _]| [r, g, b])
                        .collect();
                    if let Some(sample) = image::RgbImage::from_raw(64, 64, rgb) {
                        samples.push(sample);
                    }
                }
            }
        }
        Motion::Animation(fmt) => {
            if let Ok(Some(frames)) = animation(path, fmt) {
                let mut elapsed = 0.;
                let mut next = 0.;
                for (i, frame) in frames.take(64).enumerate() {
                    let Ok(frame) = frame else { break };
                    let (n, d) = frame.delay().numer_denom_ms();
                    if i < 4 || elapsed >= next {
                        let img = DynamicImage::ImageRgba8(frame.into_buffer());
                        if let Some(sample) = soopr_theme::palette::sample_thumbnail(&img) {
                            samples.push(sample);
                        }
                        next = elapsed + 100.;
                    }
                    elapsed += (f64::from(n) / f64::from(d)).max(10.);
                    if elapsed >= 3000. || samples.len() >= 14 {
                        break;
                    }
                }
            }
        }
    }
    // Reject near-black/white leaders and heavily faded frames relative
    // to the strongest frame. Keep naturally dark and monochrome scenes.
    let score = |img: &image::RgbImage| {
        let sum: u64 = img
            .pixels()
            .map(|&image::Rgb([r, g, b])| {
                let hi = r.max(g).max(b);
                let lo = r.min(g).min(b);
                u64::from(hi.min(255 - lo))
            })
            .sum();
        sum / u64::from(img.width() * img.height())
    };
    let threshold = samples.iter().map(score).max().unwrap_or_default() / 3;
    samples.retain(|img| score(img) >= threshold.max(8));
    let Some(height) = samples.first().map(image::RgbImage::height) else {
        return first;
    };
    let width = samples.iter().map(image::RgbImage::width).sum();
    let mut strip = image::RgbImage::new(width, height);
    let mut x = 0;
    for sample in samples {
        image::imageops::replace(&mut strip, &sample, x, 0);
        x += i64::from(sample.width());
    }
    strip
}

impl Media {
    pub fn extract(
        &self,
        policy: soopr_theme::PolarityPolicy,
        cache: &Path,
        no_cache: bool,
    ) -> Result<(soopr_theme::SemanticPalette, bool)> {
        if self.motion.is_some() {
            Ok((
                soopr_theme::extract_palette_from_rgb_image(
                    self.sample.clone(),
                    "wallpaper",
                    policy,
                )?,
                false,
            ))
        } else if no_cache {
            Ok((
                soopr_theme::extract_palette_uncached(&self.poster, policy)?,
                false,
            ))
        } else {
            soopr_theme::extract_palette_cached(&self.poster, policy, cache)
        }
    }
}

pub fn prepare(path: &Path, cache: &Path) -> Result<Media> {
    let (img, motion) = decode(path)?;
    let size = (img.width(), img.height());
    let sample =
        soopr_theme::palette::sample_thumbnail(&img).ok_or_else(|| error("Empty frame"))?;
    let sample = match motion {
        Some(kind) => representative(path, kind, sample),
        None => sample,
    };
    let original = motion.is_none()
        && path.extension().and_then(|v| v.to_str()).is_some_and(|v| {
            matches!(
                v.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "webp"
            )
        });
    let poster = if original {
        path.to_owned()
    } else {
        let mut bytes = Cursor::new(Vec::new());
        let poster = if motion.is_some() {
            img.thumbnail(640, 640)
        } else {
            img
        };
        poster
            .write_to(&mut bytes, ImageFormat::Png)
            .map_err(error)?;
        let file = cache.join(format!("{}.png", blake3::hash(bytes.get_ref())));
        if !file.is_file() {
            atomic_write_file(&file, bytes.get_ref())?;
        }
        file
    };
    Ok(Media {
        poster,
        sample,
        motion,
        size,
    })
}
