use std::{process::Command, time::Duration};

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
        let edge = self.openness(now);
        if edge >= self.ramp {
            return Some((1., false));
        }
        let t = edge.as_secs_f64() / self.ramp.as_secs_f64();
        Some((t * t * (3. - 2. * t), true))
    }
}

#[derive(Default)]
pub struct Osd {
    pub pill: Option<Pill>,
    timer: Option<RegistrationToken>,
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
        let fade = if animations.enabled {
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
        let timer = Timer::from_duration(pill.duration - pill.ramp);
        let mut exit = !pill.ramp.is_zero();
        let ramp = pill.ramp;
        let Ok(token) = self
            .core
            .loop_handle
            .insert_source(timer, move |_, (), state| {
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

    /// Run the configured keybind exactly once, then query the resulting level.
    /// Neither the device command nor the readback waits on the Wayland thread.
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
        let mut query = Command::new(program);
        let (kind, microphone) = match name {
            Some("wpctl")
                if args
                    .first()
                    .is_some_and(|a| matches!(a.as_str(), "set-volume" | "set-mute")) =>
            {
                let Some(node) = args.iter().find(|a| a.starts_with("@DEFAULT_AUDIO_")) else {
                    return false;
                };
                query.args(["get-volume", node]);
                (OsdKind::Volume, node.contains("SOURCE"))
            }
            Some("brightnessctl") if args.iter().any(|a| a == "set" || a == "s") => {
                query.args(["-m", "info"]);
                (OsdKind::Brightness, false)
            }
            _ => return false,
        };
        let mut change = Command::new(program);
        change.args(args);
        self.apply_session_env(&mut change);
        self.apply_session_env(&mut query);
        let (sender, receiver) = channel::channel();
        if self
            .core
            .loop_handle
            .insert_source(receiver, move |event, (), state| {
                if let channel::Event::Msg((value, label)) = event {
                    state.show_osd(kind, value, label);
                }
            })
            .is_err()
        {
            return false;
        }
        std::thread::Builder::new()
            .name("soopr-media".into())
            .spawn(move || {
                if change.status().is_ok_and(|status| status.success())
                    && let Ok(output) = query.output()
                    && output.status.success()
                    && let Some(level) =
                        read_level(kind, &String::from_utf8_lossy(&output.stdout), microphone)
                {
                    let _ = sender.send(level);
                }
            })
            .is_ok()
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
            (140, 0.5, true),
            (240, 1., false),
            (1360, 1., false),
            (1460, 0.5, true),
        ] {
            assert_eq!(pill.sample(ms(t)), Some((p, moving)));
        }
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
