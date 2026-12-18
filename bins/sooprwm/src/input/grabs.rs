use smithay::{
    input::pointer::{
        AxisFrame, ButtonEvent, Focus, GestureHoldBeginEvent, GestureHoldEndEvent,
        GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
        GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData,
        MotionEvent, PointerGrab, PointerInnerHandle, RelativeMotionEvent,
    },
    utils::{Logical, Point, Serial},
};
use soopr_core::{
    geometry::{LogicalRect, ResizeEdge},
    id::WindowId,
    layout::{LayoutOp, TargetMode, WindowPlacement},
};

use crate::{input::PointerFocusTarget, state::State};

/// Interactive pointer grab moving a floating window (with `12 px` magnetic edge/gap snapping)
/// or swapping tiled windows live as the cursor crosses another tile (`Super + LeftClick`).
pub struct MoveSurfaceGrab {
    pub start_data: GrabStartData<State>,
    pub window: WindowId,
    pub restore_rect: Option<LogicalRect>,
    pub initial_window_pos: (f64, f64),
    pub is_floating: bool,
}

impl PointerGrab<State> for MoveSurfaceGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        // Keep pointer surface focus cleared (`None`) for the duration of the window drag.
        handle.motion(data, None, event);

        if !data.core.windows.contains_key(self.window) {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }

        if self.is_floating {
            let delta = event.location - self.start_data.location;
            if data.core.layout.window_placement(&self.window) != Some(WindowPlacement::Floating) {
                handle.unset_grab(self, data, event.serial, event.time, true);
                return;
            }
            if data
                .core
                .windows
                .get(self.window)
                .is_some_and(|w| w.snap.is_some())
            {
                if delta.x.hypot(delta.y) < 4. {
                    return;
                }
                data.restore_snap(
                    self.window,
                    Some((self.start_data.location.x, self.start_data.location.y)),
                );
                if let Some(win) = data.core.windows.get(self.window) {
                    self.initial_window_pos = (win.render_rect.x, win.render_rect.y);
                }
            }
            data.core.snap_preview = data
                .core
                .preview_at(self.window, (event.location.x, event.location.y));
            let new_pos = (
                self.initial_window_pos.0 + delta.x,
                self.initial_window_pos.1 + delta.y,
            );
            data.core.layout.apply(LayoutOp::MoveFloating {
                window: self.window,
                new_pos,
                snap_to_edges: data.core.config.floating.snapping_enabled,
            });
            data.sync_layout_and_focus();
        } else if let Some(target_win) = data.tiled_window_at_global_point(event.location)
            && target_win != self.window
        {
            data.core.layout.apply(LayoutOp::SwapWindows {
                win_a: self.window,
                win_b: target_win,
            });
            data.sync_layout_and_focus();
        }
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if !handle.current_pressed().contains(&self.start_data.button) {
            if self.is_floating
                && !data.is_session_locked()
                && data.core.snap_preview.take().is_some()
            {
                let pos = handle.current_location();
                if let Some(preview) = data.core.preview_at(self.window, (pos.x, pos.y)) {
                    data.commit_preview(self.window, preview, self.restore_rect);
                }
            }
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &GrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut State) {
        if data.core.snap_preview.take().is_some() {
            data.schedule_all_outputs_redraw();
        }
        if let Some(win) = data.core.windows.get_mut(self.window) {
            win.is_dragging = false;
        }
    }
}

/// Interactive pointer grab resizing a floating window along any edge/corner or resizing a tiled
/// split ratio (`Super + RightClick` or client `xdg_toplevel.resize`).
pub struct ResizeSurfaceGrab {
    pub start_data: GrabStartData<State>,
    pub window: WindowId,
    pub edges: ResizeEdge,
    pub initial_rect: LogicalRect,
    pub last_delta: (f64, f64),
    pub is_floating: bool,
}

impl PointerGrab<State> for ResizeSurfaceGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);

        if !data.core.windows.contains_key(self.window) {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }

        let dx = event.location.x - self.start_data.location.x;
        let dy = event.location.y - self.start_data.location.y;

        if self.is_floating {
            data.queue_resize(
                self.window,
                LayoutOp::ResizeFloating {
                    window: self.window,
                    initial_rect: self.initial_rect,
                    edges: self.edges,
                    dx,
                    dy,
                },
            );
        } else {
            let step_dx = dx - self.last_delta.0;
            let step_dy = dy - self.last_delta.1;
            self.last_delta = (dx, dy);
            data.core.layout.apply(LayoutOp::FocusWindow {
                window: self.window,
            });
            data.core.layout.apply(LayoutOp::ResizeActive {
                dx: step_dx,
                dy: step_dy,
            });
            data.sync_layout_and_focus();
        }
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if !handle.current_pressed().contains(&self.start_data.button) {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &GrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut State) {
        if self.is_floating {
            data.apply_pending_resize(true);
            data.set_resize_cursor(None);
        }
        if let Some(win) = data.core.windows.get_mut(self.window) {
            win.is_resizing = false;
            data.sync_layout_and_focus();
        }
    }
}

impl State {
    /// Starts an interactive move grab (`Super + LeftClick` or `xdg_toplevel.move`).
    pub fn start_pointer_move_grab(
        &mut self,
        window: WindowId,
        start_data: GrabStartData<Self>,
        serial: Serial,
    ) {
        let Some(placement) = self.core.layout.window_placement(&window) else {
            return;
        };

        // If the window is currently fullscreen, exit fullscreen first before interactive drag.
        if matches!(placement, WindowPlacement::Fullscreen { .. }) {
            self.core.layout.apply(LayoutOp::SetMode {
                window,
                mode: TargetMode::ToggleFullscreen,
            });
            self.sync_layout_and_focus();
        }

        let is_floating = matches!(
            self.core.layout.window_placement(&window),
            Some(WindowPlacement::Floating)
        );
        self.core.layout.apply(LayoutOp::FocusWindow { window });
        self.sync_layout_and_focus();

        if is_floating {
            self.core.refresh_floating_constraints(window);
        }
        let Some(rect) = self.core.windows.get_mut(window).map(|w| {
            if is_floating {
                w.is_dragging = true;
            }
            w.render_rect
        }) else {
            return;
        };

        let restore_rect = self.core.windows.get(window).and_then(|win| {
            if win.snap.is_some() {
                return win.saved_floating_rect;
            }
            let ws = self.core.layout.window_workspace(&window)?;
            self.core
                .layout
                .workspaces
                .get(ws)?
                .floating
                .raw_local_rect_of(&window)
        });
        let grab = MoveSurfaceGrab {
            start_data,
            window,
            restore_rect,
            initial_window_pos: (rect.x, rect.y),
            is_floating,
        };
        let pointer = self.core.pointer.clone();
        pointer.set_grab(self, grab, serial, Focus::Clear);
    }

    /// Starts an interactive resize grab (`Super + RightClick` or `xdg_toplevel.resize`).
    pub fn start_pointer_resize_grab(
        &mut self,
        window: WindowId,
        start_data: GrabStartData<Self>,
        edges: Option<ResizeEdge>,
        serial: Serial,
    ) {
        let Some(placement) = self.core.layout.window_placement(&window) else {
            return;
        };
        if matches!(placement, WindowPlacement::Fullscreen { .. }) {
            return;
        }

        self.core.layout.apply(LayoutOp::FocusWindow { window });
        self.sync_layout_and_focus();

        let is_floating = matches!(placement, WindowPlacement::Floating);
        if is_floating {
            self.core.refresh_floating_constraints(window);
        }
        let Some(initial_rect) = self.core.windows.get_mut(window).map(|w| {
            w.snap = None;
            w.is_maximized = false;
            w.is_resizing = true;
            w.render_rect
        }) else {
            return;
        };

        let resolved_edges = edges.unwrap_or_else(|| {
            ResizeEdge::from_relative_point(
                start_data.location.x - initial_rect.x,
                start_data.location.y - initial_rect.y,
                initial_rect.width,
                initial_rect.height,
            )
        });

        self.sync_layout_and_focus();

        if is_floating {
            self.set_resize_cursor(Some(resolved_edges));
        }
        let grab = ResizeSurfaceGrab {
            start_data,
            window,
            edges: resolved_edges,
            initial_rect,
            last_delta: (0.0, 0.0),
            is_floating,
        };
        let pointer = self.core.pointer.clone();
        pointer.set_grab(self, grab, serial, Focus::Clear);
    }

    /// Finds a tiled window whose `render_rect` contains `pos` across active monitors.
    #[must_use]
    pub fn tiled_window_at_global_point(&self, pos: Point<f64, Logical>) -> Option<WindowId> {
        for &out_id in self.core.layout.monitors.keys() {
            let visible = self.core.layout.visible_windows_for_output(out_id);
            for item in visible {
                if item.placement == WindowPlacement::Tiled
                    && item.render_rect.contains_point(pos.x, pos.y)
                {
                    return Some(item.window);
                }
            }
        }
        None
    }
}
