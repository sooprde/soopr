//! Default sink changes are serialized by the OSD worker, including IPC and lock-screen binds.
use std::time::{Duration, Instant};

use soopr_ipc::VolumeAction;

pub const BOOST_UNLOCK_TAPS: u8 = 5;
const BOOST_TAP_TIMEOUT: Duration = Duration::from_millis(2500);
pub const MAX_BOOST_VOLUME: u8 = 200;
pub const SINK: &str = "@DEFAULT_AUDIO_SINK@";

pub struct Press {
    pub action: VolumeAction,
    pub is_repeat: bool,
    pub at: Instant,
}

impl Press {
    pub fn new(action: VolumeAction, is_repeat: bool) -> Self {
        Self {
            action,
            is_repeat,
            at: Instant::now(),
        }
    }

    // Also recognize installed configs from before the detent (including -l 1.5).
    pub fn from_wpctl(args: &[String], is_repeat: bool) -> Option<Self> {
        if !args.iter().any(|arg| arg == SINK) {
            return None;
        }
        let action = match (args.first()?.as_str(), args.last()?.as_str()) {
            ("set-volume", "5%+") => VolumeAction::Up,
            ("set-volume", "5%-") => VolumeAction::Down,
            ("set-mute", "toggle") => VolumeAction::Mute,
            _ => return None,
        };
        Some(Self::new(action, is_repeat))
    }
}

#[derive(Default)]
pub struct Detent {
    boost_tap_count: u8,
    first_tap: Option<Instant>,
    boost_unlocked: bool,
}

impl Detent {
    pub fn observe(&mut self, level: u8) {
        // A mixer or a sink change can also cross the threshold between presses.
        if level != 100 || self.boost_unlocked {
            self.reset_taps();
        }
        self.boost_unlocked = level > 100;
    }

    fn reset_taps(&mut self) {
        self.boost_tap_count = 0;
        self.first_tap = None;
    }

    pub fn command(&mut self, press: &Press, level: u8) -> Option<&'static [&'static str]> {
        self.observe(level);
        if press.action != VolumeAction::Up
            || self
                .first_tap
                .is_some_and(|first| press.at.saturating_duration_since(first) > BOOST_TAP_TIMEOUT)
        {
            self.reset_taps();
        }
        match press.action {
            VolumeAction::Mute => return Some(&["set-mute", SINK, "toggle"]),
            VolumeAction::Down if level == 0 && press.is_repeat => return None,
            VolumeAction::Down => return Some(&["set-volume", "-l", "2.0", SINK, "5%-"]),
            VolumeAction::Up => {}
        }
        if level < 100 {
            return Some(&["set-volume", "-l", "1.0", SINK, "5%+"]);
        }
        if press.is_repeat {
            return None;
        }
        if !self.boost_unlocked {
            // The entire sequence must fit in one window, even for slow taps.
            self.first_tap.get_or_insert(press.at);
            self.boost_tap_count += 1;
            if self.boost_tap_count < BOOST_UNLOCK_TAPS {
                return None;
            }
            self.reset_taps();
            self.boost_unlocked = true;
        }
        Some(&["set-volume", "-l", "2.0", SINK, "5%+"])
    }

    pub fn progress(&self) -> Option<String> {
        (self.boost_tap_count > 0)
            .then(|| format!("Volume · {}/{BOOST_UNLOCK_TAPS}", self.boost_tap_count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use VolumeAction::*;

    #[test]
    fn clamp_hold_unlock_cap_and_relock() {
        let mut state = Detent::default();
        let up = Press::new(Up, false);
        let hold = Press::new(Up, true);
        assert_eq!(
            state.command(&up, 95),
            Some(["set-volume", "-l", "1.0", SINK, "5%+"].as_slice())
        );
        for n in 1..=4 {
            assert_eq!(state.command(&up, 100), None);
            assert_eq!(state.command(&hold, 100), None);
            assert_eq!(state.progress(), Some(format!("Volume · {n}/5")));
        }
        let boost = ["set-volume", "-l", "2.0", SINK, "5%+"];
        assert_eq!(state.command(&up, 100), Some(boost.as_slice()));
        assert!(state.boost_unlocked);
        assert_eq!(state.progress(), None);
        assert_eq!(state.command(&hold, 200), None);
        assert_eq!(
            state
                .command(&Press::new(Down, false), 105)
                .and_then(|v| v.last()),
            Some(&"5%-")
        );
        state.observe(100);
        assert!(!state.boost_unlocked);
        assert_eq!(state.command(&hold, 100), None);
        assert_eq!(state.progress(), None);
    }

    #[test]
    fn only_fresh_taps_can_raise_boost() {
        let mut state = Detent::default();
        let hold = Press::new(Up, true);
        let tap = Press::new(Up, false);
        for level in (30..100).step_by(5) {
            assert_eq!(
                state.command(&hold, level),
                Some(["set-volume", "-l", "1.0", SINK, "5%+"].as_slice())
            );
        }
        for _ in 0..12 {
            assert_eq!(state.command(&hold, 100), None);
            assert_eq!(state.boost_tap_count, 0);
        }
        for _ in 1..BOOST_UNLOCK_TAPS {
            assert_eq!(state.command(&tap, 100), None);
        }
        for level in (100..200).step_by(5) {
            assert_eq!(state.command(&hold, level), None);
            assert_eq!(
                state.command(&tap, level),
                Some(["set-volume", "-l", "2.0", SINK, "5%+"].as_slice())
            );
        }
        for level in (5..=150).rev().step_by(5) {
            assert_eq!(
                state
                    .command(&Press::new(Down, true), level)
                    .and_then(|args| args.last()),
                Some(&"5%-")
            );
            state.observe(level - 5);
            assert_eq!(state.boost_unlocked, level - 5 > 100);
            assert_eq!(state.boost_tap_count, 0);
        }
    }

    #[test]
    fn tap_timeout_down_and_mute_reset() {
        let mut state = Detent::default();
        let mut up = Press::new(Up, false);
        state.command(&up, 100);
        up.at += BOOST_TAP_TIMEOUT;
        state.command(&up, 100);
        assert_eq!(state.boost_tap_count, 2);
        up.at += Duration::from_millis(1);
        state.command(&up, 100);
        assert_eq!(state.boost_tap_count, 1);
        for action in [Down, Mute] {
            state.command(&Press::new(action, false), 100);
            assert_eq!(state.boost_tap_count, 0);
            state.command(&up, 100);
        }
    }
}
