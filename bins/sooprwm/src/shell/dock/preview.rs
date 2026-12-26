//! Popup geometry doubles as the hit map. The delay has one wakeup, while
//! only the reversible reveal contributes to the animation scheduler.
use super::{Frame, Hit, Icon, Rect, Reveal, Scene, WindowId};
use crate::state::State;
use calloop::{
    LoopHandle, RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use soopr_core::id::OutputId;
use std::time::Duration;

const DELAY: Duration = Duration::from_millis(220);
const PAD: f64 = 8.;
const GAP: f64 = 6.;
const WIDTH: f64 = 212.;
const NAV: f64 = 24.;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Activate,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Card {
    pub id: WindowId,
    pub rect: Rect,
    pub hovered: bool,
    pub closing: bool,
}

impl Card {
    pub fn close(self) -> Rect {
        Rect::new(
            self.rect.x + self.rect.width - 28.,
            self.rect.y + 4.,
            24.,
            24.,
        )
    }

    pub fn image(self) -> Rect {
        let r = self.rect;
        Rect::new(r.x + 7., r.y + 32., r.width - 14., r.height - 39.)
    }
}

#[derive(Debug)]
pub struct Popup {
    pub rect: Rect,
    pub app: String,
    pub cards: Vec<Card>,
    pub arrows: [Option<Rect>; 2],
    bridge: Rect,
    limit: usize,
}

impl Popup {
    fn layout(scene: Scene<'_>, icon: &Icon, ids: &[WindowId], offset: &mut usize) -> Option<Self> {
        let area = scene.area;
        let available = (area.width - 24. - 2. * PAD).floor();
        let bottom = icon.slot.y - 34.;
        let height = (bottom - area.y - 12.).min(170.).floor();
        if available < 128. || height < 96. || ids.is_empty() {
            return None;
        }
        let count = |space: f64| (((space + GAP) / (WIDTH + GAP)).floor() as usize).max(1);
        let nav = if ids.len() > count(available) {
            NAV
        } else {
            0.
        };
        let space = available - nav * 2.;
        let visible = count(space).min(ids.len());
        let limit = ids.len() - visible;
        *offset = (*offset).min(limit);
        let width = WIDTH.min(space);
        let total = (width + GAP) * visible as f64 - GAP + 2. * (PAD + nav);
        let left = area.x + 12.;
        let right = left + (available + 2. * PAD - total).max(0.);
        let x = (icon.slot.center().0 - total / 2.)
            .round()
            .clamp(left, right);
        let rect = Rect::new(x, bottom - height, total, height);
        let (px, py) = scene.pointer;
        let cards = ids
            .iter()
            .skip(*offset)
            .take(visible)
            .enumerate()
            .map(|(i, &id)| {
                let rect = Rect::new(
                    x + PAD + nav + i as f64 * (width + GAP),
                    rect.y + PAD,
                    width,
                    height - 2. * PAD,
                );
                let mut card = Card {
                    id,
                    rect,
                    hovered: rect.contains_point(px, py),
                    closing: false,
                };
                card.closing = card.close().contains_point(px, py);
                card
            })
            .collect();
        let arrow = |x| Rect::new(x, rect.y, PAD + nav, height);
        Some(Self {
            rect,
            app: icon.app.name.clone(),
            cards,
            limit,
            arrows: [
                (*offset > 0).then(|| arrow(x)),
                (*offset < limit).then(|| arrow(x + total - PAD - nav)),
            ],
            // On very crowded Docks the outside slot can sit beyond the
            // clamped popup. Include its full width in the crossing.
            bridge: Rect::new(
                x.min(icon.slot.x),
                bottom,
                (x + total).max(icon.slot.x + icon.slot.width) - x.min(icon.slot.x),
                icon.slot.y - bottom,
            ),
        })
    }

    fn hit(&self, x: f64, y: f64) -> Option<Hit> {
        if self.bridge.contains_point(x, y) {
            return Some(Hit::Background);
        }
        if !self.rect.contains_point(x, y) {
            return None;
        }
        for (arrow, step) in self.arrows.iter().zip([-1, 1]) {
            if arrow.is_some_and(|r| r.contains_point(x, y)) {
                return Some(Hit::Scroll(step));
            }
        }
        for card in &self.cards {
            if card.rect.contains_point(x, y) {
                let command = if card.close().contains_point(x, y) {
                    Command::Close
                } else {
                    Command::Activate
                };
                return Some(Hit::Preview(card.id, command));
            }
        }
        Some(Hit::Background)
    }
}

struct Hover {
    name: String,
    anchor: (f64, f64),
    deadline: Duration,
    timer: Option<(LoopHandle<'static, State>, RegistrationToken)>,
    offset: usize,
    delta: f64,
}

impl Drop for Hover {
    fn drop(&mut self) {
        if let Some((handle, token)) = self.timer.take() {
            handle.remove(token);
        }
    }
}

#[derive(Default)]
pub struct Preview {
    hover: Option<Hover>,
    blocked: Option<String>,
    pub popup: Option<Box<Popup>>,
    pub alpha: f32,
    reveal: Reveal,
}

impl Preview {
    pub fn group(&self) -> Option<&str> {
        self.hover.as_ref().map(|h| h.name.as_str())
    }

    pub fn anchor(&self) -> (f64, f64) {
        self.hover.as_ref().map_or((0., 0.), |h| h.anchor)
    }

    fn interactive(&self) -> Option<&Popup> {
        self.popup
            .as_deref()
            .filter(|p| self.group() == Some(&p.app))
    }

    pub fn contains(&self, (x, y): (f64, f64)) -> bool {
        self.interactive()
            .is_some_and(|p| p.rect.contains_point(x, y) || p.bridge.contains_point(x, y))
    }

    pub fn hit(&self, x: f64, y: f64) -> Option<Hit> {
        self.interactive()?.hit(x, y)
    }

    pub fn fade_out(&mut self) -> bool {
        let Some(mut h) = self.hover.take() else {
            return false;
        };
        self.blocked = Some(std::mem::take(&mut h.name));
        true
    }

    pub fn dismiss(&mut self) -> bool {
        let active = self.hover.is_some() || self.popup.is_some();
        if active {
            *self = Self {
                blocked: self.hover.take().map(|mut h| std::mem::take(&mut h.name)),
                ..Self::default()
            };
        }
        active
    }

    pub fn scroll(&mut self, delta: f64) -> bool {
        let Some(limit) = self.interactive().map(|p| p.limit) else {
            return false;
        };
        let Some(h) = self.hover.as_mut() else {
            return false;
        };
        h.delta += delta;
        let steps = (h.delta / 15.).trunc() as isize;
        h.delta %= 15.;
        let old = h.offset;
        h.offset = h.offset.saturating_add_signed(steps).min(limit);
        old != h.offset
    }

    pub fn arm(&mut self, handle: &LoopHandle<'static, State>, output: OutputId, now: Duration) {
        let Some(h) = self
            .hover
            .as_mut()
            .filter(|h| h.timer.is_none() && h.deadline > now)
        else {
            return;
        };
        let deadline = h.deadline;
        h.timer = handle
            .insert_source(Timer::from_duration(deadline - now), move |_, (), state| {
                let dock = &mut state.core.dock;
                if dock.output == Some(output)
                    && let Some(h) = dock
                        .preview
                        .hover
                        .as_mut()
                        .filter(|h| h.deadline == deadline)
                {
                    h.timer = None;
                    state.schedule_output_redraw(output);
                }
                TimeoutAction::Drop
            })
            .ok()
            .map(|token| (handle.clone(), token));
    }

    pub fn update(&mut self, scene: Scene<'_>, frame: &Frame, ids: &[WindowId]) -> bool {
        let over = self.contains(scene.pointer);
        let icon = if over {
            frame
                .icons
                .iter()
                .find(|i| Some(i.app.name.as_str()) == self.group())
        } else {
            frame.hovered_icon.and_then(|i| frame.icons.get(i))
        }
        .filter(|i| i.app.window.is_some());
        let name = icon.map(|i| i.app.name.as_str());
        if self.blocked.as_deref() != name {
            self.blocked = None;
        }
        if name != self.group() {
            self.hover = icon.filter(|_| self.blocked.is_none()).map(|i| Hover {
                name: i.app.name.clone(),
                deadline: scene.wall + DELAY,
                timer: None,
                anchor: scene.pointer,
                offset: 0,
                delta: 0.,
            });
        }
        let mut show = false;
        if let (Some(h), Some(icon)) = (&mut self.hover, icon) {
            if !over {
                h.anchor = scene.pointer;
            }
            if scene.wall >= h.deadline {
                self.popup = Popup::layout(scene, icon, ids, &mut h.offset).map(Box::new);
                show = self.popup.is_some();
            }
        }
        let fade = if scene.animate {
            Duration::from_millis(135)
        } else {
            Duration::ZERO
        };
        let (alpha, moving) = self.reveal.sample(show, scene.now, fade);
        self.alpha = alpha;
        if !show && !moving {
            self.popup = None;
        }
        moving
    }
}
