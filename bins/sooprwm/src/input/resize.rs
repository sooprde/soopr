use crate::state::State;
use smithay::{
    input::pointer::{CursorIcon, CursorImageStatus},
    reexports::calloop::{
        RegistrationToken,
        timer::{TimeoutAction, Timer},
    },
};
use soopr_core::{
    geometry::{LogicalRect, ResizeEdge},
    id::WindowId,
    layout::{LayoutOp, WindowPlacement},
};
use std::time::Duration;

pub(super) fn edge_at(rect: LogicalRect, (x, y): (f64, f64), zone: u16) -> Option<ResizeEdge> {
    use ResizeEdge::*;
    let z = f64::from(zone);
    let x = x - rect.x;
    let y = y - rect.y;
    if zone == 0 || x < -z || x >= rect.width + z || y < -z || y >= rect.height + z {
        return Option::None;
    }
    let left = x < z && x < rect.width / 2.;
    let right = x >= rect.width - z && !left;
    let top = y < z && y < rect.height / 2.;
    let bottom = y >= rect.height - z && !top;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(TopLeft),
        (true, _, _, true) => Some(BottomLeft),
        (_, true, true, _) => Some(TopRight),
        (_, true, _, true) => Some(BottomRight),
        (true, ..) => Some(Left),
        (_, true, ..) => Some(Right),
        (_, _, true, _) => Some(Top),
        (_, _, _, true) => Some(Bottom),
        _ => Option::None,
    }
}

fn icon(edge: ResizeEdge) -> CursorIcon {
    match edge {
        ResizeEdge::Left | ResizeEdge::Right => CursorIcon::EwResize,
        ResizeEdge::Top | ResizeEdge::Bottom => CursorIcon::NsResize,
        ResizeEdge::TopLeft | ResizeEdge::BottomRight => CursorIcon::NwseResize,
        ResizeEdge::TopRight | ResizeEdge::BottomLeft => CursorIcon::NeswResize,
        ResizeEdge::None => CursorIcon::Default,
    }
}

pub struct PendingResize {
    window: WindowId,
    op: LayoutOp<WindowId>,
    timer: RegistrationToken,
}

fn interval(hz: u16, refresh_mhz: Option<i32>) -> Duration {
    let rate = refresh_mhz
        .filter(|v| *v > 0)
        .map(|v| f64::from(v) / 1000.)
        .unwrap_or(f64::INFINITY);
    Duration::from_secs_f64(1. / f64::from(hz.max(1)).min(rate))
}

impl State {
    pub(super) fn set_resize_cursor(&mut self, edge: Option<ResizeEdge>) {
        if self.core.resize_edge != edge {
            self.core.resize_edge = edge;
            self.core.cursor_status = edge.map_or_else(CursorImageStatus::default_named, |e| {
                CursorImageStatus::Named(icon(e))
            });
            self.notify_cursor_capture_activity();
            self.schedule_all_outputs_redraw();
        }
    }

    // Coalesce pointer bursts before doing layout, IPC and xdg configure work.
    // A single one-shot timer delivers even the final motion before a pause.
    pub(super) fn queue_resize(&mut self, window: WindowId, op: LayoutOp<WindowId>) {
        if let Some(pending) = &mut self.core.pending_resize {
            pending.op = op;
            return;
        }
        let refresh = self
            .core
            .layout
            .focused_output
            .and_then(|o| self.core.outputs.get(o))
            .and_then(|rt| rt.output.current_mode())
            .map(|m| m.refresh);
        let delay = interval(
            self.core.config.floating.resize_configure_throttle_hz,
            refresh,
        );
        let timer = self.core.loop_handle.insert_source(
            Timer::from_duration(delay),
            move |_, (), state| {
                if state.apply_pending_resize(false) {
                    state.sync_layout_and_focus();
                }
                TimeoutAction::Drop
            },
        );
        if let Ok(timer) = timer {
            self.core.pending_resize = Some(PendingResize { window, op, timer });
        } else {
            self.core.layout.apply(op);
            self.sync_layout_and_focus();
        }
    }

    pub(super) fn apply_pending_resize(&mut self, cancel_timer: bool) -> bool {
        let Some(pending) = self.core.pending_resize.take() else {
            return false;
        };
        if cancel_timer {
            self.core.loop_handle.remove(pending.timer);
        }
        if self
            .core
            .windows
            .get(pending.window)
            .is_some_and(|w| w.is_resizing)
            && self.core.layout.window_placement(&pending.window) == Some(WindowPlacement::Floating)
        {
            self.core.layout.apply(pending.op);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edges_and_corners_select_directional_cursors() {
        use ResizeEdge::*;
        let r = LogicalRect::new(100., 50., 200., 150.);
        for (x, y, edge, cursor) in [
            (93., 100., Left, CursorIcon::EwResize),
            (299., 100., Right, CursorIcon::EwResize),
            (150., 52., Top, CursorIcon::NsResize),
            (150., 203., Bottom, CursorIcon::NsResize),
            (96., 51., TopLeft, CursorIcon::NwseResize),
            (300., 201., BottomRight, CursorIcon::NwseResize),
            (299., 50., TopRight, CursorIcon::NeswResize),
            (101., 199., BottomLeft, CursorIcon::NeswResize),
        ] {
            assert_eq!(edge_at(r, (x, y), 8), Some(edge));
            assert_eq!(icon(edge), cursor);
        }
        assert!(edge_at(r, (91., 100.), 8).is_none());
        assert!(edge_at(r, (108., 58.), 8).is_none());
        assert!(edge_at(r, (100., 50.), 0).is_none());
    }

    #[test]
    fn throttle_caps_at_refresh_rate() {
        assert_eq!(
            interval(60, Some(144_000)),
            Duration::from_secs_f64(1. / 60.)
        );
        assert_eq!(interval(120, Some(60_000)), interval(60, None));
        assert_eq!(interval(30, None), Duration::from_secs_f64(1. / 30.));
    }
}
