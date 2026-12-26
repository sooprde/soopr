//! Workspace policy lives beside the compositor arena. The layout engine owns
//! placement and snapping, while generational keys prevent recycled overrides.
pub mod snap;

use slotmap::{Key, SecondaryMap, SlotMap};
use smallvec::SmallVec;
use soopr_config::schema::WindowTier;
use soopr_core::{
    animation::{AnimTrack, CubicBezier},
    geometry::{LogicalRect, ResizeEdge},
    id::{OutputId, WindowId, WorkspaceId},
    layout::{
        Layout, LayoutOp, PositionedWindow, TargetMode, WindowPlacement, WorkspaceKind,
        WorkspaceTarget,
    },
};
use soopr_ipc::WorkspaceMode;
use std::time::Duration;

use crate::state::{CoreState, State, WindowCore, WindowMode};

#[derive(Clone, Copy)]
pub struct MinimizedWindow {
    info: soopr_core::layout::ElementInfo,
    // Preserve a manual float only on the original, unchanged workspace.
    pub origin: WorkspaceId,
    floating: Option<(WorkspaceMode, LogicalRect)>,
}

#[derive(Default)]
struct WorkspaceState {
    mode_override: Option<WorkspaceMode>,
}

#[derive(Default)]
pub struct WorkspaceModesState {
    entries: SecondaryMap<WorkspaceId, WorkspaceState>,
    displayed: SecondaryMap<OutputId, (WorkspaceId, u8)>,
    pub refresh_pending: bool,
    pub last_active: Option<WorkspaceId>,
    pub last_mode: Option<WorkspaceMode>,
}

// Positions are measured in output widths. At most two pages intersect the
// viewport, plus one new destination if the user interrupts a slide.
type Pages = SmallVec<[(WorkspaceId, f64); 3]>;

pub struct WorkspaceSlide {
    pages: Pages,
    destination: WorkspaceId,
    travel: AnimTrack<f32>,
    pending: Option<(f32, Duration, CubicBezier)>,
}

#[derive(Default)]
pub struct SlideFrame {
    pub incoming: f64,
    pub outgoing: Pages,
}

impl WorkspaceSlide {
    fn positions(&self, now: Duration) -> Pages {
        let dx = f64::from(self.travel.value_at(now));
        self.pages.iter().map(|&(id, x)| (id, x + dx)).collect()
    }

    fn switch(
        current: &mut Option<Self>,
        (old, from): (WorkspaceId, u8),
        (new, to): (WorkspaceId, u8),
        now: Duration,
        cfg: &soopr_config::schema::AnimationsConfig,
    ) {
        let duration = Duration::from_millis(u64::from(cfg.workspace.duration_ms));
        if !cfg.enabled || duration.is_zero() {
            *current = None;
            return;
        }
        if old == new {
            return;
        }
        let mut pages = current
            .take()
            .filter(|s| {
                s.destination == old && (s.pending.is_some() || !s.travel.is_complete_at(now))
            })
            .map(|s| s.positions(now))
            .unwrap_or_default();
        pages.retain(|(_, x)| x.abs() < 1.);
        if pages.is_empty() {
            pages.push((old, 0.));
        }
        // Reversing to a visible page keeps its exact position. Otherwise
        // append the new page just outside the leading edge of the strip.
        let direction = if to < from { -1. } else { 1. };
        let start = if let Some((_, x)) = pages.iter().find(|(id, _)| *id == new) {
            *x
        } else {
            let edge = pages
                .iter()
                .map(|(_, x)| x * direction)
                .fold(0_f64, f64::max);
            let x = direction * (edge + 1.);
            pages.push((new, x));
            x
        };
        let travel = AnimTrack::settled(0_f32);
        let curve = CubicBezier::from_name_or_map(&cfg.workspace.curve, &cfg.curves);

        *current = Some(Self {
            pages,
            destination: new,
            travel,
            pending: Some((-start as f32, duration, curve)),
        });
    }

    pub fn sample(current: &mut Option<Self>, now: Duration, width: f64) -> SlideFrame {
        let mut frame = SlideFrame::default();
        let Some(slide) = current else {
            return frame;
        };
        if let Some((target, duration, curve)) = slide.pending.take() {
            slide.travel.retarget(target, now, duration, curve);
        }
        if slide.travel.is_complete_at(now) {
            *current = None;
            return frame;
        }
        for (id, x) in slide.positions(now) {
            if id == slide.destination {
                frame.incoming = x * width;
            } else if x.abs() < 1. {
                frame.outgoing.push((id, x * width));
            }
        }
        frame
    }
}

impl CoreState {
    /// Observe the layout result for every dispatch path, including focus
    /// changes that switch workspaces without an explicit SwitchWorkspace op.
    pub fn sync_workspace_slides(&mut self) {
        let now = self.clock.animation_now();
        let mut sticky = SmallVec::<[(WindowId, WorkspaceId); 4]>::new();
        for (&id, mon) in &self.layout.monitors {
            let ws = mon.active_workspace;
            let Some(WorkspaceKind::Regular(number)) =
                self.layout.workspaces.get(ws).map(|w| &w.kind)
            else {
                continue;
            };
            let next = (ws, *number);
            let Some(prev) = self.workspace_modes.displayed.insert(id, next) else {
                continue;
            };
            if prev == next {
                continue;
            }
            if let Some(rt) = self.outputs.get_mut(id) {
                WorkspaceSlide::switch(
                    &mut rt.workspace_anim,
                    prev,
                    next,
                    now,
                    &self.config.animations,
                );
            }
            // Older configs label Settings and Soopy as popups. Fixed-size
            // hints can also promote an app to Popup after its first commit.
            for (wid, win) in &self.windows {
                if win.is_mapped
                    && !crate::protocols::xdg::workspace_picker(&win.app_id)
                    && !crate::protocols::xdg::is_monitor(&win.app_id)
                    && (win.sticky
                        || (win.tier == WindowTier::Popup
                            && win.parent.is_none()
                            && !matches!(
                                win.app_id.as_str(),
                                "soopr-settings" | "soopy" | "soopr-files" | "org.soopr.files"
                            )))
                    && !self.minimized.contains_key(&wid)
                    && self.layout.window_workspace(&wid) == Some(prev.0)
                {
                    sticky.push((wid, ws));
                }
            }
        }
        for (window, destination) in sticky {
            self.apply_preserving_fullscreen(LayoutOp::MoveWindowToWorkspace {
                window,
                target: WorkspaceTarget::Id(destination),
                follow: false,
            });
            self.keep_floating_on_destination(window, destination);
        }
    }

    // A manual floating placement follows the user across workspace modes.
    fn keep_floating_on_destination(&mut self, window: WindowId, destination: WorkspaceId) {
        let mode = self.workspace_mode(destination);
        if self.layout.window_placement(&window) == Some(WindowPlacement::Floating)
            && let Some(win) = self.windows.get_mut(window)
            && win.tier == WindowTier::Workspace
        {
            win.workspace = Some(destination);
            win.applied_workspace_mode = Some(mode);
            self.ipc.mark_window_changed(window);
        }
    }

    /// Both mapping and moving a window can evict the destination's fullscreen
    /// entry. Preserve it unless the new window itself requested fullscreen.
    pub fn apply_preserving_fullscreen(&mut self, op: LayoutOp<WindowId>) {
        let destination = match &op {
            LayoutOp::InsertTiled {
                window,
                target_ws: Some(ws),
                ..
            }
            | LayoutOp::InsertFloating {
                window,
                target_ws: Some(ws),
                ..
            } => Some((*window, *ws)),
            LayoutOp::MoveWindowToWorkspace { window, target, .. }
                if !matches!(
                    self.layout.window_placement(window),
                    Some(WindowPlacement::Fullscreen { .. })
                ) =>
            {
                Some((*window, self.layout.ensure_workspace_target(target)))
            }
            _ => None,
        };
        let previous = destination.and_then(|(inserted, ws)| {
            let fs = self.layout.workspaces.get(ws)?.fullscreen.as_ref()?;
            Some((fs.window, inserted))
        });
        self.layout.apply(op);
        let Some((fullscreen, inserted)) = previous else {
            return;
        };
        if !matches!(
            self.layout.window_placement(&fullscreen),
            Some(WindowPlacement::Fullscreen { .. })
        ) {
            self.layout.apply(LayoutOp::SetMode {
                window: fullscreen,
                mode: TargetMode::Fullscreen,
            });
        }
        if self
            .windows
            .get(inserted)
            .is_some_and(WindowCore::is_overlay)
            || is_dialog_of(inserted, fullscreen, self.windows.len(), &|id| {
                metadata(&self.windows, id)
            })
        {
            self.layout
                .apply(LayoutOp::FocusWindow { window: inserted });
        }
    }

    /// Detach from both scene passes without unmapping the Wayland toplevel.
    fn detach_for_minimize(&mut self, id: WindowId) -> Result<Option<LogicalRect>, String> {
        let ws_id = self
            .layout
            .window_workspace(&id)
            .ok_or("window is not placed")?;
        let ws = self
            .layout
            .workspaces
            .get(ws_id)
            .ok_or("workspace is gone")?;
        let info = ws
            .elements
            .get(&id)
            .copied()
            .ok_or("window is not mapped")?;
        let rect = ws
            .floating
            .entries()
            .iter()
            .find(|e| e.window == id)
            .map(|entry| entry.raw_local_rect);
        let refocus = self.layout.focused_window() == Some(id);
        self.layout.apply(LayoutOp::RemoveWindow { window: id });
        self.minimized.insert(
            id,
            MinimizedWindow {
                info,
                origin: ws_id,
                floating: rect.map(|r| (self.workspace_mode(ws_id), r)),
            },
        );
        self.ipc.pending.minimized_dirty = true;
        if refocus && let Some(output) = workspace_output(&self.layout, ws_id) {
            let mut visible = self.layout.visible_windows_for_output(output);
            let tiers = prepare_scene(&self.layout, &self.windows, &mut visible);
            if let Some(next) = tiers
                .overlays
                .iter()
                .chain(tiers.popups.iter())
                .chain(tiers.workspace)
                .find(|item| self.layout.window_workspace(&item.window) == Some(ws_id))
            {
                self.layout.apply(LayoutOp::FocusWindow {
                    window: next.window,
                });
            }
        }
        Ok(rect)
    }

    pub fn forget_minimized(&mut self, id: WindowId) {
        if self.minimized.shift_remove(&id).is_some() {
            self.ipc.pending.minimized_dirty = true;
        }
    }

    fn reinsert_minimized(
        &mut self,
        id: WindowId,
        tier: WindowTier,
        saved: Option<LogicalRect>,
    ) -> Result<(), String> {
        let MinimizedWindow {
            info,
            origin,
            floating,
        } = self
            .minimized
            .get(&id)
            .copied()
            .ok_or("window is not minimized")?;
        let picker = self
            .windows
            .get(id)
            .is_some_and(|w| crate::protocols::xdg::workspace_picker(&w.app_id));
        let destination = floating
            .map(|_| origin)
            .filter(|ws| picker && self.layout.workspaces.contains_key(*ws))
            .or_else(|| self.active_workspace_id())
            .ok_or("no active workspace")?;
        let mode = self.workspace_mode(destination);
        let target_ws = Some(destination);
        let original =
            floating.filter(|(previous, _)| origin == destination && (picker || *previous == mode));
        let op =
            if original.is_some() || tier == WindowTier::Popup || mode == WorkspaceMode::Floating {
                let restored = original.map(|(_, rect)| rect).or(saved).map(|mut rect| {
                    if let Some(mon) = workspace_output(&self.layout, destination)
                        .and_then(|out| self.layout.monitors.get(&out))
                    {
                        rect.x += mon.logical_rect.x;
                        rect.y += mon.logical_rect.y;
                    }
                    rect
                });
                let rect = restored.or_else(|| {
                    let ws = self.layout.workspaces.get(destination)?;
                    let index = ws
                        .floating
                        .entries()
                        .iter()
                        .filter(|e| self.is_workspace_window(e.window))
                        .count();
                    self.cascade_rect(destination, index)
                });
                LayoutOp::InsertFloating {
                    window: id,
                    info,
                    target_ws,
                    rect,
                    center: false,
                }
            } else {
                LayoutOp::InsertTiled {
                    window: id,
                    info,
                    target_ws,
                }
            };
        // An explicit restore must expose the target even over an unrelated fullscreen client.
        self.layout.apply(op);
        if original.is_some() {
            self.keep_floating_on_destination(id, destination);
        }
        self.layout.apply(LayoutOp::FocusWindow { window: id });
        self.forget_minimized(id);
        Ok(())
    }

    pub fn is_workspace_window(&self, id: WindowId) -> bool {
        self.windows
            .get(id)
            .is_some_and(|win| win.tier == WindowTier::Workspace)
    }

    pub fn active_workspace_id(&self) -> Option<WorkspaceId> {
        self.layout.active_special_workspace.or_else(|| {
            self.layout
                .focused_output
                .and_then(|out| self.layout.monitors.get(&out))
                .or_else(|| self.layout.monitors.values().next())
                .map(|mon| mon.active_workspace)
        })
    }

    pub fn default_workspace_mode(&self) -> WorkspaceMode {
        match self.config.workspace.default_mode.as_str() {
            "tiling" => WorkspaceMode::Tiling,
            _ => WorkspaceMode::Floating,
        }
    }

    pub fn workspace_override(&self, id: WorkspaceId) -> Option<WorkspaceMode> {
        self.workspace_modes
            .entries
            .get(id)
            .and_then(|ws| ws.mode_override)
    }

    pub fn workspace_mode(&self, id: WorkspaceId) -> WorkspaceMode {
        self.workspace_override(id)
            .unwrap_or_else(|| self.default_workspace_mode())
    }

    pub fn resolve_workspace_id(&self, raw: Option<u64>) -> Result<WorkspaceId, String> {
        let Some(id) = raw else {
            return self
                .active_workspace_id()
                .ok_or_else(|| "no active workspace".into());
        };
        // Accept the displayed workspace number and the stable IPC id.
        u8::try_from(id)
            .ok()
            .and_then(|num| self.layout.numbered_workspaces.get(&num).copied())
            .or_else(|| {
                self.layout
                    .workspaces
                    .keys()
                    .find(|key| key.data().as_ffi() == id)
            })
            .ok_or_else(|| format!("workspace {id} is not open"))
    }

    pub fn cascade_rect(&self, ws_id: WorkspaceId, index: usize) -> Option<LogicalRect> {
        let visible = workspace_output(&self.layout, ws_id);
        let output = visible.or(self.layout.focused_output)?;
        let mut area = self.layout.output_working_area(output)?;
        // Detached workspaces use output-local coordinates, even when the
        // focused monitor used for sizing has a nonzero desktop origin.
        if visible.is_none() {
            let bounds = self.layout.monitors.get(&output)?.logical_rect;
            area.x -= bounds.x;
            area.y -= bounds.y;
        }
        let step = (area.width.min(area.height) * 0.06).min(28.0);
        let offset = match index % 5 {
            1 => step,
            2 => 2.0 * step,
            3 => -2.0 * step,
            4 => -step,
            _ => 0.0,
        };
        Some(LogicalRect::new(
            area.x + area.width * 0.14 + offset,
            area.y + area.height * 0.14 + offset,
            area.width * 0.72,
            area.height * 0.72,
        ))
    }

    /// Also handles windows moved between workspaces, hidden workspaces and
    /// leaving fullscreen after a mode switch. Keep manual placements until
    /// the next workspace transition.
    pub fn sync_workspace_modes(&mut self, tracked: &[WindowId]) {
        self.workspace_modes
            .entries
            .retain(|id, _| self.layout.workspaces.contains_key(id));
        for id in self.layout.workspaces.keys() {
            if !self.workspace_modes.entries.contains_key(id) {
                self.workspace_modes
                    .entries
                    .insert(id, WorkspaceState::default());
            }
        }
        for &id in tracked {
            let Some(win) = self.windows.get(id) else {
                continue;
            };
            if !win.is_mapped || self.minimized.contains_key(&id) {
                continue;
            }
            // Refit on changes to output, scale or layer reservations without
            // resizing again on every focus change.
            if let Some(target) = win.snap
                && self.layout.window_placement(&id) == Some(WindowPlacement::Floating)
                && let Some(output) = self
                    .layout
                    .window_workspace(&id)
                    .and_then(|ws| workspace_output(&self.layout, ws))
                && let Some(rect) = self.snap_rect(id, output, target)
                && (win.render_rect != rect || win.workspace.is_none())
            {
                resize_floating(&mut self.layout, id, rect);
            }
            if win.tier == WindowTier::Popup || crate::protocols::xdg::workspace_picker(&win.app_id)
            {
                if !matches!(
                    self.layout.window_placement(&id),
                    Some(WindowPlacement::Floating)
                ) {
                    self.layout.apply(LayoutOp::SetMode {
                        window: id,
                        mode: TargetMode::Floating,
                    });
                }
                continue;
            }
            let Some(ws_id) = self.layout.window_workspace(&id) else {
                continue;
            };
            let mode = self.workspace_mode(ws_id);
            let Some(placement) = self.layout.window_placement(&id) else {
                continue;
            };
            if matches!(placement, WindowPlacement::Fullscreen { .. }) {
                continue;
            }
            let just_restored = matches!(win.mode, WindowMode::Fullscreen { .. });
            if win.applied_workspace_mode == Some(mode)
                && win.workspace == Some(ws_id)
                && !just_restored
            {
                continue;
            }
            let fallback = if mode == WorkspaceMode::Floating && win.saved_floating_rect.is_none() {
                let index = self.layout.workspaces.get(ws_id).map_or(0, |ws| {
                    ws.floating
                        .entries()
                        .iter()
                        .filter(|entry| self.is_workspace_window(entry.window))
                        .count()
                });
                self.cascade_rect(ws_id, index)
            } else {
                None
            };
            if let Some(win) = self.windows.get_mut(id) {
                let before_maximize = win.saved_floating_rect.filter(|_| win.snap.is_some());
                apply_window_mode(
                    &mut self.layout,
                    id,
                    win.tier,
                    mode,
                    &mut win.saved_floating_rect,
                    fallback,
                );
                if mode == WorkspaceMode::Tiling && win.snap.is_some() {
                    win.saved_floating_rect = before_maximize;
                    win.is_maximized = false;
                    win.restore_tiled = false;
                    win.snap = None;
                }
                win.applied_workspace_mode = Some(mode);
            }
        }
        // Focus navigation and activation requests must not target an occluded client.
        for (_, ws) in &mut self.layout.workspaces {
            if let Some(fs) = ws.fullscreen.as_ref()
                && !ws.focused_window.is_some_and(|focused| {
                    focused == fs.window
                        || is_dialog_of(focused, fs.window, self.windows.len(), &|id| {
                            metadata(&self.windows, id)
                        })
                })
            {
                ws.focused_window = Some(fs.window);
            }
        }
    }
}

fn resize_floating(layout: &mut Layout<WindowId>, window: WindowId, rect: LogicalRect) {
    // Reuse pointer resize constraints and fractional snapping.
    layout.apply(LayoutOp::ResizeFloating {
        window,
        initial_rect: rect,
        edges: ResizeEdge::BottomRight,
        dx: 0.,
        dy: 0.,
    });
}

impl State {
    pub(crate) fn set_floating_maximized(&mut self, id: WindowId, maximize: bool) -> bool {
        if maximize {
            if self.core.windows.get(id).is_some_and(|w| w.is_maximized) {
                return false;
            }
            // A tiled Settings window exposes the same maximize control as
            // a float. Remember to put it back in the tiling layout on restore.
            let tiled = self.core.layout.window_placement(&id) == Some(WindowPlacement::Tiled)
                && self
                    .core
                    .windows
                    .get(id)
                    .is_some_and(|w| w.app_id == "soopr-settings");
            if tiled {
                self.core.layout.apply(LayoutOp::SetMode {
                    window: id,
                    mode: TargetMode::Floating,
                });
            }
            let placed = self.place_floating(id, soopr_ipc::SnapTarget::Top).is_ok();
            if tiled && !placed {
                self.core.layout.apply(LayoutOp::SetMode {
                    window: id,
                    mode: TargetMode::Tiled,
                });
            }
            if let Some(win) = self.core.windows.get_mut(id) {
                win.restore_tiled = tiled && placed;
            }
            placed
        } else if self.core.windows.get(id).is_some_and(|w| w.is_maximized) {
            self.restore_snap(id, None)
        } else {
            false
        }
    }

    pub fn toggle_window_flag(&mut self, sticky: bool) -> Result<(), String> {
        let id = self.core.focused_window.ok_or("no focused window")?;
        self.toggle_window_flag_for(id, sticky)
    }

    pub fn toggle_window_flag_for(&mut self, id: WindowId, sticky: bool) -> Result<(), String> {
        let win = self.core.windows.get_mut(id).ok_or("missing window")?;
        if sticky {
            if crate::protocols::xdg::workspace_picker(&win.app_id)
                || crate::protocols::xdg::is_monitor(&win.app_id)
            {
                return Err("this window cannot be pinned".into());
            }
            win.sticky = !win.sticky;
        } else {
            win.always_on_top = !win.always_on_top;
        }
        self.core.ipc.mark_window_changed(id);
        self.schedule_all_outputs_redraw();
        self.refresh_pointer_target();
        Ok(())
    }

    pub fn toggle_window_floating(&mut self, id: WindowId) {
        if !self.core.is_workspace_window(id) {
            return;
        }
        if let Some(win) = self.core.windows.get_mut(id)
            && let Some(ws) = self
                .core
                .layout
                .window_workspace(&id)
                .and_then(|ws| self.core.layout.workspaces.get(ws))
            && let Some(entry) = ws.floating.entries().iter().find(|e| e.window == id)
        {
            if win.snap.is_none() {
                win.saved_floating_rect = Some(entry.raw_local_rect);
            }
            win.is_maximized = false;
            win.restore_tiled = false;
            win.snap = None;
        }
        self.core.layout.apply(LayoutOp::SetMode {
            window: id,
            mode: TargetMode::ToggleFloating,
        });
        self.sync_layout_and_focus();
        self.refresh_pointer_target();
    }

    pub fn minimize_window(&mut self, id: WindowId) -> Result<(), String> {
        if !self.core.windows.get(id).is_some_and(|win| win.is_mapped) {
            return Err("window is not mapped".into());
        }
        let saved = self.core.detach_for_minimize(id)?;
        if let Some(win) = self.core.windows.get_mut(id) {
            if win.snap.is_none() {
                win.saved_floating_rect = saved.or(win.saved_floating_rect);
            }
            win.is_dragging = false;
            win.is_resizing = false;
            win.toplevel.with_pending_state(|state| {
                use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
                state.states.unset(State::Activated);
                state.states.unset(State::Resizing);
            });
            let _ = win.toplevel.send_pending_configure();
        }
        if let Some(win) = self.core.windows.get(id) {
            self.cleanup_window_visuals_and_spawn_closing(
                id,
                true,
                win.render_rect,
                win.mode,
                win.workspace,
            );
        }
        self.core.ipc.mark_workspaces_dirty();
        self.sync_layout_and_focus();
        self.refresh_pointer_target();
        Ok(())
    }

    pub fn restore_minimized(&mut self, id: WindowId) -> Result<(), String> {
        let win = self.core.windows.get(id).ok_or("window is gone")?;
        self.core
            .reinsert_minimized(id, win.tier, win.saved_floating_rect)?;
        if self.core.layout.window_placement(&id) != Some(WindowPlacement::Floating)
            && let Some(win) = self.core.windows.get_mut(id)
        {
            win.is_maximized = false;
            win.restore_tiled = false;
            win.snap = None;
        }
        self.core.focused_on_demand_layer = None;
        self.core.ipc.mark_workspaces_dirty();
        self.core.clock.sync_live();
        let now = self.core.clock.animation_now();
        // Restore before the snapshot expires: replace it with the live client
        // at exactly the sampled position and opacity, then retarget in sync.
        if let Some(index) = self
            .core
            .closing_windows
            .iter()
            .position(|c| c.frame.window == Some(id))
        {
            let mut closing = self.core.closing_windows.remove(index);
            self.core.arm_close_cleanup();
            if !closing.track.is_complete_at(now) {
                let (rect, alpha) = closing.track.tick(now);
                let theme = &self.core.theme_anim;
                self.core.anim_tracks.insert(
                    id,
                    soopr_core::animation::WindowAnimTrack::settled(
                        rect,
                        alpha,
                        theme.active_border_start.value_at(now),
                        theme.active_border_end.value_at(now),
                    ),
                );
                self.core.window_visuals.insert(
                    id,
                    crate::state::WindowVisualState {
                        opening_started: true,
                        last_snapshot: Some((closing.frame.context_id, closing.frame.snapshot)),
                        ..Default::default()
                    },
                );
            }
        }
        self.sync_layout_and_focus();
        self.refresh_pointer_target();
        Ok(())
    }

    pub fn set_workspace_mode(&mut self, id: WorkspaceId, mode_override: Option<WorkspaceMode>) {
        self.sync_mode_osd();
        let previous = self.core.workspace_mode(id);
        self.core
            .workspace_modes
            .entries
            .insert(id, WorkspaceState { mode_override });
        self.core.workspace_modes.refresh_pending = true;
        self.core.ipc.mark_workspaces_dirty();
        if previous != self.core.workspace_mode(id) {
            self.mark_full_redraw();
            self.sync_layout_and_focus();
            self.refresh_pointer_target();
        }
    }
}

fn workspace_output(layout: &Layout<WindowId>, ws: WorkspaceId) -> Option<OutputId> {
    if layout.active_special_workspace == Some(ws) {
        layout.focused_output
    } else {
        layout
            .monitors
            .iter()
            .find_map(|(&id, m)| (m.active_workspace == ws).then_some(id))
    }
}

fn apply_window_mode(
    layout: &mut Layout<WindowId>,
    window: WindowId,
    tier: WindowTier,
    mode: WorkspaceMode,
    saved_floating_rect: &mut Option<LogicalRect>,
    fallback: Option<LogicalRect>,
) {
    if tier == WindowTier::Popup {
        return;
    }
    let Some(ws_id) = layout.window_workspace(&window) else {
        return;
    };
    let Some(ws) = layout.workspaces.get(ws_id) else {
        return;
    };
    let focus = ws.focused_window;
    match (layout.window_placement(&window), mode) {
        (Some(WindowPlacement::Floating), WorkspaceMode::Tiling) => {
            *saved_floating_rect = ws
                .floating
                .entries()
                .iter()
                .find(|e| e.window == window)
                .map(|e| e.raw_local_rect);
            layout.apply(LayoutOp::SetMode {
                window,
                mode: TargetMode::Tiled,
            });
        }
        (Some(WindowPlacement::Tiled), WorkspaceMode::Floating) => {
            layout.apply(LayoutOp::SetMode {
                window,
                mode: TargetMode::Floating,
            });
            let restored = saved_floating_rect.map(|mut rect| {
                if let Some(mon) =
                    workspace_output(layout, ws_id).and_then(|id| layout.monitors.get(&id))
                {
                    rect.x += mon.logical_rect.x;
                    rect.y += mon.logical_rect.y;
                }
                rect
            });
            if let Some(rect) = restored.or(fallback) {
                resize_floating(layout, window, rect);
            }
        }
        _ => return,
    }
    if let Some(ws) = layout.workspaces.get_mut(ws_id) {
        ws.focused_window = focus;
    }
}

type Hierarchy = (WindowTier, Option<WindowId>);

fn metadata(windows: &SlotMap<WindowId, WindowCore>, id: WindowId) -> Option<Hierarchy> {
    windows
        .get(id)
        .filter(|w| w.is_mapped)
        .map(|w| (w.tier, w.parent))
}

fn is_dialog_of(
    mut id: WindowId,
    root: WindowId,
    limit: usize,
    lookup: &impl Fn(WindowId) -> Option<Hierarchy>,
) -> bool {
    // Bound the walk even if a client supplies a cycle of transient parents.
    for _ in 0..limit {
        let Some((WindowTier::Popup, Some(parent))) = lookup(id) else {
            return false;
        };
        if parent == root {
            return true;
        }
        id = parent;
    }
    false
}

/// Both input and rendering consume these same two front-to-back passes.
pub struct SceneTiers<'a> {
    pub overlays: &'a [PositionedWindow<WindowId>],
    pub popups: &'a [PositionedWindow<WindowId>],
    pub workspace: &'a [PositionedWindow<WindowId>],
}

pub fn prepare_scene<'a>(
    layout: &Layout<WindowId>,
    windows: &SlotMap<WindowId, WindowCore>,
    visible: &'a mut Vec<PositionedWindow<WindowId>>,
) -> SceneTiers<'a> {
    // An output overlay is also visible above an existing fullscreen client.
    let fullscreen = visible
        .iter()
        .find(|item| matches!(item.placement, WindowPlacement::Fullscreen { .. }))
        .map(|item| item.window);
    let count = stack_windows(layout, visible, |id| {
        let (tier, parent) = metadata(windows, id)?;
        Some((
            tier,
            if windows.get(id).is_some_and(WindowCore::is_overlay) {
                fullscreen
            } else {
                parent
            },
        ))
    });
    // Match the post-layout position sent to the client for both rendering and hit testing.
    for item in visible.iter_mut() {
        if item.placement == WindowPlacement::Floating
            && let Some(win) = windows.get(item.window)
            && (win.top_anchor.is_some()
                || win.is_overlay()
                || crate::protocols::xdg::is_search_panel(&win.app_id))
        {
            item.render_rect = win.render_rect;
            item.configure_size = (
                win.render_rect.width.round() as i32,
                win.render_rect.height.round() as i32,
            );
        }
    }
    let (popups, workspace) = visible.split_at_mut_checked(count).unwrap_or_default();
    // Stable sorting keeps the existing raise order within each band. Both
    // input and rendering consume these same front-to-back slices.
    for group in [&mut *workspace, &mut *popups] {
        group.sort_by_key(|item| !windows.get(item.window).is_some_and(|w| w.always_on_top));
    }
    let is_overlay = |item: &PositionedWindow<WindowId>| {
        let mut id = item.window;
        for _ in 0..windows.len() {
            let Some(win) = windows.get(id) else { break };
            if win.is_overlay() {
                return true;
            }
            let Some(parent) = win.parent else { break };
            id = parent;
        }
        false
    };
    let n = popups.iter().filter(|item| is_overlay(item)).count();
    if n > 0 {
        popups.sort_by_key(|item| !is_overlay(item));
    }
    let (overlays, popups) = popups.split_at_checked(n).unwrap_or_default();
    SceneTiers {
        overlays,
        popups,
        workspace,
    }
}

fn stack_windows(
    layout: &Layout<WindowId>,
    visible: &mut Vec<PositionedWindow<WindowId>>,
    lookup: impl Fn(WindowId) -> Option<Hierarchy>,
) -> usize {
    if let Some(fullscreen) = visible
        .iter()
        .find(|item| matches!(item.placement, WindowPlacement::Fullscreen { .. }))
        .map(|item| item.window)
    {
        visible.retain(|item| item.window == fullscreen);
        // The layout suppresses every other window under fullscreen. Recover
        // only actual transient descendants, using their snapped floating geometry.
        if let Some(ws) = layout
            .window_workspace(&fullscreen)
            .and_then(|id| layout.workspaces.get(id))
        {
            let special = ws.kind.is_special();
            for entry in ws.floating.entries().iter().rev() {
                if !is_dialog_of(entry.window, fullscreen, ws.elements.len(), &lookup) {
                    continue;
                }
                let rect = entry.snapped_rect;
                visible.push(PositionedWindow {
                    window: entry.window,
                    render_rect: rect,
                    configure_size: (rect.width.round() as i32, rect.height.round() as i32),
                    placement: WindowPlacement::Floating,
                    is_focused: ws.focused_window == Some(entry.window),
                    is_in_special_workspace: special,
                    is_fullscreen_direct_scanout_candidate: false,
                });
            }
        }
        if visible.len() > 1 {
            if let Some(fs) = visible.first_mut() {
                fs.is_fullscreen_direct_scanout_candidate = false;
            }
            visible.rotate_left(1);
        }
        return visible.len().saturating_sub(1);
    }
    let is_popup = |item: &PositionedWindow<WindowId>| {
        matches!(lookup(item.window), Some((WindowTier::Popup, _)))
    };
    // Keep the common case allocation-free, preserving raise order within each tier.
    let mut count = 0;
    let mut mixed = false;
    for (index, item) in visible.iter().enumerate() {
        if is_popup(item) {
            mixed |= index != count;
            count += 1;
        }
    }
    if mixed {
        visible.sort_by_key(|item| !is_popup(item));
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use soopr_core::{geometry::OutputScale, layout::ElementInfo};

    #[test]
    fn horizontal_slide_retargets_continuously_and_returns_to_idle() -> Result<(), String> {
        let mut ids = SlotMap::<WorkspaceId, ()>::with_key();
        let (a, b, c) = (
            (ids.insert(()), 1),
            (ids.insert(()), 2),
            (ids.insert(()), 3),
        );
        let mut cfg = soopr_config::schema::AnimationsConfig::default();
        let duration = Duration::from_millis(u64::from(cfg.workspace.duration_ms));
        let mut slide = None;
        assert_eq!(duration, Duration::from_millis(360));
        assert_eq!(
            cfg.curves.get("workspace-slide"),
            Some(&[0.25, 0.9, 0.30, 1.])
        );
        let start = Duration::from_secs(1);
        WorkspaceSlide::switch(&mut slide, a, b, Duration::ZERO, &cfg);
        let first = WorkspaceSlide::sample(&mut slide, start, 1200.);
        assert_eq!(first.incoming, 1200.);
        assert_eq!(first.outgoing.first(), Some(&(a.0, 0.)));
        let interrupt = start + duration / 4;
        let before = WorkspaceSlide::sample(&mut slide, interrupt, 1200.);
        assert!(before.incoming > 0. && before.incoming < 600.);
        WorkspaceSlide::switch(&mut slide, b, c, interrupt, &cfg);
        let after = WorkspaceSlide::sample(&mut slide, interrupt, 1200.);
        assert_eq!(before.outgoing.first(), after.outgoing.first());
        assert_eq!(after.outgoing.last(), Some(&(b.0, before.incoming)));
        assert!((after.incoming - before.incoming - 1200.).abs() < 0.001);
        WorkspaceSlide::switch(&mut slide, c, a, interrupt, &cfg);
        let reverse = WorkspaceSlide::sample(&mut slide, interrupt, 1200.);
        assert_eq!(
            reverse.incoming,
            before.outgoing.first().ok_or("missing page")?.1
        );
        let end = WorkspaceSlide::sample(&mut slide, interrupt + duration, 1200.);
        assert!(slide.is_none() && end.outgoing.is_empty() && end.incoming == 0.);
        WorkspaceSlide::switch(&mut slide, c, b, start, &cfg);
        let reverse = WorkspaceSlide::sample(&mut slide, start, 1200.);
        assert_eq!(reverse.incoming, -1200.);
        cfg.enabled = false;
        WorkspaceSlide::switch(&mut slide, b, a, interrupt, &cfg);
        assert!(slide.is_none());
        Ok(())
    }

    fn setup() -> (Layout<WindowId>, OutputId, SlotMap<WindowId, ()>) {
        let mut layout = Layout::new(soopr_config::SooprConfig::default().to_layout_params());
        let id = SlotMap::<OutputId, ()>::with_key().insert(());
        layout.apply(LayoutOp::AddOutput {
            id,
            logical_rect: LogicalRect::new(1200., 30., 1000., 800.),
            scale: OutputScale::new(1.),
        });
        (layout, id, SlotMap::with_key())
    }

    fn insert(layout: &mut Layout<WindowId>, window: WindowId, rect: LogicalRect) {
        layout.apply(LayoutOp::InsertFloating {
            window,
            info: ElementInfo::default(),
            rect: Some(rect),
            center: false,
            target_ws: None,
        });
    }

    #[test]
    fn minimize_on_one_restore_on_two_uses_destination_tier_and_geometry() -> Result<(), String> {
        for (tier, mode, placement) in [
            (
                WindowTier::Workspace,
                WorkspaceMode::Tiling,
                WindowPlacement::Tiled,
            ),
            (
                WindowTier::Workspace,
                WorkspaceMode::Floating,
                WindowPlacement::Floating,
            ),
            (
                WindowTier::Popup,
                WorkspaceMode::Tiling,
                WindowPlacement::Floating,
            ),
            (
                WindowTier::Popup,
                WorkspaceMode::Floating,
                WindowPlacement::Floating,
            ),
        ] {
            let (_events, _display, mut state) = State::new_headless_for_test()?;
            let (layout, output, mut ids) = setup();
            let core = &mut state.core;
            core.layout = layout;
            let one = core.resolve_workspace_id(None)?;
            let other = ids.insert(());
            let app = ids.insert(());
            let rect = LogicalRect::new(1240., 80., 320., 220.);
            insert(&mut core.layout, other, rect);
            insert(&mut core.layout, app, rect);
            let saved = core.detach_for_minimize(app)?;
            assert_eq!(saved, Some(LogicalRect::new(40., 50., 320., 220.)));
            assert_eq!(core.layout.window_workspace(&app), None);
            assert_eq!(core.layout.focused_window(), Some(other));
            assert_eq!(core.layout.visible_windows_for_output(output).len(), 1);
            assert!(core.detach_for_minimize(app).is_err());
            core.layout.apply(LayoutOp::SwitchWorkspace {
                output: Some(output),
                index: 2,
            });
            let two = core.resolve_workspace_id(None)?;
            assert_ne!(one, two);
            core.workspace_modes.entries.insert(
                two,
                WorkspaceState {
                    mode_override: Some(mode),
                },
            );
            core.reinsert_minimized(app, tier, saved)?;
            assert!(core.minimized.is_empty());
            assert_eq!(core.layout.window_workspace(&app), Some(two));
            assert_eq!(core.layout.focused_window(), Some(app));
            let visible = core.layout.visible_windows_for_output(output);
            let restored = visible.first().ok_or("not visible after restore")?;
            assert_eq!(restored.placement, placement);
            if placement == WindowPlacement::Floating {
                assert_eq!(restored.render_rect, rect);
            }
        }
        Ok(())
    }

    #[test]
    fn minimize_reflows_tiles_and_restores_without_saved_rect() -> Result<(), String> {
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let (layout, output, mut ids) = setup();
        let core = &mut state.core;
        core.layout = layout;
        let one = core.resolve_workspace_id(None)?;
        let first = ids.insert(());
        let second = ids.insert(());
        for window in [first, second] {
            core.layout.apply(LayoutOp::InsertTiled {
                window,
                info: ElementInfo::default(),
                target_ws: Some(one),
            });
        }
        let area = |core: &CoreState| {
            core.layout
                .visible_windows_for_output(output)
                .iter()
                .find(|item| item.window == first)
                .map(|item| item.render_rect.width * item.render_rect.height)
                .ok_or("missing first tile")
        };
        let before = area(core)?;
        assert_eq!(core.detach_for_minimize(second)?, None);
        assert!(area(core)? > before);
        core.layout.apply(LayoutOp::SwitchWorkspace {
            output: Some(output),
            index: 2,
        });
        let two = core.resolve_workspace_id(None)?;
        core.workspace_modes.entries.insert(
            two,
            WorkspaceState {
                mode_override: Some(WorkspaceMode::Floating),
            },
        );
        let expected = core.cascade_rect(two, 0).ok_or("missing cascade")?;
        core.reinsert_minimized(second, WindowTier::Workspace, None)?;
        let visible = core.layout.visible_windows_for_output(output);
        let rect = visible
            .first()
            .ok_or("missing restored window")?
            .render_rect;
        assert!((rect.x - expected.x).abs() <= 1. && (rect.y - expected.y).abs() <= 1.);
        Ok(())
    }

    #[test]
    fn round_trip_preserves_floating_geometry_and_does_not_tile_popups() -> Result<(), String> {
        let (mut layout, output, mut ids) = setup();
        let app = ids.insert(());
        let popup = ids.insert(());
        let rect = LogicalRect::new(1240., 80., 320., 220.);
        let dialog = LogicalRect::new(1500., 240., 260., 160.);
        insert(&mut layout, app, rect);
        insert(&mut layout, popup, dialog);
        let mut saved = None;
        let mut popup_saved = None;
        for mode in [WorkspaceMode::Tiling, WorkspaceMode::Floating] {
            apply_window_mode(
                &mut layout,
                app,
                WindowTier::Workspace,
                mode,
                &mut saved,
                None,
            );
            apply_window_mode(
                &mut layout,
                popup,
                WindowTier::Popup,
                mode,
                &mut popup_saved,
                None,
            );
            let visible = layout.visible_windows_for_output(output);
            let item = |id| {
                visible
                    .iter()
                    .find(|item| item.window == id)
                    .ok_or("missing window")
            };
            assert_eq!(item(popup)?.placement, WindowPlacement::Floating);
            assert_eq!(item(popup)?.render_rect, dialog);
            assert_eq!(popup_saved, None);
            assert_eq!(saved, Some(LogicalRect::new(40., 50., 320., 220.)));
            assert_eq!(layout.focused_window(), Some(popup));
            if mode == WorkspaceMode::Tiling {
                assert_eq!(item(app)?.placement, WindowPlacement::Tiled);
            } else {
                assert_eq!(item(app)?.render_rect, rect);
            }
        }
        Ok(())
    }

    #[test]
    fn hidden_workspace_restores_geometry_without_switching_focus() -> Result<(), String> {
        let (mut layout, output, mut ids) = setup();
        let app = ids.insert(());
        let rect = LogicalRect::new(1240., 80., 320., 220.);
        insert(&mut layout, app, rect);
        let original = layout.window_workspace(&app).ok_or("missing workspace")?;
        let mut saved = None;
        apply_window_mode(
            &mut layout,
            app,
            WindowTier::Workspace,
            WorkspaceMode::Tiling,
            &mut saved,
            None,
        );
        layout.apply(LayoutOp::SwitchWorkspace {
            output: Some(output),
            index: 2,
        });
        let other = ids.insert(());
        insert(&mut layout, other, rect);
        for mode in [WorkspaceMode::Floating, WorkspaceMode::Tiling] {
            apply_window_mode(
                &mut layout,
                app,
                WindowTier::Workspace,
                mode,
                &mut saved,
                None,
            );
            assert_eq!(layout.focused_window(), Some(other));
            assert_eq!(layout.window_workspace(&app), Some(original));
        }
        assert_eq!(saved, Some(LogicalRect::new(40., 50., 320., 220.)));
        layout.apply(LayoutOp::SwitchWorkspace {
            output: Some(output),
            index: 1,
        });
        apply_window_mode(
            &mut layout,
            app,
            WindowTier::Workspace,
            WorkspaceMode::Floating,
            &mut saved,
            None,
        );
        let visible = layout.visible_windows_for_output(output);
        assert_eq!(
            visible
                .first()
                .ok_or("missing restored window")?
                .render_rect,
            rect
        );
        Ok(())
    }

    #[test]
    fn left_exclusive_zone_insets_tiles_maximize_snap_and_dock() -> Result<(), String> {
        use soopr_ipc::SnapTarget;
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let (mut layout, output, mut ids) = setup();
        let zone = LogicalRect::new(1254., 30., 946., 800.);
        layout.apply(LayoutOp::UpdateOutputExclusiveZone {
            id: output,
            non_exclusive_rect: Some(zone),
        });
        let tiled = ids.insert(());
        layout.apply(LayoutOp::InsertTiled {
            window: tiled,
            info: ElementInfo::default(),
            target_ws: None,
        });
        let area = layout.output_working_area(output).ok_or("working area")?;
        assert!(area.x >= zone.x);
        let tile = layout
            .visible_windows_for_output(output)
            .first()
            .ok_or("tile")?
            .render_rect;
        assert!(tile.x >= zone.x && tile.x + tile.width <= 2200.);
        let floating = ids.insert(());
        insert(&mut layout, floating, area);
        state.core.layout = layout;
        let snap = |target| state.core.snap_rect(floating, output, target).ok_or("snap");
        assert_eq!(snap(SnapTarget::Top)?, area);
        assert_eq!(snap(SnapTarget::Left)?.x, area.x);
        assert_eq!(snap(SnapTarget::Right)?.x, area.center().0.round());
        let monitor = state.core.layout.monitors.get(&output).ok_or("output")?;
        assert_eq!(
            monitor
                .non_exclusive_rect
                .unwrap_or(monitor.logical_rect)
                .center()
                .0,
            1727.
        );
        Ok(())
    }

    #[test]
    fn first_float_uses_work_area_and_offsets_subsequent_windows() -> Result<(), String> {
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let (layout, output, mut ids) = setup();
        state.core.layout = layout;
        let ws = state.core.resolve_workspace_id(None)?;
        let area = state
            .core
            .layout
            .output_working_area(output)
            .ok_or("working area")?;
        let first = state.core.cascade_rect(ws, 0).ok_or("first cascade rect")?;
        let second = state
            .core
            .cascade_rect(ws, 1)
            .ok_or("second cascade rect")?;
        assert_eq!(first.width, area.width * 0.72);
        assert_eq!(first.height, area.height * 0.72);
        assert!(second.x > first.x && second.y > first.y);
        let app = ids.insert(());
        let layout = &mut state.core.layout;
        layout.apply(LayoutOp::InsertTiled {
            window: app,
            info: ElementInfo::default(),
            target_ws: Some(ws),
        });
        apply_window_mode(
            layout,
            app,
            WindowTier::Workspace,
            WorkspaceMode::Floating,
            &mut None,
            Some(first),
        );
        let visible = layout.visible_windows_for_output(output);
        let rect = visible.first().ok_or("missing cascade")?.render_rect;
        assert!((rect.x - first.x).abs() <= 1. && (rect.width - first.width).abs() <= 1.);
        assert!((rect.y - first.y).abs() <= 1. && (rect.height - first.height).abs() <= 1.);
        Ok(())
    }

    #[test]
    fn unrelated_insertion_keeps_fullscreen_owner_and_focus() -> Result<(), String> {
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let (layout, output, mut ids) = setup();
        state.core.layout = layout;
        let app = ids.insert(());
        let utility = ids.insert(());
        let ws = state.core.resolve_workspace_id(None)?;
        state.core.layout.apply(LayoutOp::InsertFullscreen {
            window: app,
            info: ElementInfo::default(),
            target_ws: Some(ws),
            was_floating: false,
        });
        state
            .core
            .apply_preserving_fullscreen(LayoutOp::InsertFloating {
                window: utility,
                info: ElementInfo::default(),
                target_ws: Some(ws),
                rect: None,
                center: true,
            });
        let visible = state.core.layout.visible_windows_for_output(output);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible.first().ok_or("missing parent")?.window, app);
        assert_eq!(state.core.layout.focused_window(), Some(app));
        Ok(())
    }

    #[test]
    fn render_and_hit_test_share_tier_order_and_fullscreen_filter() -> Result<(), String> {
        let (mut layout, output, mut ids) = setup();
        let owner = ids.insert(());
        let dialog = ids.insert(());
        let utility = ids.insert(());
        let rect = LogicalRect::new(1240., 80., 320., 220.);
        for window in [dialog, utility, owner] {
            insert(&mut layout, window, rect);
        }
        let lookup = |id| {
            if id == owner {
                Some((WindowTier::Workspace, None))
            } else {
                Some((WindowTier::Popup, (id == dialog).then_some(owner)))
            }
        };
        let mut visible = layout.visible_windows_for_output(output);
        assert_eq!(visible.first().map(|item| item.window), Some(owner));
        assert_eq!(stack_windows(&layout, &mut visible, lookup), 2);
        assert_eq!(visible.last().map(|item| item.window), Some(owner));
        assert_eq!(visible.first().map(|item| item.window), Some(utility));
        layout.apply(LayoutOp::SetMode {
            window: owner,
            mode: TargetMode::Fullscreen,
        });
        let mut visible = layout.visible_windows_for_output(output);
        assert_eq!(stack_windows(&layout, &mut visible, lookup), 1);
        assert_eq!(visible.len(), 2);
        assert_eq!(visible.first().ok_or("missing child")?.window, dialog);
        let fs = visible.last().ok_or("missing fullscreen")?;
        assert_eq!(fs.window, owner);
        assert!(!fs.is_fullscreen_direct_scanout_candidate);
        assert!(!is_dialog_of(dialog, owner, 3, &|_| Some((
            WindowTier::Popup,
            Some(dialog)
        ))));
        Ok(())
    }
}
