//! The last presented logical rectangles are also the pointer hit map.
use std::time::Duration;

use indexmap::IndexMap;
use soopr_config::schema::{DockConfig, DockMode, LiquidLevel};
use soopr_core::{
    geometry::LogicalRect as Rect,
    id::{OutputId, WindowId},
};
use soopr_ipc::WorkspaceMode;

use crate::state::Reveal;

pub fn key(id: &str) -> String {
    let lower = id.trim().to_lowercase();
    let id = lower.strip_suffix(".desktop").unwrap_or(&lower);
    id.strip_prefix("org.soopr.").map_or_else(
        || id.to_owned(),
        |name| {
            if name == "soopy" {
                String::from("soopy")
            } else {
                format!("soopr-{name}")
            }
        },
    )
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 255
        && !id.starts_with(['-', '.'])
        && !id.contains('/')
        && id.trim() == id
        && !id.chars().any(char::is_control)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub id: WindowId,
    pub focused: bool,
    pub minimized: bool,
    pub sticky: bool,
    pub top: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct App {
    pub name: String,
    pub pinned: bool,
    pub window: Option<Target>,
}

/// Keep pinned order, then append one entry per application across workspaces.
/// Prefer the focused instance, then a minimized sibling, then another live window.
pub fn apps<'a>(cfg: &DockConfig, windows: impl Iterator<Item = (&'a str, Target)>) -> Vec<App> {
    let mut entries = IndexMap::new();
    for name in cfg.pinned_apps.iter().filter(|id| valid_id(id)) {
        entries.entry(key(name)).or_insert_with(|| App {
            name: name.clone(),
            pinned: true,
            window: None,
        });
    }
    for (name, target) in windows {
        // A transient search panel must not shift its own dock trigger.
        if matches!(name, "soopr-spotlight" | "soopr-clipboard") {
            continue;
        }
        let mut id = key(name);
        if !entries.contains_key(&id) {
            if let Some((_, short)) = id.rsplit_once('.')
                && entries.contains_key(short)
            {
                id = short.to_owned();
            } else if !id.contains('.')
                && let Some(full) = entries
                    .keys()
                    .find(|name| name.rsplit('.').next() == Some(&id))
            {
                id = full.clone();
            }
        }
        let app = entries.entry(id).or_insert_with(|| App {
            name: name.into(),
            pinned: false,
            window: None,
        });
        if app.window.is_none_or(|previous| {
            (target.focused, target.minimized) > (previous.focused, previous.minimized)
        }) {
            app.window = Some(target);
        }
    }
    entries.into_values().collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Launch,
    Focus,
    Minimize,
    Restore,
    Pin,
    Unpin,
    Sticky,
    Top,
    Close,
}

impl App {
    pub fn click(&self) -> Action {
        match self.window {
            None => Action::Launch,
            Some(w) if w.minimized => Action::Restore,
            Some(w) if w.focused => Action::Minimize,
            Some(_) => Action::Focus,
        }
    }

    pub fn actions(&self) -> [Action; 6] {
        [
            Action::Launch,
            if self.window.is_some_and(|w| w.minimized) {
                Action::Restore
            } else {
                Action::Minimize
            },
            if self.pinned {
                Action::Unpin
            } else {
                Action::Pin
            },
            Action::Sticky,
            Action::Top,
            Action::Close,
        ]
    }
}

impl Action {
    pub fn enabled(self, app: &App) -> bool {
        app.window.is_some() || matches!(self, Self::Launch | Self::Pin | Self::Unpin)
    }
}

#[derive(Default, Clone, Copy, Debug)]
struct Spring {
    x: f64,
    velocity: f64,
}

impl Spring {
    // Semi-implicit Euler with bounded substeps keeps a missed vblank stable.
    fn step(&mut self, target: f64, elapsed: f64, level: LiquidLevel) -> bool {
        if level != LiquidLevel::Off {
            let damping = if level == LiquidLevel::Full { 28. } else { 40. };
            // A new hover after a long idle is still at the start of its motion.
            let mut remaining = elapsed.min(1. / 30.);
            while remaining > 0. {
                let dt = remaining.min(1. / 240.);
                self.velocity += ((target - self.x) * 520. - self.velocity * damping) * dt;
                self.x += self.velocity * dt;
                remaining -= dt;
            }
            if (target - self.x).abs() > 0.015 || self.velocity.abs() > 0.12 {
                return true;
            }
        }
        self.x = target;
        self.velocity = 0.;
        false
    }
}

const SEARCH: f64 = 108.;
const SLOT: f64 = 52.;
const DIVIDER: f64 = 16.;
const PAD: f64 = 12.;
const HEIGHT: f64 = 64.;
const GAP: f64 = 10.;
pub const CAPSULE_RADIUS: f64 = 20.;
const SHADOW_PAD_X: f64 = 12.;
const SHADOW_PAD_TOP: f64 = 10.;
const SHADOW_PAD_BOTTOM: f64 = 10.;

#[derive(Clone, Debug, PartialEq)]
pub struct Icon {
    pub app: App,
    pub rect: Rect,
    pub slot: Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Menu {
    pub rect: Rect,
    pub app: App,
    pub hover: Option<Action>,
}

impl Menu {
    pub fn row(&self, index: usize) -> Rect {
        let h = (self.rect.height - 12.) / 6.;
        Rect::new(
            self.rect.x + 6.,
            self.rect.y + 6. + h * index as f64,
            self.rect.width - 12.,
            h,
        )
    }
    fn hit(&self, x: f64, y: f64) -> Option<Action> {
        self.app
            .actions()
            .into_iter()
            .enumerate()
            .find_map(|(i, a)| {
                (self.row(i).contains_point(x, y) && a.enabled(&self.app)).then_some(a)
            })
    }
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct Frame {
    pub body: Rect,
    pub search: Option<Rect>,
    pub separators: Vec<f64>,
    pub icons: Vec<Icon>,
    pub highlight: Option<f64>,
    pub search_hover: bool,
    pub menu: Option<Menu>,
    /// Subtle vertical breathing expansion of the glass capsule synchronized with hover springs.
    pub lift: f64,
    /// Peak upward liquid dome swell above `body.y - lift` (`0.0` at rest or in `power_saver`).
    pub swell: f64,
    /// `(center_x, spring_zoom)` contributions shaping the continuous top glass contour.
    pub domes: Vec<(f64, f64)>,
}

#[derive(Debug, PartialEq)]
pub enum Hit {
    Search,
    App(App),
    Menu(App, Action),
    Background,
}

impl Frame {
    /// The zero set of a smooth union of vertical distance fields. The
    /// capsule and every dome share the same rounded shoulder, so a dome can
    /// lift the entire cap. The cubic correction and its first two derivatives
    /// vanish at the edge of the blending band.
    #[must_use]
    pub fn bulge_at(&self, x: f64) -> f64 {
        let mut distance = 0_f64;
        for &(cx, zoom) in &self.domes {
            let height = zoom * 0.80;
            if height <= 0. {
                continue;
            }
            let dome = height * (((x - cx) / 88.).powi(2) - 1.);
            let k = height * 0.9;
            let h = (1. - (distance - dome).abs() / k).max(0.);
            distance = distance.min(dome) - k * h.powi(3) / 6.;
        }
        -distance
    }

    /// Superelliptic quarter caps have zero curvature where they join the
    /// straight base. Apply the same profile to the fill, mask and rims.
    pub fn contour_at(&self, x: f64, inset: f64) -> f64 {
        let radius = (CAPSULE_RADIUS.min(self.body.width * 0.5) - inset).max(0.001);
        let edge = (x - self.body.x).min(self.body.x + self.body.width - x) - inset;
        let u = (1. - edge / radius).clamp(0., 1.);
        let drop = radius * (1. - (1. - u.powi(3)).cbrt());
        self.body.y - self.lift + inset + drop - self.bulge_at(x)
    }

    #[must_use]
    pub fn contour_y(&self, x: f64) -> f64 {
        self.contour_at(x, 0.)
    }

    /// Padded logical raster bounds enclosing the breathing capsule, fluid hover dome, and drop shadow.
    #[must_use]
    pub fn glass_bounds(&self) -> Rect {
        let top_extra = (self.lift + self.swell).ceil() + SHADOW_PAD_TOP;
        Rect::new(
            self.body.x - SHADOW_PAD_X,
            self.body.y - top_extra,
            self.body.width + SHADOW_PAD_X * 2.,
            self.body.height + top_extra + SHADOW_PAD_BOTTOM,
        )
    }

    fn contains_contour_point(&self, x: f64, y: f64) -> bool {
        x >= self.body.x
            && x < self.body.x + self.body.width
            && y >= self.contour_y(x)
            && y < self.body.y + self.body.height
    }

    fn hit(&self, x: f64, y: f64) -> Option<Hit> {
        if let Some(menu) = &self.menu
            && menu.rect.contains_point(x, y)
        {
            return Some(
                menu.hit(x, y)
                    .map_or(Hit::Background, |a| Hit::Menu(menu.app.clone(), a)),
            );
        }
        if self.search.is_some_and(|rect| rect.contains_point(x, y)) {
            return Some(Hit::Search);
        }
        self.icons
            .iter()
            .find(|icon| icon.slot.contains_point(x, y) || icon.rect.contains_point(x, y))
            .map(|icon| Hit::App(icon.app.clone()))
            .or_else(|| self.contains_contour_point(x, y).then_some(Hit::Background))
    }
}

#[derive(Default)]
pub struct Dock {
    pub output: Option<OutputId>,
    pub frame: Option<Frame>,
    pub menu: Option<String>,
    revealed: bool,
    slide: Reveal,
    width: Spring,
    zoom: IndexMap<String, Spring>,
    last: Option<Duration>,
}

pub struct Scene<'a> {
    pub area: Rect,
    pub cfg: &'a DockConfig,
    pub mode: WorkspaceMode,
    pub level: LiquidLevel,
    pub animate: bool,
    pub pointer: (f64, f64),
    pub now: Duration,
}

fn should_hide(
    cfg: &DockConfig,
    mode: WorkspaceMode,
    zone: Rect,
    mut windows: impl Iterator<Item = Rect>,
) -> bool {
    (cfg.auto_hide_in_tiling && mode == WorkspaceMode::Tiling)
        || (cfg.mode == DockMode::Intellihide
            && windows.any(|w| {
                w.x < zone.x + zone.width
                    && w.x + w.width > zone.x
                    && w.y < zone.y + zone.height
                    && w.y + w.height > zone.y
            }))
}

impl Dock {
    pub fn hit(&self, output: OutputId, x: f64, y: f64) -> Option<Hit> {
        if self.output != Some(output) {
            return None;
        }
        self.frame
            .as_ref()?
            .hit(x, y)
            .or_else(|| self.menu.as_ref().map(|_| Hit::Background))
    }

    /// Do not even enumerate the app list for ordinary damage on a tiled
    /// workspace while the dock is completely retracted.
    pub fn dormant(&self, cfg: &DockConfig, mode: WorkspaceMode, area: Rect, y: f64) -> bool {
        cfg.auto_hide_in_tiling
            && mode == WorkspaceMode::Tiling
            && self.frame.is_none()
            && !self.revealed
            && y < area.y + area.height - 2.
    }

    pub fn update(
        &mut self,
        scene: Scene<'_>,
        apps: Vec<App>,
        windows: impl Iterator<Item = Rect>,
    ) -> bool {
        let Scene {
            area,
            cfg,
            mode,
            level,
            animate,
            pointer: (px, py),
            now,
        } = scene;
        let bottom = area.y + area.height;
        if self
            .menu
            .as_ref()
            .is_some_and(|name| !apps.iter().any(|app| &app.name == name))
        {
            self.menu = None;
        }
        if !cfg.active()
            || (apps.is_empty() && !cfg.search_pill)
            || area.width < 32.
            || area.height < HEIGHT + GAP
        {
            self.frame = None;
            return false;
        }
        let level = if animate { level } else { LiquidLevel::Off };
        let available = area.width - 16.;
        let split = apps.iter().position(|a| !a.pinned).filter(|i| *i > 0);
        let search = if cfg.search_pill {
            SEARCH + if apps.is_empty() { 0. } else { DIVIDER }
        } else {
            0.
        };
        let base = PAD * 2.
            + search
            + SLOT * apps.len() as f64
            + if split.is_some() { DIVIDER } else { 0. };
        let natural = base.min(available);
        let center = area.center().0;
        let zone = Rect::new(
            center - natural / 2.,
            bottom - HEIGHT - GAP,
            natural,
            HEIGHT,
        );
        let hidden = should_hide(cfg, mode, zone, windows);
        let in_lane = area.contains_point(px, py)
            && py >= zone.y - 32.
            && (px - center).abs() <= self.width.x.max(natural) / 2. + 18.;
        let edge = area.contains_point(px, py) && py >= bottom - 2.;
        self.revealed = edge || (in_lane && self.revealed) || self.menu.is_some();
        let show = !hidden || self.revealed;
        let duration = if !animate {
            Duration::ZERO
        } else if level == LiquidLevel::Off {
            Duration::from_millis(75)
        } else {
            Duration::from_millis(180)
        };
        let (progress, mut moving) = self.slide.sample(show, now, duration);
        if progress <= 0. {
            self.frame = None;
            self.last = None;
            self.zoom.clear();
            self.width = Spring::default();
            return moving;
        }
        let elapsed = self
            .last
            .replace(now)
            .map_or(0., |last| now.saturating_sub(last).as_secs_f64());
        let hover = in_lane && self.menu.is_none() && show && py >= zone.y - 24.;
        let amplitude = match level {
            LiquidLevel::Full => 23.,
            LiquidLevel::Subtle => 8.,
            LiquidLevel::Off => 0.,
        };
        let mut cursor = PAD + search;
        let mut widths = Vec::with_capacity(apps.len());
        let mut springs = IndexMap::with_capacity(apps.len());
        for (i, app) in apps.iter().enumerate() {
            if Some(i) == split {
                cursor += DIVIDER;
            }
            let dx = (px - zone.x) * base / natural - cursor - SLOT / 2.;
            let target = if amplitude > 0. && hover && dx.abs() < 128. {
                amplitude * (-dx * dx / 4200.).exp()
            } else {
                0.
            };
            let mut spring = self.zoom.swap_remove(&app.name).unwrap_or_default();
            moving |= spring.step(target, elapsed, level);
            widths.push(SLOT + spring.x.max(0.));
            springs.insert(app.name.clone(), spring);
            cursor += SLOT;
        }
        self.zoom = springs;
        let content = base + widths.iter().map(|w| w - SLOT).sum::<f64>();
        if self.width.x == 0. {
            self.width.x = natural;
        }
        moving |= self.width.step(content.min(available), elapsed, level);
        let body_width = self.width.x.round().clamp(16., available);
        let scale = (body_width / content).min(1.);
        let y = zone.y + (1. - f64::from(progress)) * (HEIGHT + GAP);
        let body = Rect::new(
            (center - body_width / 2.).round(),
            y.round(),
            body_width,
            HEIGHT,
        );
        let peak_zoom = if level == LiquidLevel::Off {
            0.
        } else {
            widths
                .iter()
                .map(|w| (w - SLOT).max(0.) * scale)
                .fold(0.0_f64, f64::max)
        };
        let lift = if level == LiquidLevel::Off {
            0.
        } else {
            (peak_zoom * 0.24).min(6.)
        };
        let mut frame = Frame {
            body,
            highlight: (hover && level != LiquidLevel::Off).then_some(px.round()),
            lift,
            ..Frame::default()
        };
        let mut x = center - content * scale / 2. + PAD * scale;
        if cfg.search_pill {
            let r = Rect::new(
                x.round(),
                (body.y + 14. - lift * 0.35).round(),
                (SEARCH * scale).round(),
                36.,
            );
            frame.search = Some(r);
            frame.search_hover = r.contains_point(px, py);
            if !apps.is_empty() {
                frame
                    .separators
                    .push((x + (SEARCH + DIVIDER / 2.) * scale).round());
            }
            x += search * scale;
        }
        for (i, (app, width)) in apps.into_iter().zip(widths).enumerate() {
            if Some(i) == split {
                frame.separators.push((x + DIVIDER / 2. * scale).round());
                x += DIVIDER * scale;
            }
            let slot = Rect::new(x, body.y, width * scale, HEIGHT);
            let zoom_scaled = (width - SLOT).max(0.) * scale;
            if level != LiquidLevel::Off && zoom_scaled > 0.05 {
                frame.domes.push((slot.center().0, zoom_scaled));
            }
            let side = ((width - 12.) * scale).round().max(1.);
            let rect = Rect::new(
                (slot.center().0 - side / 2.).round(),
                body.y + 49. - side,
                side,
                side,
            );
            if self.menu.as_ref() == Some(&app.name) {
                let w = 184_f64.min(available);
                let h = 204_f64.min((body.y - area.y - 30.).max(18.));
                let left =
                    (slot.center().0 - w / 2.).clamp(area.x + 8., area.x + 8. + available - w);
                let mut menu = Menu {
                    rect: Rect::new(left.round(), body.y - 22. - h, w, h),
                    app: app.clone(),
                    hover: None,
                };
                menu.hover = menu.hit(px, py);
                frame.menu = Some(menu);
            }
            frame.icons.push(Icon { app, rect, slot });
            x += width * scale;
        }
        if !frame.domes.is_empty() {
            frame.swell = frame
                .domes
                .iter()
                .map(|&(cx, _)| frame.bulge_at(cx))
                .fold(0.0_f64, f64::max);
        }
        self.frame = Some(frame);
        moving
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slotmap::SlotMap;

    fn target() -> Target {
        Target {
            id: SlotMap::<WindowId, ()>::with_key().insert(()),
            focused: false,
            minimized: false,
            sticky: false,
            top: false,
        }
    }

    fn scene(cfg: &DockConfig) -> Scene<'_> {
        Scene {
            area: Rect::new(-1200., 50., 1200., 800.),
            cfg,
            mode: WorkspaceMode::Floating,
            level: LiquidLevel::Full,
            animate: false,
            pointer: (-600., 250.),
            now: Duration::ZERO,
        }
    }

    #[test]
    fn geometry_deduplicates_both_groups_and_tracks_search() -> Result<(), String> {
        let mut cfg = DockConfig {
            pinned_apps: vec!["kitty".into(), "Kitty.desktop".into(), "firefox".into()],
            ..Default::default()
        };
        let t = target();
        let make_apps = |cfg: &DockConfig| {
            apps(
                cfg,
                [
                    ("Kitty", t),
                    ("org.mozilla.firefox", t),
                    ("editor", t),
                    (
                        "editor",
                        Target {
                            minimized: true,
                            ..t
                        },
                    ),
                ]
                .into_iter(),
            )
        };
        let mut dock = Dock::default();
        assert!(!dock.update(scene(&cfg), make_apps(&cfg), std::iter::empty()));
        let frame = dock.frame.as_ref().ok_or("no frame")?;
        let [first, _, last] = frame.icons.as_slice() else {
            return Err("expected three apps".into());
        };
        assert_eq!(frame.body.center().0, -600.);
        assert_eq!(frame.body.y + HEIGHT, 840.);
        assert!(first.app.pinned && first.app.window.is_some() && !last.app.pinned);
        assert_eq!(last.app.click(), Action::Restore);
        let r = frame.search.ok_or("missing search")?;
        assert_eq!(frame.hit(r.center().0, r.center().1), Some(Hit::Search));
        let [left, right] = frame.separators.as_slice() else {
            return Err("missing divider".into());
        };
        assert!(r.x + r.width < *left && *left < first.rect.x);
        assert!(*right > first.rect.x + first.rect.width && *right < last.rect.x);
        cfg.search_pill = false;
        dock.update(
            scene(&cfg),
            apps(&cfg, std::iter::empty()),
            std::iter::empty(),
        );
        let simple = dock.frame.as_ref().ok_or("no icons")?;
        assert!(simple.search.is_none() && simple.separators.is_empty());
        Ok(())
    }

    #[test]
    fn click_and_menu_follow_displayed_window_state() -> Result<(), String> {
        let cfg = DockConfig::default();
        let t = target();
        let mut app = App {
            name: "kitty".into(),
            pinned: true,
            window: None,
        };
        assert_eq!(app.click(), Action::Launch);
        app.window = Some(t);
        assert_eq!(app.click(), Action::Focus);
        app.window = Some(Target { focused: true, ..t });
        assert_eq!(app.click(), Action::Minimize);
        app.window = Some(Target {
            minimized: true,
            ..t
        });
        assert_eq!(app.click(), Action::Restore);
        let mut dock = Dock {
            menu: Some(app.name.clone()),
            ..Default::default()
        };
        dock.update(scene(&cfg), vec![app.clone()], std::iter::empty());
        let frame = dock.frame.as_ref().ok_or("missing frame")?;
        let menu = frame.menu.as_ref().ok_or("missing menu")?;
        assert!(menu.rect.y + menu.rect.height < frame.body.y);
        for (i, action) in [
            Action::Launch,
            Action::Restore,
            Action::Unpin,
            Action::Sticky,
            Action::Top,
            Action::Close,
        ]
        .into_iter()
        .enumerate()
        {
            let (x, y) = menu.row(i).center();
            assert_eq!(frame.hit(x, y), Some(Hit::Menu(app.clone(), action)));
        }
        assert_eq!(frame.hit(menu.rect.x - 1., menu.rect.y), None);
        Ok(())
    }

    #[test]
    fn overlap_tiling_and_edge_reveal() {
        let mut cfg = DockConfig::default();
        let zone = Rect::new(-800., 776., 400., 64.);
        let below = Rect::new(-720., 840., 204., 32.);
        assert!(!should_hide(
            &cfg,
            WorkspaceMode::Floating,
            zone,
            [below].into_iter()
        ));
        assert!(should_hide(
            &cfg,
            WorkspaceMode::Floating,
            zone,
            [Rect { y: 839., ..below }].into_iter()
        ));
        cfg.mode = DockMode::AlwaysVisible;
        assert!(!should_hide(
            &cfg,
            WorkspaceMode::Floating,
            zone,
            [zone].into_iter()
        ));
        assert!(should_hide(
            &cfg,
            WorkspaceMode::Tiling,
            zone,
            std::iter::empty()
        ));
        let mut dock = Dock::default();
        for (y, visible) in [(800., false), (849., true), (805., true), (640., false)] {
            let view = Scene {
                pointer: (-600., y),
                mode: WorkspaceMode::Tiling,
                ..scene(&cfg)
            };
            dock.update(view, apps(&cfg, std::iter::empty()), std::iter::empty());
            assert_eq!(dock.frame.is_some(), visible);
        }
        cfg.auto_hide_in_tiling = false;
        assert!(!should_hide(
            &cfg,
            WorkspaceMode::Tiling,
            zone,
            [zone].into_iter()
        ));
        cfg.mode = DockMode::Off;
        dock.update(
            scene(&cfg),
            apps(&cfg, std::iter::empty()),
            std::iter::empty(),
        );
        assert!(dock.frame.is_none());
    }

    #[test]
    fn springs_converge_with_jitter_and_stop_in_power_saver() {
        let mut spring = Spring::default();
        for target in [68., -52., 0.] {
            let mut moving = true;
            for dt in [0.008, 0.016, 0.12].into_iter().cycle().take(80) {
                moving = spring.step(target, dt, LiquidLevel::Full);
            }
            assert_eq!((moving, spring.x, spring.velocity), (false, target, 0.));
        }
        assert!(!spring.step(42., 0., LiquidLevel::Off));
        assert_eq!(spring.x, 42.);
    }

    #[test]
    fn hover_displaces_neighbors_and_width_settles_after_close() -> Result<(), String> {
        let cfg = DockConfig::default();
        let mut dock = Dock::default();
        dock.update(
            scene(&cfg),
            apps(&cfg, std::iter::empty()),
            std::iter::empty(),
        );
        let initial = dock.frame.clone().ok_or("missing frame")?;
        let first = initial.icons.first().ok_or("no icons")?.rect;
        let mut moving = true;
        for i in 1..=120 {
            let view = Scene {
                pointer: first.center(),
                animate: true,
                now: Duration::from_millis(i * 16),
                ..scene(&cfg)
            };
            moving = dock.update(view, apps(&cfg, std::iter::empty()), std::iter::empty());
        }
        let enlarged = dock.frame.as_ref().ok_or("missing hover")?;
        assert!(
            !moving && enlarged.highlight.is_some() && enlarged.body.width > initial.body.width
        );
        assert!(
            enlarged
                .icons
                .first()
                .is_some_and(|i| i.rect.width > first.width)
        );
        assert!(enlarged.icons.last().map(|i| i.rect.x) > initial.icons.last().map(|i| i.rect.x));
        for i in 121..=240 {
            let view = Scene {
                animate: true,
                now: Duration::from_millis(i * 16),
                ..scene(&cfg)
            };
            let mut items = apps(&cfg, std::iter::empty());
            items.pop();
            moving = dock.update(view, items, std::iter::empty());
            if i == 121 {
                assert!(moving);
            }
        }
        assert!(!moving);
        assert_eq!(
            dock.frame.ok_or("no frame")?.body.width,
            initial.body.width - SLOT
        );
        Ok(())
    }

    #[test]
    fn shoulders_join_both_endcaps_and_bell_tangentially() {
        for width in [104., 360.] {
            let f = Frame {
                body: Rect::new(0., 100., width, HEIGHT),
                domes: vec![(46., 23.), (width - 46., 23.)],
                ..Default::default()
            };
            let h = 0.01;
            for x in [
                CAPSULE_RADIUS,
                CAPSULE_RADIUS + 46.,
                width / 2.,
                width - CAPSULE_RADIUS - 46.,
                width - CAPSULE_RADIUS,
            ] {
                let left = (f.contour_y(x) - f.contour_y(x - h)) / h;
                let right = (f.contour_y(x + h) - f.contour_y(x)) / h;
                assert!((right - left).abs() < 0.002);
            }
            for x in [CAPSULE_RADIUS, width - CAPSULE_RADIUS] {
                assert!(f.bulge_at(x) > 12.);
                let curvature =
                    |x| (f.contour_y(x + h) - 2. * f.contour_y(x) + f.contour_y(x - h)) / (h * h);
                assert!((curvature(x + h) - curvature(x - h)).abs() < 0.001);
            }
        }
    }

    #[test]
    fn extreme_icons_raise_the_cap_without_a_dent() {
        for direction in [-1., 1.] {
            let center = 180. + direction * (180. - 49.);
            let frame = Frame {
                body: Rect::new(0., 100., 360., HEIGHT),
                domes: vec![(center, 23.)],
                ..Default::default()
            };
            let mut previous = frame.contour_y(center);
            for i in 1..=196 {
                let x = center + direction * f64::from(i) * 0.25;
                let y = frame.contour_y(x);
                assert!(y >= previous && y.is_finite());
                previous = y;
            }
            assert!(frame.bulge_at(center + direction * 40.) > 12.);
        }
    }

    #[test]
    fn fluid_capsule_contour_wraps_magnified_icons_and_degrades_in_power_saver()
    -> Result<(), String> {
        let cfg = DockConfig::default();
        let mut dock = Dock::default();
        dock.update(
            scene(&cfg),
            apps(&cfg, std::iter::empty()),
            std::iter::empty(),
        );
        let initial = dock.frame.clone().ok_or("missing initial frame")?;
        assert_eq!((initial.lift, initial.swell), (0., 0.));
        assert_eq!(initial.contour_y(initial.body.center().0), initial.body.y);

        // Hover across both the first and last pinned icons and verify the curved liquid
        // meniscus rises cleanly above every magnified icon's top border.
        for idx in [0_usize, initial.icons.len().saturating_sub(1)] {
            let target_center = initial.icons.get(idx).ok_or("missing icon")?.rect.center();
            for step in 1..=90 {
                let view = Scene {
                    pointer: target_center,
                    animate: true,
                    level: LiquidLevel::Full,
                    now: Duration::from_millis(step * 16 + (idx as u64) * 2000),
                    ..scene(&cfg)
                };
                dock.update(view, apps(&cfg, std::iter::empty()), std::iter::empty());
            }
            let hovered = dock.frame.as_ref().ok_or("missing hovered frame")?;
            assert!(hovered.lift > 0. && hovered.swell > 10.);
            let bounds = hovered.glass_bounds();
            for icon in &hovered.icons {
                let cx = icon.rect.center().0;
                assert!(
                    hovered.contour_y(cx) < icon.rect.y - 3.,
                    "glass contour ({}) must wrap above icon top ({})",
                    hovered.contour_y(cx),
                    icon.rect.y
                );
                assert!(bounds.y <= hovered.contour_y(cx));
                assert!(
                    bounds.x <= icon.rect.x
                        && icon.rect.x + icon.rect.width <= bounds.x + bounds.width
                );
            }
        }

        // Power-saver (`LiquidLevel::Off`) disables fluid swell/lift completely.
        let saver_center = initial.icons.first().ok_or("missing first")?.rect.center();
        let mut saver_dock = Dock::default();
        for t_ms in [0_u64, 120_u64] {
            saver_dock.update(
                Scene {
                    pointer: saver_center,
                    animate: true,
                    level: LiquidLevel::Off,
                    now: Duration::from_millis(t_ms),
                    ..scene(&cfg)
                },
                apps(&cfg, std::iter::empty()),
                std::iter::empty(),
            );
        }
        let saver_frame = saver_dock.frame.as_ref().ok_or("missing saver frame")?;
        assert_eq!((saver_frame.lift, saver_frame.swell), (0., 0.));
        assert!(saver_frame.domes.is_empty());
        assert!(saver_frame.highlight.is_none());
        Ok(())
    }

    #[test]
    fn soopy_shopping_bag_dock_slot_resolves_launch_and_deduplicates() -> Result<(), String> {
        use crate::shell::icons::{Icons, utility};

        let cfg = DockConfig::default();
        assert!(cfg.pinned_apps.iter().any(|p| p == "soopy"));
        for alias in [
            "soopy",
            "soopy.desktop",
            "org.soopr.soopy",
            "org.soopr.Soopy.desktop",
        ] {
            assert_eq!(key(alias), "soopy");
            assert!(utility(alias));
            assert_eq!(
                Icons::default().launch(alias),
                Some(vec![String::from("soopy")])
            );
        }

        let mut dock = Dock::default();
        dock.update(
            scene(&cfg),
            apps(&cfg, std::iter::empty()),
            std::iter::empty(),
        );
        let frame = dock.frame.as_ref().ok_or("missing dock frame")?;
        let soopy_icon = frame
            .icons
            .iter()
            .find(|i| i.app.name == "soopy")
            .ok_or("soopy icon missing from default dock")?;
        assert!(soopy_icon.app.pinned && soopy_icon.app.window.is_none());
        assert_eq!(soopy_icon.app.click(), Action::Launch);
        let (cx, cy) = soopy_icon.rect.center();
        assert_eq!(frame.hit(cx, cy), Some(Hit::App(soopy_icon.app.clone())));

        let win = Target {
            focused: true,
            ..target()
        };
        let running = apps(&cfg, [("org.soopr.soopy", win)].into_iter());
        assert_eq!(running.len(), cfg.pinned_apps.len());
        let bound = running
            .iter()
            .find(|a| a.name == "soopy")
            .ok_or("soopy entry missing")?;
        assert_eq!(bound.click(), Action::Minimize);
        Ok(())
    }
}
