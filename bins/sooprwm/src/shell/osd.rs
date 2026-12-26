use std::{
    collections::VecDeque,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use calloop::{
    RegistrationToken, channel,
    timer::{TimeoutAction, Timer},
};
#[cfg(test)]
use soopr_config::BarPosition;
use soopr_core::geometry::LogicalRect as Rect;
use soopr_ipc::OsdKind;

use crate::{
    input::volume::{Detent, MAX_BOOST_VOLUME, Press, SINK},
    state::State,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub kind: OsdKind,
    pub label: String,
    pub value: String,
    pub percent: Option<u8>,
}

impl Message {
    pub fn boosted(&self) -> bool {
        self.kind == OsdKind::Volume && self.percent.is_some_and(|pct| pct > 100)
    }

    pub fn percentage(&self) -> String {
        format!("{}%", self.value)
    }

    fn new(kind: OsdKind, value: String, label: Option<String>) -> Self {
        let percent = match kind {
            OsdKind::Brightness | OsdKind::Volume => value.parse().ok(),
            _ => None,
        };
        let label = label.unwrap_or_else(|| {
            match kind {
                OsdKind::Volume => "Volume",
                OsdKind::Brightness => "Brightness",
                OsdKind::Mode => "Workspace",
                OsdKind::Caffeine => "Caffeine",
                OsdKind::Custom => "",
            }
            .to_owned()
        });
        Self {
            kind,
            label,
            value,
            percent,
        }
    }
}

/// Smithay snaps the layer origin and extent separately. Snapping their sum
/// instead can skip or overlap the last physical row/column at fractional scale.
pub fn snapped_edge(origin: f64, extent: f64, output: f64, scale: f64) -> f64 {
    output + (((origin - output) * scale).round() + (extent * scale).round()) / scale
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Island {
    pub rect: Rect,
}

impl Island {
    pub fn layout(bar: Rect, output: Rect, scale: f64, level: bool, t: f64) -> Option<Self> {
        // A vertical rail leaves the top bezel free. Use the very same
        // horizontal spring and shoulders as a top bar, local to this output.
        let rail = bar.height > bar.width;
        let y = if rail {
            output.y
        } else {
            snapped_edge(bar.y, bar.height, output.y, scale).max(output.y)
        };
        let width = if level { 340. } else { 292. };
        let span = if rail { output.width } else { bar.width };
        let w = (64. + t * (width - 64.))
            .min(span)
            .round()
            .min(output.width.floor());
        let h = (46. * t)
            .round()
            .min((output.y + output.height - y).floor());
        if w <= 0. || h <= 0. {
            return None;
        }
        let x = (output.center().0 - w / 2.)
            .round()
            .clamp(output.x, (output.x + output.width - w).max(output.x));
        Some(Self {
            rect: Rect::new(x, y, w, h),
        })
    }
}

#[derive(Default)]
pub struct Frame {
    pub island: Option<Island>,
    pub needs_redraw: bool,
}

pub struct Pill {
    pub message: Message,
    start: Duration,
    duration: Duration,
    ramp: Duration,
    advance: Duration,
}

impl Pill {
    fn new(message: Message, start: Duration, duration: Duration, fade: Duration) -> Self {
        Self {
            message,
            start,
            duration,
            ramp: (duration / 3).min(fade).min(Duration::from_millis(180)),
            advance: Duration::ZERO,
        }
    }

    // Change only the entering/exiting portions. Preserve phase and the
    // remaining steady display interval even when the speed changes mid-exit.
    fn retime(&mut self, now: Duration, ramp: Duration) {
        let age = now.saturating_sub(self.start);
        let remaining = self.duration.saturating_sub(age);
        let opening = self.ramp.saturating_sub(age + self.advance);
        let hold = remaining.saturating_sub(self.ramp + opening);
        let phase = if self.ramp.is_zero() {
            1.
        } else {
            self.openness(now).as_secs_f64() / self.ramp.as_secs_f64()
        };
        self.advance = ramp.mul_f64(phase);
        self.duration = if remaining <= self.ramp {
            self.advance
        } else {
            ramp.saturating_sub(self.advance) + hold + ramp
        };
        self.start = now;
        self.ramp = ramp;
    }

    // Repeating a media key extends the expiry without collapsing the pill.
    // A new event during retraction reverses from the current width.
    fn openness(&self, now: Duration) -> Duration {
        let age = now.saturating_sub(self.start);
        age.saturating_add(self.advance)
            .min(self.duration.saturating_sub(age))
            .min(self.ramp)
    }

    pub fn frame(&self, now: Duration, bar: Rect, output: Rect, scale: f64) -> Frame {
        let Some((t, needs_redraw)) = self.sample(now) else {
            return Frame::default();
        };
        // The first frame can be zero pixels wide/tall. It must still
        // request the next frame, independently of the visible geometry.
        Frame {
            island: Island::layout(bar, output, scale, self.message.percent.is_some(), t),
            needs_redraw,
        }
    }

    /// The steady interval sleeps until the one-shot timer starts the exit.
    fn sample(&self, now: Duration) -> Option<(f64, bool)> {
        let age = now.saturating_sub(self.start);
        if age >= self.duration {
            return None;
        }
        if self.ramp.is_zero() {
            return Some((1., false));
        }
        let remaining = self.duration.saturating_sub(age);
        let entering = age.saturating_add(self.advance);
        if entering >= self.ramp && remaining > self.ramp {
            return Some((1., false));
        }
        let edge = entering.min(remaining).min(self.ramp);
        let t = edge.as_secs_f64() / self.ramp.as_secs_f64();
        // Finite damped spring, sampled in reverse on exit. The quartic
        // envelope makes position and velocity settle exactly at the deadline.
        let phase = t * std::f64::consts::TAU * 0.82;
        let envelope = (1. - t).powi(4) * (1. + 4. * t);
        Some((1. - envelope * phase.cos(), true))
    }
}

enum MediaQuery {
    Wpctl(Command),
    Brightnessctl(Command),
    Pactl { volume: Command, mute: Command },
}

impl MediaQuery {
    fn read(&mut self, microphone: bool) -> Option<(String, Option<String>)> {
        match self {
            Self::Wpctl(cmd) => {
                let out = cmd.output().ok()?;
                out.status
                    .success()
                    .then(|| {
                        read_level(
                            OsdKind::Volume,
                            &String::from_utf8_lossy(&out.stdout),
                            microphone,
                        )
                    })
                    .flatten()
            }
            Self::Brightnessctl(cmd) => {
                let out = cmd.output().ok()?;
                out.status
                    .success()
                    .then(|| {
                        read_level(
                            OsdKind::Brightness,
                            &String::from_utf8_lossy(&out.stdout),
                            false,
                        )
                    })
                    .flatten()
            }
            Self::Pactl { volume, mute } => {
                let vol_out = volume.output().ok()?;
                if !vol_out.status.success() {
                    return None;
                }
                let mute_out = mute.output().ok();
                let mute_txt = mute_out
                    .as_ref()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout))
                    .unwrap_or_default();
                read_pactl_level(
                    &String::from_utf8_lossy(&vol_out.stdout),
                    &mute_txt,
                    microphone,
                )
            }
        }
    }
}

struct MediaJob {
    press: Option<Press>,
    kind: OsdKind,
    microphone: bool,
    change: Command,
    query: MediaQuery,
}

#[derive(Default)]
struct MediaQueueState {
    detent: Detent,
    jobs: VecDeque<MediaJob>,
    running: bool,
}

#[derive(Default)]
pub struct Osd {
    pub pill: Option<Pill>,
    timer: Option<RegistrationToken>,
    media_queue: Arc<Mutex<MediaQueueState>>,
}

impl Osd {
    pub(crate) fn media_busy(&self) -> bool {
        self.media_queue.lock().is_ok_and(|queue| queue.running)
    }
}

impl State {
    pub fn clear_osd(&mut self) {
        if let Some(timer) = self.core.osd.timer.take() {
            self.core.loop_handle.remove(timer);
        }
        self.core.osd.pill = None;
    }

    pub fn show_osd(&mut self, kind: OsdKind, value: String, label: Option<String>) {
        let cfg = self.core.config.osd;
        if !cfg.enabled || cfg.duration_ms == 0 || self.is_session_locked() {
            return;
        }
        self.core.clock.sync_live();
        let now = self.core.clock.now();
        let animations = &self.core.config.animations;
        let fade = if animations.enabled && !self.core.performance.power_saver() {
            Duration::from_millis(u64::from(animations.fade.duration_ms))
        } else {
            Duration::ZERO
        };
        let mut pill = Pill::new(
            Message::new(kind, value, label),
            now,
            Duration::from_millis(u64::from(cfg.duration_ms)),
            fade,
        );
        pill.retime(now, self.core.clock.wall_duration(pill.ramp));
        if let Some(previous) = &self.core.osd.pill {
            pill.advance = previous.openness(now).min(pill.ramp);
        }
        self.arm_osd(pill);
    }

    pub(crate) fn retime_osd(&mut self) {
        if let Some(mut pill) = self.core.osd.pill.take() {
            let animations = &self.core.config.animations;
            let ramp = if animations.enabled && !self.core.performance.power_saver() {
                Duration::from_millis(u64::from(animations.fade.duration_ms.min(180)))
                    .min(Duration::from_millis(u64::from(self.core.config.osd.duration_ms)) / 3)
            } else {
                Duration::ZERO
            };
            pill.retime(self.core.clock.now(), self.core.clock.wall_duration(ramp));
            self.arm_osd(pill);
        }
    }

    fn arm_osd(&mut self, pill: Pill) {
        self.clear_osd();
        let mut exit = !pill.ramp.is_zero() && pill.duration > pill.ramp;
        let timer = Timer::from_duration(if exit {
            pill.duration - pill.ramp
        } else {
            pill.duration
        });
        let ramp = pill.ramp;
        let Ok(token) = self
            .core
            .loop_handle
            .insert_source(timer, move |_, (), state| {
                state.core.clock.sync_live();
                state.schedule_all_outputs_redraw();
                if std::mem::take(&mut exit) {
                    TimeoutAction::ToDuration(ramp)
                } else {
                    state.core.osd.timer = None;
                    state.core.osd.pill = None;
                    TimeoutAction::Drop
                }
            })
        else {
            return;
        };
        self.core.osd.timer = Some(token);
        self.core.osd.pill = Some(pill);
        self.schedule_all_outputs_redraw();
    }

    pub fn volume_press(&mut self, action: soopr_ipc::VolumeAction) -> Result<(), String> {
        self.queue_volume("wpctl", Press::new(action, false))
    }

    fn queue_volume(&mut self, program: &str, press: Press) -> Result<(), String> {
        let mut query = Command::new(program);
        query.args(["get-volume", SINK]);
        let mut change = Command::new(program);
        self.apply_session_env(&mut query);
        self.apply_session_env(&mut change);
        self.queue_media(MediaJob {
            kind: OsdKind::Volume,
            microphone: false,
            press: Some(press),
            change,
            query: MediaQuery::Wpctl(query),
        })
        .then_some(())
        .ok_or_else(|| "could not queue volume change".into())
    }

    /// Run the configured media keybind sequentially off the Wayland thread and query the
    /// resulting level without racing out-of-order under rapid key-repeat bursts.
    pub fn media_bind(&mut self, argv: &[String], is_repeat: bool) -> bool {
        let Some((program, args)) = argv.split_first() else {
            return false;
        };
        let name = std::path::Path::new(program)
            .file_name()
            .and_then(|p| p.to_str());

        // Safety is independent of OSD visibility. Never fall back to an uncapped spawn.
        if name == Some("wpctl")
            && let Some(press) = Press::from_wpctl(args, is_repeat)
        {
            if let Err(error) = self.queue_volume(program, press) {
                tracing::warn!("{error}");
            }
            return true;
        }
        if !self.core.config.osd.enabled || self.is_session_locked() {
            return false;
        }

        let (kind, microphone, query) = match name {
            Some("wpctl")
                if args
                    .first()
                    .is_some_and(|a| matches!(a.as_str(), "set-volume" | "set-mute")) =>
            {
                let Some(node) = args
                    .iter()
                    .find(|a| a.starts_with("@DEFAULT_AUDIO_"))
                    .or_else(|| {
                        args.iter()
                            .skip(1)
                            .find(|a| a.bytes().all(|b| b.is_ascii_digit()) && !a.is_empty())
                    })
                else {
                    return false;
                };
                let mut q = Command::new(program);
                q.args(["get-volume", node]);
                self.apply_session_env(&mut q);
                (
                    OsdKind::Volume,
                    node.contains("SOURCE"),
                    MediaQuery::Wpctl(q),
                )
            }
            Some("pactl")
                if args.first().is_some_and(|a| {
                    matches!(
                        a.as_str(),
                        "set-sink-volume"
                            | "set-sink-mute"
                            | "set-source-volume"
                            | "set-source-mute"
                    )
                }) =>
            {
                let Some(subcmd) = args.first() else {
                    return false;
                };
                let Some(target) = args.get(1) else {
                    return false;
                };
                let is_source = subcmd.contains("source");
                let mut vol = Command::new(program);
                vol.args([
                    if is_source {
                        "get-source-volume"
                    } else {
                        "get-sink-volume"
                    },
                    target.as_str(),
                ]);
                self.apply_session_env(&mut vol);
                let mut mute = Command::new(program);
                mute.args([
                    if is_source {
                        "get-source-mute"
                    } else {
                        "get-sink-mute"
                    },
                    target.as_str(),
                ]);
                self.apply_session_env(&mut mute);
                (
                    OsdKind::Volume,
                    is_source,
                    MediaQuery::Pactl { volume: vol, mute },
                )
            }
            Some("brightnessctl") if args.iter().any(|a| a == "set" || a == "s") => {
                let mut q = Command::new(program);
                // Preserve any explicit `-d <dev>` / `--device=<dev>` selector.
                let mut it = args.iter();
                while let Some(arg) = it.next() {
                    if arg == "-d" || arg == "--device" {
                        if let Some(dev) = it.next() {
                            q.args([arg.as_str(), dev.as_str()]);
                        }
                    } else if arg.starts_with("--device=") || arg.starts_with("-d") && arg.len() > 2
                    {
                        q.arg(arg);
                    }
                }
                q.args(["-m", "info"]);
                self.apply_session_env(&mut q);
                (OsdKind::Brightness, false, MediaQuery::Brightnessctl(q))
            }
            _ => return false,
        };

        let mut change = Command::new(program);
        change.args(args);
        self.apply_session_env(&mut change);

        self.queue_media(MediaJob {
            press: None,
            kind,
            microphone,
            change,
            query,
        })
    }

    fn queue_media(&mut self, job: MediaJob) -> bool {
        let queue_arc = Arc::clone(&self.core.osd.media_queue);
        let should_spawn = {
            let Ok(mut guard) = queue_arc.lock() else {
                return false;
            };
            guard.jobs.push_back(job);
            if guard.running {
                false
            } else {
                guard.running = true;
                true
            }
        };

        if !should_spawn {
            return true;
        }

        let (sender, receiver) = channel::channel::<(OsdKind, String, Option<String>)>();
        if self
            .core
            .loop_handle
            .insert_source(receiver, move |event, (), state| {
                if let channel::Event::Msg((evt_kind, value, label)) = event {
                    state.show_osd(evt_kind, value, label);
                }
            })
            .is_err()
        {
            if let Ok(mut guard) = queue_arc.lock() {
                guard.jobs.clear();
                guard.running = false;
            }
            return false;
        }

        let worker_queue = Arc::clone(&queue_arc);
        if std::thread::Builder::new()
            .name("soopr-media".into())
            .spawn(move || {
                let Ok(mut detent) = worker_queue
                    .lock()
                    .map(|mut q| std::mem::take(&mut q.detent))
                else {
                    return;
                };
                loop {
                    let next_job = {
                        let Ok(mut guard) = worker_queue.lock() else {
                            return;
                        };
                        if let Some(job) = guard.jobs.pop_front() {
                            job
                        } else {
                            guard.detent = detent;
                            guard.running = false;
                            return;
                        }
                    };
                    let mut active = next_job;
                    if let Some(press) = active.press.take() {
                        if let Some((value, label)) = active.run_volume(&press, &mut detent) {
                            let _ = sender.send((active.kind, value, label));
                        }
                        continue;
                    }
                    let mut ok = active.change.status().is_ok_and(|st| st.success());
                    // Coalesce back-to-back repeats of the same target before reading level once.
                    loop {
                        let coalesced = {
                            let Ok(mut guard) = worker_queue.lock() else {
                                return;
                            };
                            if guard.jobs.front().is_some_and(|j| {
                                j.press.is_none()
                                    && j.kind == active.kind
                                    && j.microphone == active.microphone
                            }) {
                                guard.jobs.pop_front()
                            } else {
                                None
                            }
                        };
                        let Some(mut step) = coalesced else {
                            break;
                        };
                        ok = step.change.status().is_ok_and(|st| st.success());
                        active = step;
                    }
                    if ok && let Some((value, label)) = active.query.read(active.microphone) {
                        let _ = sender.send((active.kind, value, label));
                    }
                }
            })
            .is_err()
        {
            if let Ok(mut guard) = queue_arc.lock() {
                guard.jobs.clear();
                guard.running = false;
            }
            return false;
        }
        true
    }
}

impl MediaJob {
    fn run_volume(
        &mut self,
        press: &Press,
        detent: &mut Detent,
    ) -> Option<(String, Option<String>)> {
        let MediaQuery::Wpctl(query) = &mut self.query else {
            return None;
        };
        let read = |cmd: &mut Command| {
            let out = cmd.output().ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let mut raw = read(query)?;
        let level = wpctl_percent(&raw)?;
        if let Some(args) = detent.command(press, level) {
            if !self.change.args(args).status().is_ok_and(|st| st.success()) {
                return None;
            }
            raw = read(query)?;
            detent.observe(wpctl_percent(&raw)?);
        } else if press.is_repeat {
            // A blocked hold must not keep refreshing the island.
            return None;
        }
        if let Some(progress) = detent.progress() {
            return Some(("100".into(), Some(progress)));
        }
        read_level(OsdKind::Volume, &raw, false)
    }
}

fn wpctl_percent(raw: &str) -> Option<u8> {
    let level = raw.split_whitespace().nth(1)?.parse::<f64>().ok()?;
    level.is_finite().then(|| {
        (level * 100.)
            .round()
            .clamp(0., f64::from(MAX_BOOST_VOLUME)) as u8
    })
}

fn read_level(kind: OsdKind, raw: &str, microphone: bool) -> Option<(String, Option<String>)> {
    if kind == OsdKind::Brightness {
        let percent = raw
            .trim()
            .split(',')
            .find_map(|s| s.strip_suffix('%'))?
            .parse::<u8>()
            .ok()?;
        return Some((percent.min(100).to_string(), None));
    }
    let muted = raw.contains("[MUTED]");
    let value = wpctl_percent(raw)?;
    let label = match (microphone, muted) {
        (true, true) => Some("Mic muted".into()),
        (true, false) => Some("Microphone".into()),
        (false, true) => Some("Muted".into()),
        _ => None,
    };
    let pct = if muted { 0 } else { value };
    Some((pct.to_string(), label))
}

fn read_pactl_level(
    vol_raw: &str,
    mute_raw: &str,
    microphone: bool,
) -> Option<(String, Option<String>)> {
    let muted = mute_raw
        .split_whitespace()
        .any(|tok| tok.eq_ignore_ascii_case("yes"));
    let parsed_pct = vol_raw
        .split_whitespace()
        .find_map(|tok| tok.strip_suffix('%')?.parse::<u16>().ok())?;
    let label = match (microphone, muted) {
        (true, true) => Some("Mic muted".into()),
        (true, false) => Some("Microphone".into()),
        (false, true) => Some("Muted".into()),
        _ => None,
    };
    let pct = if muted {
        0
    } else {
        parsed_pct.min(u16::from(MAX_BOOST_VOLUME)) as u8
    };
    Some((pct.to_string(), label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn island_retimes_both_edges_without_stretching_hold() {
        let ms = Duration::from_millis;
        let mut pill = Pill::new(
            Message::new(OsdKind::Mode, "Tiling".into(), None),
            ms(0),
            ms(1400),
            ms(150),
        );
        for (now, ramp, remaining) in [(75, 1200, 2900), (675, 300, 1400), (1925, 150, 75)] {
            let before = pill.sample(ms(now));
            pill.retime(ms(now), ms(ramp));
            assert_eq!(before, pill.sample(ms(now)));
            assert_eq!(pill.duration, ms(remaining));
        }
    }

    #[test]
    fn expands_sleeps_retracts_and_expires() {
        let msg = Message::new(OsdKind::Volume, "55".into(), None);
        assert_eq!(msg.percent, Some(55));
        let ms = Duration::from_millis;
        let pill = Pill::new(msg, ms(50), ms(1500), ms(180));
        for (t, p, moving) in [
            (50, 0., true),
            (240, 1., false),
            (1360, 1., false),
            (1370, 1., true),
        ] {
            assert_eq!(pill.sample(ms(t)), Some((p, moving)));
        }
        assert_eq!(pill.sample(ms(140)), pill.sample(ms(1460)));
        assert!(matches!(pill.sample(ms(140)), Some((p, true)) if p > 1. && p < 1.25));
        assert_eq!(pill.sample(ms(1550)), None);
        let mut next = Pill::new(pill.message.clone(), ms(1460), ms(1500), ms(180));
        next.advance = pill.openness(ms(1460));
        assert_eq!(next.sample(ms(1460)), pill.sample(ms(1460)));
        assert_eq!(next.sample(ms(1550)), Some((1., false)));
        let instant = Pill::new(pill.message, ms(0), ms(20), Duration::ZERO);
        assert_eq!(instant.sample(ms(0)), Some((1., false)));
        assert_eq!(instant.sample(ms(20)), None);
    }

    #[test]
    fn both_morphs_stay_attached_through_overshoot_and_sleep_at_rest() -> Result<(), String> {
        let ms = Duration::from_millis;
        for (kind, value, label) in [
            (OsdKind::Volume, "100", "Volume · 1/5"),
            (OsdKind::Volume, "100", "Volume · 2/5"),
            (OsdKind::Volume, "100", "Volume · 3/5"),
            (OsdKind::Volume, "100", "Volume · 4/5"),
            (OsdKind::Volume, "200", "Volume"),
            (OsdKind::Volume, "0", "Muted"),
            (OsdKind::Brightness, "55", "Brightness"),
            (OsdKind::Custom, "On", "CapsLock"),
            (OsdKind::Custom, "Off", "NumLock"),
            (OsdKind::Custom, "Paused", "Media"),
            (OsdKind::Caffeine, "On", "Caffeine"),
        ] {
            let msg = Message::new(kind, value.into(), Some(label.into()));
            let pill = Pill::new(msg, ms(0), ms(1500), ms(180));
            for scale in [1., 1.25, 1.5, 1.75, 2.] {
                for width in [320., 1280.] {
                    let output = Rect::new(-1280., 31., width, 720.);
                    for (side, bar) in [
                        (BarPosition::Left, Rect::new(-1271., 41., 35., 660.)),
                        (BarPosition::Top, Rect::new(-1270., 40., width - 20., 27.)),
                    ] {
                        let frame = |t| pill.frame(ms(t), bar, output, scale);
                        assert!(frame(0).needs_redraw && frame(0).island.is_none());
                        let open = frame(180).island.ok_or("missing hold")?.rect;
                        let early = frame(30).island.ok_or("missing entrance")?.rect;
                        assert!(early.height < open.height);
                        for t in 0..=180 {
                            let enter = frame(t);
                            let exit = frame(1500 - t);
                            assert_eq!(enter.island, exit.island);
                            assert_eq!(enter.needs_redraw, t < 180);
                            assert_eq!(exit.needs_redraw, t > 0);
                            let Some(Island { rect }) = enter.island else {
                                continue;
                            };
                            assert!(rect.x >= output.x && rect.y >= output.y);
                            assert!(rect.x + rect.width <= output.x + output.width);
                            assert!(rect.y + rect.height <= output.y + output.height);
                            let seam = if side == BarPosition::Left {
                                0.
                            } else {
                                (9. * scale).round() + (bar.height * scale).round()
                            };
                            assert!(((rect.y - output.y) * scale - seam).abs() < 1e-6);
                            assert!((rect.center().0 - output.center().0).abs() <= 0.5);
                        }
                        assert!(!frame(800).needs_redraw);
                        for t in [1500, 1501, 5000] {
                            assert!(!frame(t).needs_redraw && frame(t).island.is_none());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn media_readback_and_ipc_validation() {
        for (pct, boosted) in [(100, false), (125, true), (200, true)] {
            let (value, label) = read_level(
                OsdKind::Volume,
                &format!("Volume: {}", f64::from(pct) / 100.),
                false,
            )
            .unwrap_or_default();
            assert_eq!(
                read_pactl_level(&format!("{pct}%"), "Mute: no", false),
                Some((value.clone(), None))
            );
            assert!(OsdKind::Volume.validate(&value, None).is_ok());
            let msg = Message::new(OsdKind::Volume, value, label);
            assert_eq!(msg.boosted(), boosted);
            assert_eq!(msg.percentage(), format!("{pct}%"));
        }
        assert!(OsdKind::Volume.validate("201", None).is_err());
        assert_eq!(
            read_level(OsdKind::Volume, "Volume: 0.67", false),
            Some(("67".into(), None))
        );
        assert_eq!(
            read_level(OsdKind::Volume, "Volume: 0.67 [MUTED]", true),
            Some(("0".into(), Some("Mic muted".into())))
        );
        assert_eq!(
            read_level(OsdKind::Brightness, "panel,backlight,60,30%,200", false),
            Some(("30".into(), None))
        );
        assert_eq!(
            read_pactl_level(
                "Volume: front-left: 42598 /  65% / -11.23 dB,   front-right: 42598 /  65%",
                "Mute: no",
                false
            ),
            Some(("65".into(), None))
        );
        assert_eq!(
            read_pactl_level(
                "Volume: front-left: 42598 /  65% / -11.23 dB",
                "Mute: yes",
                false
            ),
            Some(("0".into(), Some("Muted".into())))
        );
        assert!(OsdKind::Brightness.validate("101", None).is_err());
        assert!(OsdKind::Volume.validate("no", None).is_err());
        assert!(OsdKind::Custom.validate("Welcome", Some("Hello")).is_ok());
    }

    #[test]
    fn media_keybinds_report_the_post_change_level() -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, os::unix::fs::PermissionsExt};
        let (mut events, _display, mut state) = State::new_headless_for_test()?;
        let dir = std::env::temp_dir().join(format!("soopr-media-{}", std::process::id()));
        fs::create_dir(&dir)?;
        for (program, args, query, result, expected) in [
            (
                "wpctl",
                vec!["set-volume", "@DEFAULT_AUDIO_SINK@", "5%+"],
                "get-volume @DEFAULT_AUDIO_SINK@",
                "Volume: 0.65",
                65,
            ),
            (
                "brightnessctl",
                vec!["set", "5%-"],
                "-m info",
                "panel,backlight,30,30%,100",
                30,
            ),
        ] {
            let path = dir.join(program);
            fs::write(
                &path,
                format!("#!/bin/sh\nif test \"$*\" = '{query}'\nthen\n echo '{result}'\nfi\n"),
            )?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            let mut argv = vec![path.to_string_lossy().into_owned()];
            argv.extend(args.into_iter().map(str::to_owned));
            state.execute_bind_action(soopr_config::BindAction::Spawn(argv));
            for _ in 0..20 {
                if state.core.osd.pill.is_some() {
                    break;
                }
                events.dispatch(Duration::from_millis(50), &mut state)?;
            }
            assert_eq!(
                state.core.osd.pill.as_ref().and_then(|p| p.message.percent),
                Some(expected)
            );
            state.clear_osd();
            fs::remove_file(path)?;
        }
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn media_timer_cancels_on_release_and_volume_worker_only_boosts_on_taps()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, os::unix::fs::PermissionsExt};
        let (mut events, _display, mut state) = State::new_headless_for_test()?;
        let dir = std::env::temp_dir().join(format!("soopr-boost-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let level = dir.join("level");
        let program = dir.join("wpctl");
        fs::write(
            &program,
            r#"#!/bin/sh
f="$(dirname "$0")/level"
v=$(cat "$f")
if test "$1" = get-volume; then
    echo "$v" >> "$(dirname "$0")/reads"
    printf 'Volume: %d.%02d\n' "$((v / 100))" "$((v % 100))"
    exit 0
fi
case "$5" in
    5%+) v=$((v + 5));;
    5%-) v=$((v - 5));;
    *) exit 1;;
esac
case "$3" in
    1.0) max=100;;
    2.0) max=200;;
    *) exit 1;;
esac
if test "$v" -gt "$max"; then v=$max; fi
echo "$v" > "$f"
"#,
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        // Exercise intercepted keyboard events through calloop and the worker.
        // Each successful change reads twice, a blocked repeat reads once.
        use smithay::backend::input::{InputTime, KeyState, Keycode};
        let config = include_str!("../../../../defaults/soopr.toml")
            .replace("\"wpctl\"", &format!("\"{}\"", program.display()));
        state.core.keymap =
            soopr_config::schema::parse_and_validate_str(&config, &dir.join("soopr.toml"))?.keymap;
        Arc::make_mut(&mut state.core.config).input.repeat_delay_ms = 30;
        for (code, start, end, steps) in [(115, 30, 100, 14), (114, 150, 0, 30)] {
            fs::write(&level, start.to_string())?;
            fs::write(dir.join("reads"), "")?;
            let key = Keycode::new(code + 8);
            state.handle_key(key, KeyState::Pressed, InputTime::now(), false);
            assert!(state.core.media_repeat.is_some());
            let until = std::time::Instant::now() + Duration::from_secs(8);
            while std::time::Instant::now() < until {
                events.dispatch(Duration::from_millis(40), &mut state)?;
                if fs::read_to_string(dir.join("reads"))?.lines().count() >= steps * 2 + 2 {
                    break;
                }
            }
            state.handle_key(key, KeyState::Released, InputTime::now(), false);
            assert!(state.core.media_repeat.is_none());
            for _ in 0..30 {
                events.dispatch(Duration::from_millis(10), &mut state)?;
                if !state.core.osd.media_busy() {
                    break;
                }
            }
            assert!(!state.core.osd.media_busy());
            let reads = fs::read_to_string(dir.join("reads"))?;
            assert!(reads.lines().count() >= steps * 2 + 2);
            let levels = reads
                .lines()
                .skip(1)
                .step_by(2)
                .take(steps)
                .map(str::parse::<i32>)
                .collect::<Result<Vec<_>, _>>()?;
            let expected = (1..=steps)
                .map(|n| start + n as i32 * if code == 115 { 5 } else { -5 })
                .collect::<Vec<_>>();
            assert_eq!(levels, expected);
            assert_eq!(fs::read_to_string(&level)?.trim(), end.to_string());
            assert!(
                state
                    .core
                    .osd
                    .media_queue
                    .lock()
                    .is_ok_and(|q| q.detent.progress().is_none())
            );
            let until = std::time::Instant::now() + Duration::from_millis(120);
            while std::time::Instant::now() < until {
                events.dispatch(Duration::from_millis(30), &mut state)?;
            }
            assert_eq!(reads, fs::read_to_string(dir.join("reads"))?);
        }
        fs::write(&level, "98")?;
        let mut press = |step: &str,
                         repeat: bool,
                         pct: u8,
                         label: &str|
         -> Result<(), Box<dyn std::error::Error>> {
            state.clear_osd();
            let argv = [
                program.to_string_lossy().into_owned(),
                "set-volume".into(),
                "-l".into(),
                "1.5".into(),
                SINK.into(),
                step.into(),
            ];
            assert!(state.media_bind(&argv, repeat));
            for _ in 0..30 {
                events.dispatch(Duration::from_millis(35), &mut state)?;
                if repeat && step == "5%+" && pct >= 100 && !state.core.osd.media_busy() {
                    assert!(state.core.osd.pill.is_none());
                    assert_eq!(fs::read_to_string(&level)?.trim(), pct.to_string());
                    return Ok(());
                }
                if state.core.osd.pill.is_some() {
                    break;
                }
            }
            let msg = &state
                .core
                .osd
                .pill
                .as_ref()
                .ok_or("missing volume OSD")?
                .message;
            assert_eq!(msg.percentage(), format!("{pct}%"));
            assert_eq!(msg.label, label);
            assert_eq!(msg.boosted(), pct > 100);
            Ok(())
        };
        press("5%+", false, 100, "Volume")?;
        press("5%+", true, 100, "Volume")?;
        for n in 1..=4 {
            press("5%+", false, 100, &format!("Volume · {n}/5"))?;
        }
        press("5%+", false, 105, "Volume")?;
        press("5%+", true, 105, "Volume")?;
        for pct in (110..=200).step_by(5) {
            press("5%+", false, pct, "Volume")?;
            if pct == 130 || pct == 200 {
                press("5%+", true, pct, "Volume")?;
            }
        }
        press("5%-", true, 195, "Volume")?;
        fs::write(&level, "105")?;
        press("5%-", false, 100, "Volume")?;
        press("5%+", false, 100, "Volume · 1/5")?;
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn rapid_media_repeats_accumulate_in_order_and_settle_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, os::unix::fs::PermissionsExt};
        let (mut events, _display, mut state) = State::new_headless_for_test()?;
        let dir = std::env::temp_dir().join(format!("soopr-media-repeat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let level_file = dir.join("vol.txt");
        fs::write(&level_file, "40")?;
        let wpctl = dir.join("wpctl");
        fs::write(
            &wpctl,
            format!(
                "#!/bin/sh\nf='{}'\nv=$(cat \"$f\")\nif test \"$1\" = 'set-volume'\nthen\n v=$((v + 5))\n echo \"$v\" > \"$f\"\nelif test \"$1\" = 'get-volume'\nthen\n printf 'Volume: 0.%02d\\n' \"$v\"\nfi\n",
                level_file.display()
            ),
        )?;
        fs::set_permissions(&wpctl, fs::Permissions::from_mode(0o700))?;

        // Fire 6 rapid repeat steps (`40 -> 70`) without waiting in between.
        for _ in 0..6 {
            let argv = vec![
                wpctl.to_string_lossy().into_owned(),
                "set-volume".into(),
                "@DEFAULT_AUDIO_SINK@".into(),
                "5%+".into(),
            ];
            state.execute_bind_action(soopr_config::BindAction::Spawn(argv));
        }

        for _ in 0..30 {
            events.dispatch(Duration::from_millis(25), &mut state)?;
            if state.core.osd.pill.as_ref().and_then(|p| p.message.percent) == Some(70) {
                break;
            }
        }
        assert_eq!(
            state.core.osd.pill.as_ref().and_then(|p| p.message.percent),
            Some(70)
        );
        let worker_idle = state
            .core
            .osd
            .media_queue
            .lock()
            .is_ok_and(|g| g.jobs.is_empty() && !g.running);
        if !worker_idle {
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(
            state
                .core
                .osd
                .media_queue
                .lock()
                .is_ok_and(|g| g.jobs.is_empty() && !g.running)
        );
        state.clear_osd();
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn replacement_cancels_previous_timer_and_clears_at_idle() -> Result<(), String> {
        let (mut events, _display, mut state) = State::new_headless_for_test()?;
        std::sync::Arc::make_mut(&mut state.core.config)
            .osd
            .duration_ms = 24;
        state.show_osd(OsdKind::Mode, "Tiling".into(), None);
        state.show_osd(OsdKind::Mode, "Floating".into(), None);
        assert_eq!(
            state
                .core
                .osd
                .pill
                .as_ref()
                .map(|p| p.message.value.as_str()),
            Some("Floating")
        );
        for _ in 0..5 {
            if state.core.osd.timer.is_none() {
                break;
            }
            events
                .dispatch(Duration::from_millis(50), &mut state)
                .map_err(|e| e.to_string())?;
        }
        assert!(state.core.osd.pill.is_none() && state.core.osd.timer.is_none());
        Ok(())
    }
}
