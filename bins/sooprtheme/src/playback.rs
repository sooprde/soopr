//! A transient layer-shell client inside the existing theme daemon. One source
//! clock and decoder feed all outputs. No frame callbacks survive the client.
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, ChildStderr, ChildStdout, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::media::{self, Motion, Result, error};
use rustix::event::{PollFd, PollFlags, poll};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region},
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use soopr_config::WallpaperColors;
use soopr_theme::{PolarityPolicy, SemanticPalette, sync::push_wallpaper_accent};
use wayland_client::{
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{
        wl_output::{Transform, WlOutput},
        wl_shm::Format,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

#[derive(Default)]
struct Decoder {
    child: Option<Child>,
    stopped: bool,
}

type Process = Arc<Mutex<Decoder>>;

pub struct Player {
    control: UnixStream,
    speed: Arc<AtomicU64>,
    task: Option<JoinHandle<()>>,
    process: Process,
    policy: Arc<AtomicU8>,
    pub path: PathBuf,
}

impl Player {
    pub fn start(path: &Path, motion: Motion, size: (u32, u32), speed: f64) -> Result<Self> {
        let (control, rx) = UnixStream::pair().map_err(error)?;
        control.set_nonblocking(true).map_err(error)?;
        let speed = Arc::new(AtomicU64::new(speed.to_bits()));
        let (ready, wait) = mpsc::sync_channel(1);
        let mut player = Self {
            control,
            speed: speed.clone(),
            task: None,
            process: Process::default(),
            policy: Arc::default(),
            path: path.to_owned(),
        };
        let process = player.process.clone();
        let policy = player.policy.clone();
        let file = player.path.clone();
        player.task = Some(
            thread::Builder::new()
                .name("wallpaper".into())
                .spawn(move || {
                    let mut source = Source::new(file, motion, size, process);
                    if let Err(e) = play(&mut source, rx, &ready, policy, speed) {
                        tracing::warn!(%e,"Wallpaper playback stopped");
                        let _ = ready.try_send(Err(e));
                    }
                })
                .map_err(error)?,
        );
        wait.recv_timeout(Duration::from_secs(10))
            .map_err(error)??;
        Ok(player)
    }

    pub fn set_speed(&self, speed: f64) {
        let bits = speed.to_bits();
        if self.speed.swap(bits, Ordering::AcqRel) != bits {
            // Wake even a very long GIF delay. A full pipe already has a
            // wakeup pending, and the worker always reads the latest value.
            let _ = (&self.control).write(&[1]);
        }
    }

    pub fn configure(&self, mode: WallpaperColors, dark: bool) {
        let value = match mode {
            WallpaperColors::Static => 0,
            WallpaperColors::Adaptive => 1,
            WallpaperColors::Live => 2,
        };
        // Refresh the sampler after ApplyTheme even when the policy didn't
        // change. The compositor clears the override on full theme changes.
        let revision = self.policy.load(Ordering::Relaxed).wrapping_add(8) & !7;
        self.policy
            .store(revision | value | (u8::from(dark) << 2), Ordering::Release);
    }

    pub fn active(&self) -> bool {
        self.task.as_ref().is_some_and(|t| !t.is_finished())
    }
}

fn reap(process: &Process, stop: bool) {
    if let Ok(mut slot) = process.lock() {
        slot.stopped |= stop;
        let Some(mut child) = slot.child.take() else {
            return;
        };
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.control.shutdown(std::net::Shutdown::Both);
        reap(&self.process, true);
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

struct Source {
    motion: Motion,
    size: (u32, u32),
    file: PathBuf,
    process: Process,
    frames: Option<image::Frames<'static>>,
    video: Option<(ChildStdout, BufReader<ChildStderr>)>,
    pts: Option<(i64, u64)>,
    delay: Duration,
}
impl Drop for Source {
    fn drop(&mut self) {
        reap(&self.process, true);
    }
}

impl Source {
    fn new(file: PathBuf, motion: Motion, size: (u32, u32), process: Process) -> Self {
        Self {
            file,
            motion,
            size,
            process,
            frames: None,
            video: None,
            pts: None,
            delay: Duration::ZERO,
        }
    }

    fn start_video(&mut self, format: &str, hw: bool) -> Result<()> {
        let mut slot = self.process.lock().map_err(error)?;
        if slot.stopped {
            return Err(error("Player stopped"));
        }
        let mut child = media::video_command(
            &self.file,
            format,
            self.size,
            media::VideoOutput::Playback { hardware: hw },
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(error)?;
        let pipes = child.stdout.take().zip(child.stderr.take());
        slot.child = Some(child);
        let (pixels, times) = pipes.ok_or_else(|| error("Missing video pipes"))?;
        self.video = Some((pixels, BufReader::new(times)));
        Ok(())
    }
    fn read_video(
        &mut self,
        buf: &mut [u8],
        boundary: Option<(u64, Duration)>,
    ) -> Result<Duration> {
        let (pixels, times) = self.video.as_mut().ok_or_else(|| error("No decoder"))?;
        // Read one timestamp ahead so a late callback never skips a long
        // VFR frame based on the duration of the preceding short frame.
        let mut timestamp = || -> Result<(i64, f64)> {
            let mut line = String::new();
            times.read_line(&mut line).map_err(error)?;
            let (pts, base) = line
                .trim()
                .split_once(' ')
                .ok_or_else(|| error("Missing PTS"))?;
            let (n, d) = base
                .split_once('/')
                .ok_or_else(|| error("Invalid time base"))?;
            let tick = n.parse::<f64>().map_err(error)? / d.parse::<f64>().map_err(error)?;
            if !tick.is_finite() || tick <= 0. {
                return Err(error("Invalid video time base"));
            }
            Ok((pts.parse().map_err(error)?, tick))
        };
        let (pts, index) = match self.pts.take() {
            Some(t) => t,
            None => (timestamp()?.0, 0),
        };
        pixels.read_exact(buf).map_err(error)?;
        let (next, tick) = timestamp()?;
        let dt = next.saturating_sub(pts) as f64 * tick;
        let (index, duration) = match boundary {
            Some((count, duration)) if index + 1 == count => (0, duration),
            _ => (index + 1, Duration::from_secs_f64(dt.clamp(1. / 240., 60.))),
        };
        self.pts = Some((next, index));
        Ok(std::mem::replace(&mut self.delay, duration))
    }
    fn next(&mut self, buf: &mut [u8]) -> Result<Duration> {
        match self.motion {
            Motion::Video(format, boundary) => {
                if self.video.is_none() {
                    self.start_video(format, true)?;
                    if let Ok(delay) = self.read_video(buf, boundary) {
                        return Ok(delay);
                    }
                    reap(&self.process, false);
                    self.start_video(format, false)?;
                }
                self.read_video(buf, boundary)
            }
            Motion::Animation(fmt) => {
                let frame = if let Some(f) = self.frames.as_mut().and_then(Iterator::next) {
                    f
                } else {
                    self.frames = media::animation(&self.file, fmt)?;
                    self.frames
                        .as_mut()
                        .and_then(Iterator::next)
                        .ok_or_else(|| error("Animation ended"))?
                }
                .map_err(error)?;
                let (num, den) = frame.delay().numer_denom_ms();
                let delay = Duration::from_secs_f64(
                    (f64::from(num) / f64::from(den) / 1000.).clamp(0.01, 60.),
                );
                if frame.buffer().dimensions() != self.size {
                    return Err(error("Animation dimensions changed"));
                }
                for (dest, p) in buf
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(frame.buffer().pixels())
                {
                    let [r, g, b, a] = p.0;
                    let premul = |c: u8| (u16::from(c) * u16::from(a) / 255) as u8;
                    dest.copy_from_slice(&[premul(b), premul(g), premul(r), 255]);
                }
                Ok(std::mem::replace(&mut self.delay, delay))
            }
        }
    }
}

#[derive(Default)]
struct Accent {
    mode: u8,
    last: Option<Instant>,
    smooth: Option<[f32; 3]>,
    sent: Option<[u8; 3]>,
}
impl Drop for Accent {
    fn drop(&mut self) {
        if self.sent.is_some() {
            let _ = push_wallpaper_accent(None);
        }
    }
}
impl Accent {
    fn sample(&mut self, mode: u8, buf: &[u8], size: (u32, u32)) {
        if let Some(rgb) = self.analyze(mode, buf, size)
            && push_wallpaper_accent(Some(rgb)).is_ok()
        {
            self.sent = Some(rgb);
        }
    }
    fn analyze(&mut self, mode: u8, buf: &[u8], (w, h): (u32, u32)) -> Option<[u8; 3]> {
        if self.mode != mode {
            *self = Self::default();
            self.mode = mode;
        }
        let live = mode & 3 == 2;
        if mode & 3 == 0
            || (!live
                && self
                    .last
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2)))
        {
            return None;
        }
        let now = Instant::now();
        let image = image::RgbImage::from_fn(24, 24, |x, y| {
            let offset = (((2 * y + 1) * h / 48 * w + (2 * x + 1) * w / 48) * 4) as usize;
            if let Some([b, g, r]) = buf.get(offset..offset + 3) {
                image::Rgb([*r, *g, *b])
            } else {
                image::Rgb([0; 3])
            }
        });
        let policy = if mode & 4 != 0 {
            PolarityPolicy::Dark
        } else {
            PolarityPolicy::Light
        };
        let color = SemanticPalette::adaptive_sample(&image, policy)
            .colors
            .accent_primary;
        let target = [color.r, color.g, color.b].map(f32::from);
        let gain = if live {
            self.last.map_or(1., |t| {
                1. - (-now.duration_since(t).as_secs_f32() / 0.35).exp()
            })
        } else {
            0.38
        };
        self.last = Some(now);
        let current = self.smooth.get_or_insert(target);
        for (v, t) in current.iter_mut().zip(target) {
            *v += (t - *v) * gain;
        }
        let rgb = current.map(|v| v.round() as u8);
        if self.sent.is_none_or(|old| {
            old.iter()
                .zip(rgb)
                .any(|(a, b)| a.abs_diff(b) >= if live { 3 } else { 8 })
        }) {
            Some(rgb)
        } else {
            None
        }
    }
}

struct Screen {
    output: WlOutput,
    layer: LayerSurface,
    viewport: WpViewport,
    size: (u32, u32),
    ready: bool,
}
impl Drop for Screen {
    fn drop(&mut self) {
        self.viewport.destroy();
    }
}

struct Desktop {
    registry: RegistryState,
    outputs: OutputState,
    compositor: CompositorState,
    shell: LayerShell,
    viewporter: WpViewporter,
    shm: Shm,
    screens: Vec<Screen>,
}
struct ViewData;
impl<I: wayland_client::Proxy> smithay_client_toolkit::dispatch2::Dispatch2<I, Desktop>
    for ViewData
{
    fn event(&self, _: &mut Desktop, _: &I, _: I::Event, _: &Connection, _: &QueueHandle<Desktop>) {
    }
}
impl OutputHandler for Desktop {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, q: &QueueHandle<Self>, output: WlOutput) {
        let surface = self.compositor.create_surface(q);
        if let Ok(region) = Region::new(&self.compositor) {
            surface.set_input_region(Some(region.wl_region()));
        }
        let viewport = self.viewporter.get_viewport(&surface, q, ViewData);
        let layer = self.shell.create_layer_surface(
            q,
            surface,
            Layer::Background,
            Some("soopr-motion"),
            Some(&output),
        );
        layer.set_anchor(Anchor::all());
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1);
        layer.commit();
        self.screens.push(Screen {
            output,
            layer,
            viewport,
            size: (0, 0),
            ready: false,
        });
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        self.screens.retain(|s| s.output != output);
    }
}
impl LayerShellHandler for Desktop {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        self.screens.retain(|s| s.layer != *layer);
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        cfg: LayerSurfaceConfigure,
        _: u32,
    ) {
        if let Some(s) = self.screens.iter_mut().find(|s| s.layer == *layer)
            && s.size != cfg.new_size
        {
            s.size = cfg.new_size;
            s.ready = s.size.0.min(s.size.1) > 0;
        }
    }
}
impl CompositorHandler for Desktop {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: Transform,
    ) {
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, _: u32) {
        if let Some(s) = self
            .screens
            .iter_mut()
            .find(|s| s.layer.wl_surface() == surface)
        {
            s.ready = true;
        }
    }
}
impl ShmHandler for Desktop {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}
smithay_client_toolkit::delegate_registry!(Desktop);
impl ProvidesRegistryState for Desktop {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    smithay_client_toolkit::registry_handlers![OutputState];
}
smithay_client_toolkit::delegate_dispatch2!(Desktop);

struct PlaybackClock {
    deadline: Instant,
    speed: f64,
}

impl PlaybackClock {
    fn retime(&mut self, now: Instant, speed: f64) {
        // Preserve elapsed media time on either side of the deadline,
        // including time spent waiting for the last frame callback.
        let ratio = self.speed / speed;
        self.deadline = if self.deadline >= now {
            now + (self.deadline - now).mul_f64(ratio)
        } else {
            let late = (now - self.deadline).min(Duration::from_millis(200));
            now.checked_sub(late.mul_f64(ratio)).unwrap_or(now)
        };
        self.speed = speed;
    }

    fn advance(&mut self, delay: Duration, now: Instant, started: bool) {
        self.deadline += delay.div_f64(self.speed);
        if !started || now.saturating_duration_since(self.deadline) > Duration::from_millis(200) {
            self.deadline = now;
        }
    }
}

// The restricted login compositor accepts only the GTK greeter PID.
// Deliver frames over a bounded pipe without connecting to its Wayland seat.
pub fn signin_frames(path: PathBuf, speed: f64) -> Result<()> {
    if rustix::process::geteuid().is_root()
        || ![0.1, 0.25, 0.5, 1., 1.5, 2., 4., 8.].contains(&speed)
    {
        return Err(error("Invalid login decoder context"));
    }
    // The greeter owns this process group. A normal pipe close releases
    // Source (including FFmpeg) even during long animated-image delays.
    let (poster, motion) = media::decode(&path)?;
    let (w, h) = (poster.width(), poster.height());
    drop(poster);
    let mut source = Source::new(
        path,
        motion.ok_or_else(|| error("Static media"))?,
        (w, h),
        Process::default(),
    );
    let mut pixels = vec![0; (w * h * 4) as usize];
    let mut clock = PlaybackClock {
        deadline: Instant::now(),
        speed,
    };
    let mut stream = std::io::stdout().lock();
    writeln!(stream, "{w} {h}").map_err(error)?;
    let mut started = false;
    loop {
        let delay = source.next(&mut pixels)?;
        clock.advance(delay, Instant::now(), started);
        let wait = clock.deadline.saturating_duration_since(Instant::now());
        let mut fds = [PollFd::new(&stream, PollFlags::empty())];
        if !wait.is_zero()
            && poll(&mut fds, Some(&wait.try_into().map_err(error)?)).map_err(error)? > 0
        {
            return Ok(());
        }
        stream
            .write_all(&pixels)
            .and_then(|()| stream.flush())
            .map_err(error)?;
        started = true;
    }
}

fn play(
    source: &mut Source,
    mut control: UnixStream,
    ready: &mpsc::SyncSender<Result<()>>,
    policy: Arc<AtomicU8>,
    speed: Arc<AtomicU64>,
) -> Result<()> {
    let conn = Connection::connect_to_env().map_err(error)?;
    let (globals, mut queue) = registry_queue_init(&conn).map_err(error)?;
    let q = queue.handle();
    let mut desktop = Desktop {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &q),
        compositor: CompositorState::bind(&globals, &q).map_err(error)?,
        shell: LayerShell::bind(&globals, &q).map_err(error)?,
        viewporter: globals.bind(&q, 1..=1, ViewData).map_err(error)?,
        shm: Shm::bind(&globals, &q).map_err(error)?,
        screens: Vec::new(),
    };
    let (w, h) = source.size;
    let bytes = (w * h * 4) as usize;
    // SCTK pads slots to 64 bytes. Never read padding from a raw frame
    // pipe or the next timestamp can stall on non-aligned resolutions.
    let mut pool = SlotPool::new(bytes.next_multiple_of(64) * 3, &desktop.shm).map_err(error)?;
    let buffers = [
        pool.new_slot(bytes).map_err(error)?,
        pool.new_slot(bytes).map_err(error)?,
        pool.new_slot(bytes).map_err(error)?,
    ];
    let mut slot = None;
    let mut clock = PlaybackClock {
        deadline: Instant::now(),
        speed: f64::from_bits(speed.load(Ordering::Acquire)),
    };
    let mut started = false;
    let mut accent = Accent::default();
    loop {
        queue.dispatch_pending(&mut desktop).map_err(error)?;
        conn.flush().map_err(error)?;
        let drawing = desktop.screens.iter().any(|s| s.ready);
        if drawing
            && slot.is_none()
            && let Some(next) = buffers.iter().find(|s| !s.has_active_buffers())
        {
            let pixels = pool
                .raw_data_mut(next)
                .get_mut(..bytes)
                .ok_or_else(|| error("Short SHM slot"))?;
            // Keep one pending frame. Never submit more than the outputs
            // request or chase arbitrarily far behind after a stall.
            for _ in 0..=6 {
                let delay = source.next(pixels)?;
                let now = Instant::now();
                clock.advance(delay, now, started);
                if now < clock.deadline + source.delay.div_f64(clock.speed) {
                    break;
                }
            }
            slot = Some(next);
        }
        if drawing
            && Instant::now() >= clock.deadline
            && let Some(frame) = slot.take()
        {
            // Send the accent before the matching commit. The background
            // damage schedules the paint, so a second redraw isn't needed.
            accent.sample(
                policy.load(Ordering::Acquire),
                pool.raw_data_mut(frame),
                source.size,
            );
            for screen in desktop.screens.iter_mut().filter(|s| s.ready) {
                let (dw, dh) = screen.size;
                let scale = (f64::from(w) / f64::from(dw)).min(f64::from(h) / f64::from(dh));
                let (sw, sh) = (f64::from(dw) * scale, f64::from(dh) * scale);
                screen.viewport.set_source(
                    (f64::from(w) - sw) / 2.,
                    (f64::from(h) - sh) / 2.,
                    sw,
                    sh,
                );
                screen.viewport.set_destination(dw as i32, dh as i32);
                let surface = screen.layer.wl_surface();
                let buffer = pool
                    .create_buffer_in(frame, w as i32, h as i32, (w * 4) as i32, Format::Xrgb8888)
                    .map_err(error)?;
                buffer.attach_to(surface).map_err(error)?;
                surface.damage_buffer(0, 0, w as i32, h as i32);
                surface.frame(&q, FrameCallbackData(surface.clone()));
                screen.layer.commit();
                screen.ready = false;
            }
            conn.flush().map_err(error)?;
            if !started {
                started = true;
                let _ = ready.send(Ok(()));
            }
            continue;
        }
        let Some(guard) = conn.prepare_read() else {
            continue;
        };
        let mut fds = [
            PollFd::new(&control, PollFlags::IN),
            PollFd::new(&conn, PollFlags::IN),
        ];
        let timeout = if drawing && slot.is_some() {
            clock
                .deadline
                .saturating_duration_since(Instant::now())
                .try_into()
                .ok()
        } else {
            None
        };
        match poll(&mut fds, timeout.as_ref()) {
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(error(e)),
            Ok(0) => continue,
            Ok(_) => {}
        }
        let [wake, _] = fds;
        if !wake.revents().is_empty() {
            drop(guard);
            if control.read(&mut [0; 64]).map_err(error)? == 0 {
                return Ok(());
            }
            clock.retime(
                Instant::now(),
                f64::from_bits(speed.load(Ordering::Acquire)),
            );
            continue;
        }
        guard.read().map_err(error)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_skips_analysis_adaptive_throttles_and_live_smooths() -> Result<()> {
        let mut accent = Accent::default();
        let red = [0, 0, 255, 255];
        let blue = [255, 0, 0, 255];
        assert_eq!(accent.analyze(4, &red, (1, 1)), None);
        assert!(accent.smooth.is_none());
        let [r, _, b] = accent
            .analyze(5, &red, (1, 1))
            .ok_or_else(|| error("no accent"))?;
        assert!(r > b);
        assert_eq!(accent.analyze(5, &blue, (1, 1)), None);
        let [r, _, b] = accent
            .analyze(6, &blue, (1, 1))
            .ok_or_else(|| error("no accent"))?;
        assert!(b > r);
        accent.last = Instant::now().checked_sub(Duration::from_millis(35));
        let [r2, _, b2] = accent
            .analyze(6, &red, (1, 1))
            .ok_or_else(|| error("no transition"))?;
        assert!(r2 > r && b2 < b && b2 > r2);
        Ok(())
    }

    #[test]
    fn animation_loops_with_original_delays() -> std::result::Result<(), Box<dyn std::error::Error>>
    {
        let root = crate::tests::unique_temp_dir("gif");
        let path = root.join("-loop.gif");
        {
            let mut gif = image::codecs::gif::GifEncoder::new(std::fs::File::create(&path)?);
            for (pixel, delay) in [([255, 0, 0, 255], 100), ([0, 0, 255, 255], 200)] {
                gif.encode_frame(image::Frame::from_parts(
                    image::RgbaImage::from_pixel(4, 4, image::Rgba(pixel)),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(delay, 1),
                ))?;
            }
        }
        let m = media::prepare(&path, &root)?;
        let mut source = Source::new(
            path,
            m.motion.ok_or_else(|| error("no motion"))?,
            m.size,
            Process::default(),
        );
        let mut buf = [0; 64];
        for (ms, pixel) in [
            (0, [0, 0, 255, 255]),
            (100, [255, 0, 0, 255]),
            (200, [0, 0, 255, 255]),
        ] {
            assert_eq!(source.next(&mut buf)?, Duration::from_millis(ms));
            assert!(buf.starts_with(&pixel));
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn playback_clock_retimes_remaining_media_and_recovers_from_stalls() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        for speed in [0.1, 0.25, 0.5, 1., 1.5, 2., 4., 8.] {
            let mut clock = PlaybackClock {
                deadline: start,
                speed: 1.,
            };
            clock.advance(ms(300), start, true);
            let edit = start + ms(120);
            clock.retime(edit, speed);
            assert_eq!(clock.deadline - edit, ms(180).div_f64(speed));
            clock.advance(ms(120), clock.deadline, true);
            assert_eq!(clock.deadline - edit, ms(300).div_f64(speed));
            clock.retime(edit, 1.);
            assert_eq!(clock.deadline - edit, ms(300));
            clock.advance(ms(100), start + ms(800), true);
            assert_eq!(clock.deadline, start + ms(800));
        }
    }

    #[test]
    fn audio_movie_skips_black_intro_and_uses_video_loop_timing()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let root = crate::tests::unique_temp_dir("sound");
        let path = root.join("sound.mp4");
        let generated = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=66x34:r=10:d=1,drawbox=color=black:t=fill:enable='lt(t,0.4)'",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
                "-c:v",
                "mpeg4",
                "-c:a",
                "aac",
            ])
            .arg(&path)
            .status()?;
        assert!(generated.success());
        let media = media::prepare(&path, &root)?;
        assert!(media.sample.width() > 64);
        assert!(
            media
                .sample
                .pixels()
                .all(|p| matches!(p.0, [200..=255, 0..=30, 0..=30]))
        );
        let process = Process::default();
        let mut source = Source::new(
            path,
            media.motion.ok_or("missing video")?,
            media.size,
            process.clone(),
        );
        source.start_video("mov", false)?;
        let mut buf = vec![0; 66 * 34 * 4];
        for n in 0..22 {
            let dt = source.next(&mut buf)?;
            assert_eq!(dt, Duration::from_millis(if n == 0 { 0 } else { 100 }));
            assert_eq!(buf.get(2).is_some_and(|r| *r > 200), n % 10 >= 4);
        }
        drop(source);
        assert!(process.lock().is_ok_and(|s| s.stopped && s.child.is_none()));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn matroska_uses_actual_pts_even_when_nominal_rates_match()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let root = crate::tests::unique_temp_dir("vfr");
        let path = root.join("vfr.mkv");
        assert!(
            std::process::Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=s=64x64:r=10:d=1",
                    "-vf",
                    "setpts='if(lt(N,3),N,2*N-3)'",
                    "-fps_mode",
                    "passthrough",
                    "-c:v",
                    "mpeg4"
                ])
                .arg(&path)
                .status()?
                .success()
        );
        let media = media::prepare(&path, &root)?;
        let mut source = Source::new(
            path,
            media.motion.ok_or("missing VFR")?,
            media.size,
            Process::default(),
        );
        source.start_video("matroska", false)?;
        let mut buf = vec![0; 64 * 64 * 4];
        for ms in [0, 100, 100, 100, 200, 200, 200, 200, 200, 200, 100, 100] {
            assert_eq!(source.next(&mut buf)?, Duration::from_millis(ms));
        }
        drop(source);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn video_loop_never_maps_audio() {
        use media::VideoOutput;
        for mode in [
            VideoOutput::Poster,
            VideoOutput::Samples,
            VideoOutput::Playback { hardware: false },
            VideoOutput::Playback { hardware: true },
        ] {
            let looping = matches!(mode, VideoOutput::Playback { .. });
            let cmd = media::video_command(Path::new("/tmp/-demo.mp4"), "mov", (640, 480), mode);
            let args = cmd
                .get_args()
                .filter_map(|a| a.to_str())
                .collect::<Vec<_>>();
            assert!(args.windows(2).any(|w| w == ["-map", "0:V:0"]));
            assert_eq!(args.iter().filter(|a| **a == "-an").count(), 2);
            assert!(args.iter().take_while(|a| **a != "-i").any(|a| *a == "-an"));
            assert!(args.iter().skip_while(|a| **a != "-i").any(|a| *a == "-an"));
            assert_eq!(
                args.windows(2).any(|w| w == ["-stream_loop", "-1"]),
                looping
            );
            assert!(
                args.windows(2)
                    .any(|w| w == ["-protocol_whitelist", "file"])
            );
        }
    }
}
