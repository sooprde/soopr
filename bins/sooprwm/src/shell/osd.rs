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
use soopr_ipc::OsdKind;

use crate::state::State;

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub kind: OsdKind,
    pub label: String,
    pub value: String,
    pub percent: Option<u8>,
}

impl Message {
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

    // Repeating a media key extends the expiry without collapsing the pill.
    // A new event during retraction reverses from the current width.
    fn openness(&self, now: Duration) -> Duration {
        let age = now.saturating_sub(self.start);
        age.saturating_add(self.advance)
            .min(self.duration.saturating_sub(age))
            .min(self.ramp)
    }

    /// The steady interval sleeps until the one-shot timer starts the exit.
    pub fn sample(&self, now: Duration) -> Option<(f64, bool)> {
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
    kind: OsdKind,
    microphone: bool,
    change: Command,
    query: MediaQuery,
}

#[derive(Default)]
struct MediaQueueState {
    jobs: VecDeque<MediaJob>,
    running: bool,
}

#[derive(Default)]
pub struct Osd {
    pub pill: Option<Pill>,
    timer: Option<RegistrationToken>,
    media_queue: Arc<Mutex<MediaQueueState>>,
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
        if let Some(previous) = &self.core.osd.pill {
            pill.advance = previous.openness(now);
        }
        self.clear_osd();
        let timer = Timer::from_duration(pill.duration.saturating_sub(pill.ramp));
        let mut exit = !pill.ramp.is_zero();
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

    /// Run the configured media keybind sequentially off the Wayland thread and query the
    /// resulting level without racing out-of-order under rapid key-repeat bursts.
    pub fn media_bind(&mut self, argv: &[String]) -> bool {
        let Some((program, args)) = argv.split_first() else {
            return false;
        };
        if !self.core.config.osd.enabled || self.is_session_locked() {
            return false;
        }
        let name = std::path::Path::new(program)
            .file_name()
            .and_then(|p| p.to_str());

        let (kind, microphone, mut query) = match name {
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

        let _ = &mut query;
        let mut change = Command::new(program);
        change.args(args);
        self.apply_session_env(&mut change);

        let job = MediaJob {
            kind,
            microphone,
            change,
            query,
        };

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
                loop {
                    let next_job = {
                        let Ok(mut guard) = worker_queue.lock() else {
                            return;
                        };
                        if let Some(job) = guard.jobs.pop_front() {
                            job
                        } else {
                            guard.running = false;
                            return;
                        }
                    };
                    let mut active = next_job;
                    let mut ok = active.change.status().is_ok_and(|st| st.success());
                    // Coalesce back-to-back repeats of the same target before reading level once.
                    loop {
                        let coalesced = {
                            let Ok(mut guard) = worker_queue.lock() else {
                                return;
                            };
                            if guard.jobs.front().is_some_and(|j| {
                                j.kind == active.kind && j.microphone == active.microphone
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
    let value = raw.split_whitespace().nth(1)?.parse::<f64>().ok()?;
    let label = match (microphone, muted) {
        (true, true) => Some("Mic muted".into()),
        (true, false) => Some("Microphone".into()),
        (false, true) => Some("Muted".into()),
        _ => None,
    };
    let pct = if muted {
        0
    } else {
        (value * 100.).round().clamp(0., 100.) as u8
    };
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
    let pct = if muted { 0 } else { parsed_pct.min(100) as u8 };
    Some((pct.to_string(), label))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn media_readback_and_ipc_validation() {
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
