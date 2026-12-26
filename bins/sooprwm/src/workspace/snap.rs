//! Floating-only placement. Targets are global, restore rectangles are output-local.
use super::{resize_floating, workspace_output};
use crate::state::{CoreState, State};
use soopr_config::schema::FloatingConfig;
use soopr_core::{
    geometry::LogicalRect,
    id::{OutputId, WindowId},
    layout::{LayoutOp, WindowPlacement, WorkspaceTarget, floating::HARD_MIN_FLOATING_SIZE},
};
use soopr_ipc::SnapTarget;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Preview {
    pub output: OutputId,
    pub target: SnapTarget,
    pub rect: LogicalRect,
}

fn zone(bounds: LogicalRect, x: f64, y: f64, cfg: FloatingConfig) -> Option<SnapTarget> {
    use SnapTarget::*;
    if !cfg.snapping_enabled || !bounds.contains_point(x, y) || cfg.snap_edge_threshold_px == 0 {
        return None;
    }
    let t = f64::from(cfg.snap_edge_threshold_px);
    let left = x - bounds.x <= t;
    let right = bounds.x + bounds.width - x <= t;
    let top = y - bounds.y <= t;
    let bottom = bounds.y + bounds.height - y <= t;
    match (left, right, top, bottom) {
        (true, _, true, _) if cfg.snap_corner_quadrants => Some(TopLeft),
        (_, true, true, _) if cfg.snap_corner_quadrants => Some(TopRight),
        (true, _, _, true) if cfg.snap_corner_quadrants => Some(BottomLeft),
        (_, true, _, true) if cfg.snap_corner_quadrants => Some(BottomRight),
        (true, ..) => Some(Left),
        (_, true, ..) => Some(Right),
        (_, _, true, _) => Some(Top),
        _ => None,
    }
}

pub(super) fn geometry(area: LogicalRect, target: SnapTarget) -> Option<LogicalRect> {
    use SnapTarget::*;
    let mut r = area;
    match target {
        Restore => return None,
        Top => return Some(area),
        Left | Right => {}
        _ => r.height *= 0.5,
    }
    r.width *= 0.5;
    if matches!(target, Right | TopRight | BottomRight) {
        r.x += r.width;
    }
    if matches!(target, BottomLeft | BottomRight) {
        r.y += r.height;
    }
    Some(r)
}

pub(super) fn under_cursor(
    mut saved: LogicalRect,
    before: LogicalRect,
    (x, y): (f64, f64),
) -> LogicalRect {
    let fraction = ((x - before.x) / before.width.max(1.)).clamp(0., 1.);
    saved.x = x - saved.width * fraction;
    let dy = (y - before.y).max(0.);
    // Preserve a title-bar grab exactly, and proportionally anchor a Super drag in the body.
    saved.y = y - if dy <= f64::from(crate::state::HEADER_HEIGHT) {
        dy
    } else {
        saved.height * (dy / before.height.max(1.)).min(1.)
    };
    saved
}

impl CoreState {
    // Resolve once for both the preview and final placement. A client minimum
    // can exceed half the output. Keep the grabbed side aligned in that case.
    pub(super) fn snap_rect(
        &self,
        id: WindowId,
        output: OutputId,
        target: SnapTarget,
    ) -> Option<LogicalRect> {
        let area = self.layout.output_working_area(output)?;
        let mut rect = geometry(area, target)?;
        let ws = self.layout.window_workspace(&id)?;
        let hints = self
            .layout
            .workspaces
            .get(ws)?
            .elements
            .get(&id)?
            .constraints;
        (rect.width, rect.height) =
            hints.clamp_size(rect.width, rect.height, HARD_MIN_FLOATING_SIZE);
        if matches!(
            target,
            SnapTarget::Right | SnapTarget::TopRight | SnapTarget::BottomRight
        ) {
            rect.x = area.x + (area.width - rect.width).max(0.);
        }
        if matches!(target, SnapTarget::BottomLeft | SnapTarget::BottomRight) {
            rect.y = area.y + (area.height - rect.height).max(0.);
        }
        let scale = self.layout.monitors.get(&output)?.scale;
        let unit = scale.min_logical_unit();
        Some(rect.snap_edges(scale, (unit, unit)))
    }

    pub fn preview_at(&self, id: WindowId, (x, y): (f64, f64)) -> Option<Preview> {
        if !self.is_workspace_window(id)
            || self.layout.window_placement(&id) != Some(WindowPlacement::Floating)
        {
            return None;
        }
        let (&output, mon) = self
            .layout
            .monitors
            .iter()
            .find(|(_, m)| m.logical_rect.contains_point(x, y))?;
        let area = mon.non_exclusive_rect.unwrap_or(mon.logical_rect);
        // Both the panel seam and the physical edge remain reachable drag targets.
        let target = zone(area, x.max(area.x), y.max(area.y), self.config.floating)?;
        let rect = self.snap_rect(id, output, target)?;
        Some(Preview {
            output,
            target,
            rect,
        })
    }
}

impl State {
    pub fn commit_preview(&mut self, id: WindowId, preview: Preview, restore: Option<LogicalRect>) {
        let Some(mon) = self.core.layout.monitors.get(&preview.output) else {
            return;
        };
        let dest = mon.active_workspace;
        if self.core.layout.window_placement(&id) != Some(WindowPlacement::Floating) {
            return;
        }
        if self.core.layout.window_workspace(&id) != Some(dest) {
            self.core
                .apply_preserving_fullscreen(LayoutOp::MoveWindowToWorkspace {
                    window: id,
                    target: WorkspaceTarget::Id(dest),
                    follow: false,
                });
            self.core.keep_floating_on_destination(id, dest);
            self.core.layout.focused_output = Some(preview.output);
        }
        if self.snap_window(id, preview.target).is_ok()
            && let Some(rect) = restore
            && let Some(win) = self.core.windows.get_mut(id)
        {
            win.saved_floating_rect = Some(rect);
        }
    }

    pub fn snap_window(&mut self, id: WindowId, target: SnapTarget) -> Result<(), String> {
        if !self.core.is_workspace_window(id) {
            return Err("snap requires a floating workspace window".into());
        }
        self.place_floating(id, target)
    }

    pub(super) fn place_floating(
        &mut self,
        id: WindowId,
        target: SnapTarget,
    ) -> Result<(), String> {
        if self.core.layout.window_placement(&id) != Some(WindowPlacement::Floating) {
            return Err("window is not floating".into());
        }
        if target == SnapTarget::Restore {
            self.restore_snap(id, None);
            return Ok(());
        }
        self.core.refresh_floating_constraints(id);
        let layout = &self.core.layout;
        let ws = layout.window_workspace(&id).ok_or("missing workspace")?;
        let out = workspace_output(layout, ws).ok_or("workspace is hidden")?;
        let rect = self
            .core
            .snap_rect(id, out, target)
            .ok_or("missing work area")?;
        let win = self.core.windows.get_mut(id).ok_or("missing window")?;
        if win.snap.is_none() {
            win.saved_floating_rect = layout
                .workspaces
                .get(ws)
                .and_then(|w| w.floating.raw_local_rect_of(&id));
        }
        win.restore_tiled = false;
        win.snap = Some(target);
        win.is_maximized = target == SnapTarget::Top;
        resize_floating(&mut self.core.layout, id, rect);
        self.sync_layout_and_focus();
        Ok(())
    }

    pub fn restore_snap(&mut self, id: WindowId, drag: Option<(f64, f64)>) -> bool {
        let layout = &mut self.core.layout;
        let Some(win) = self.core.windows.get_mut(id) else {
            return false;
        };
        if win.snap.is_none() || layout.window_placement(&id) != Some(WindowPlacement::Floating) {
            return false;
        }
        let Some(mon) = layout
            .window_workspace(&id)
            .and_then(|ws| workspace_output(layout, ws))
            .and_then(|out| layout.monitors.get(&out))
        else {
            return false;
        };
        if let Some(mut rect) = win.saved_floating_rect {
            rect.x += mon.logical_rect.x;
            rect.y += mon.logical_rect.y;
            match drag {
                None => resize_floating(layout, id, rect),
                Some(pos) if self.core.config.floating.smart_unsnap => {
                    resize_floating(layout, id, under_cursor(rect, win.render_rect, pos));
                }
                Some(_) => {}
            }
        }
        win.snap = None;
        win.is_maximized = false;
        if std::mem::take(&mut win.restore_tiled)
            && drag.is_none()
            && win.applied_workspace_mode == Some(soopr_ipc::WorkspaceMode::Tiling)
        {
            layout.apply(LayoutOp::SetMode {
                window: id,
                mode: soopr_core::layout::TargetMode::Tiled,
            });
        }
        self.sync_layout_and_focus();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SnapTarget::*;
    #[test]
    fn corners_take_priority_and_respect_output_offsets() {
        let bounds = LogicalRect::new(-1280., 120., 1280., 720.);
        let mut cfg = FloatingConfig::default();
        for (x, y, target) in [
            (-1280., 120., TopLeft),
            (-1., 125., TopRight),
            (-1275., 839., BottomLeft),
            (-1., 839., BottomRight),
            (-1., 300., Right),
            (-1275., 400., Left),
            (-700., 120., Top),
        ] {
            assert_eq!(zone(bounds, x, y, cfg), Some(target));
        }
        assert_eq!(zone(bounds, -700., 839., cfg), None);
        cfg.snap_corner_quadrants = false;
        assert_eq!(zone(bounds, -1., 120., cfg), Some(Right));
        cfg.snapping_enabled = false;
        assert_eq!(zone(bounds, -1., 120., cfg), None);
    }

    #[test]
    fn working_area_below_bar_and_natural_drag_anchor() {
        let area = LogicalRect::new(100., 40., 1600., 960.);
        assert_eq!(geometry(area, Top), Some(area));
        assert_eq!(
            geometry(area, Left),
            Some(LogicalRect::new(100., 40., 800., 960.))
        );
        assert_eq!(
            geometry(area, BottomRight),
            Some(LogicalRect::new(900., 520., 800., 480.))
        );
        let original = LogicalRect::new(300., 120., 640., 320.);
        assert_eq!(
            under_cursor(original, area, (1300., 54.)),
            LogicalRect::new(820., 40., 640., 320.)
        );
        assert_eq!(
            under_cursor(original, area, (900., 520.)).center(),
            (900., 520.)
        );
    }
}
