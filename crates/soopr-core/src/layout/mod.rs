pub mod dwindle;

#[cfg(test)]
mod proptests;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use slotmap::{Key, SlotMap};

use crate::{
    geometry::{LogicalRect, OutputScale, SizeConstraints, snap_to_physical_grid},
    id::{OutputId, WindowId, WorkspaceId},
    layout::dwindle::{DwindleTree, SplitAxis},
};

/// Lightweight copyable key representing a window inside the Wayland-free layout engine.
pub trait LayoutElement: Copy + Eq + std::hash::Hash + std::fmt::Debug {
    fn id_raw(&self) -> u64;
}

impl LayoutElement for WindowId {
    #[inline]
    fn id_raw(&self) -> u64 {
        self.data().as_ffi()
    }
}

/// Cardinal direction for focus navigation, window swapping, and preselection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// Per-window geometry hints passed into [`Layout`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ElementInfo {
    pub constraints: SizeConstraints,
    pub preferred_floating_size: Option<(f64, f64)>,
}

/// Global layout spacing and Dwindle BSP behavior parameters (`02_WM_SPEC.md` §4.2 defaults).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayoutParams {
    pub gaps_in: f64,
    pub gaps_out: f64,
    pub border_width: f64,
    pub smart_split: bool,
    pub preserve_split: bool,
    pub default_split_ratio: f64,
}

impl Default for LayoutParams {
    fn default() -> Self {
        Self {
            gaps_in: 5.0,
            gaps_out: 10.0,
            border_width: 2.0,
            smart_split: true,
            preserve_split: true,
            default_split_ratio: 0.50,
        }
    }
}

/// Atomic state mutation command executed by [`Layout::apply`].
#[derive(Debug, Clone)]
pub enum LayoutOp<W: LayoutElement> {
    AddOutput {
        id: OutputId,
        logical_rect: LogicalRect,
        scale: OutputScale,
    },
    RemoveOutput {
        id: OutputId,
    },
    UpdateOutput {
        id: OutputId,
        logical_rect: LogicalRect,
        scale: OutputScale,
    },
    InsertTiled {
        window: W,
        info: ElementInfo,
        target_ws: Option<WorkspaceId>,
    },
    RemoveWindow {
        window: W,
    },
    FocusWindow {
        window: W,
    },
    FocusDirection(Direction),
    SwapDirection(Direction),
    ResizeActive {
        dx: f64,
        dy: f64,
    },
}

/// Computed render and configure geometry for a tiled window on an active output.
#[derive(Debug, Clone, PartialEq)]
pub struct PositionedTile<W> {
    pub window: W,
    /// Client content area already snapped onto the owning output's physical pixel grid.
    pub render_rect: LogicalRect,
    /// Positive logical integer dimensions `(width, height)` for `xdg_toplevel.configure`.
    pub configure_size: (i32, i32),
    pub is_focused: bool,
}

/// Per-output layout binding.
#[derive(Debug, Clone)]
pub struct MonitorLayout {
    pub id: OutputId,
    pub logical_rect: LogicalRect,
    pub scale: OutputScale,
    pub active_workspace: WorkspaceId,
}

/// Pure workspace container owning a [`DwindleTree`].
#[derive(Debug, Clone)]
pub struct Workspace<W: LayoutElement> {
    pub id: WorkspaceId,
    pub tree: DwindleTree<W>,
    pub elements: IndexMap<W, ElementInfo>,
    pub focused_window: Option<W>,
}

impl<W: LayoutElement> Workspace<W> {
    fn new(id: WorkspaceId) -> Self {
        Self {
            id,
            tree: DwindleTree::new(),
            elements: IndexMap::new(),
            focused_window: None,
        }
    }
}

/// Fallback logical geometry used while a workspace is parked in `detached_workspaces` (0 outputs).
const DETACHED_FALLBACK_RECT: LogicalRect = LogicalRect::new(0.0, 0.0, 1280.0, 720.0);

/// Wayland-free multi-output layout engine (`soopr-core`).
#[derive(Debug, Clone)]
pub struct Layout<W: LayoutElement> {
    pub monitors: IndexMap<OutputId, MonitorLayout>,
    pub workspaces: SlotMap<WorkspaceId, Workspace<W>>,
    /// Orphaned workspaces preserved across unplug events (including 0-output state).
    pub detached_workspaces: Vec<WorkspaceId>,
    pub focused_output: Option<OutputId>,
    pub params: LayoutParams,
}

impl<W: LayoutElement> Default for Layout<W> {
    fn default() -> Self {
        Self::new(LayoutParams::default())
    }
}

impl<W: LayoutElement> Layout<W> {
    #[must_use]
    pub fn new(params: LayoutParams) -> Self {
        let mut workspaces: SlotMap<WorkspaceId, Workspace<W>> = SlotMap::with_key();
        let initial_ws = workspaces.insert_with_key(Workspace::new);
        Self {
            monitors: IndexMap::new(),
            workspaces,
            detached_workspaces: vec![initial_ws],
            focused_output: None,
            params,
        }
    }

    /// Applies a single [`LayoutOp`] while preserving all architectural invariants.
    pub fn apply(&mut self, op: LayoutOp<W>) {
        match op {
            LayoutOp::AddOutput {
                id,
                logical_rect,
                scale,
            } => self.add_or_update_output(id, logical_rect, scale),
            LayoutOp::UpdateOutput {
                id,
                logical_rect,
                scale,
            } => {
                if self.monitors.contains_key(&id) {
                    self.add_or_update_output(id, logical_rect, scale);
                }
            }
            LayoutOp::RemoveOutput { id } => self.remove_output(id),
            LayoutOp::InsertTiled {
                window,
                info,
                target_ws,
            } => self.insert_tiled(window, info, target_ws),
            LayoutOp::RemoveWindow { window } => self.remove_window(window),
            LayoutOp::FocusWindow { window } => self.focus_window(window),
            LayoutOp::FocusDirection(dir) => self.focus_direction(dir),
            LayoutOp::SwapDirection(dir) => self.swap_direction(dir),
            LayoutOp::ResizeActive { dx, dy } => self.resize_active(dx, dy),
        }
    }

    /// Returns the currently focused window on the focused output (or detached workspace if 0 outputs).
    #[must_use]
    pub fn focused_window(&self) -> Option<W> {
        if let Some(out_id) = self.focused_output
            && let Some(mon) = self.monitors.get(&out_id)
            && let Some(ws) = self.workspaces.get(mon.active_workspace)
        {
            return ws.focused_window;
        }
        self.detached_workspaces
            .first()
            .and_then(|&ws_id| self.workspaces.get(ws_id))
            .and_then(|ws| ws.focused_window)
    }

    /// Returns the workspace currently owning `window`, if any.
    #[must_use]
    pub fn window_workspace(&self, window: &W) -> Option<WorkspaceId> {
        self.workspaces
            .iter()
            .find_map(|(ws_id, ws)| ws.elements.contains_key(window).then_some(ws_id))
    }

    /// Total number of windows tracked across all active and detached workspaces.
    #[must_use]
    pub fn window_count(&self) -> usize {
        self.workspaces.values().map(|ws| ws.elements.len()).sum()
    }

    /// Collects every window currently managed by the layout engine.
    #[must_use]
    pub fn all_windows(&self) -> Vec<W> {
        let mut out = Vec::with_capacity(self.window_count());
        for (_, ws) in &self.workspaces {
            out.extend(ws.tree.windows());
        }
        out
    }

    /// Returns positioned tiles for `output` in deterministic order.
    #[must_use]
    pub fn tiles_for_output(&self, output: OutputId) -> Vec<PositionedTile<W>> {
        let mut tiles = Vec::new();
        self.tiles_for_output_into(output, &mut tiles);
        tiles
    }

    /// Appends positioned tiles for `output` into a caller-reused buffer (zero extra heap alloc).
    pub fn tiles_for_output_into(&self, output: OutputId, out: &mut Vec<PositionedTile<W>>) {
        out.clear();
        let Some(mon) = self.monitors.get(&output) else {
            return;
        };
        let Some(ws) = self.workspaces.get(mon.active_workspace) else {
            return;
        };
        let is_output_focused = self.focused_output == Some(output);
        let effective_focus = if is_output_focused {
            ws.focused_window
        } else {
            None
        };
        ws.tree.collect_tiles(effective_focus, out);
    }

    /// Returns positioned tiles across all currently connected outputs.
    #[must_use]
    pub fn all_positioned_tiles(&self) -> Vec<(OutputId, PositionedTile<W>)> {
        let mut all = Vec::new();
        let mut scratch = Vec::new();
        for &out_id in self.monitors.keys() {
            self.tiles_for_output_into(out_id, &mut scratch);
            for tile in scratch.drain(..) {
                all.push((out_id, tile));
            }
        }
        all
    }

    /// Predicts the initial `xdg_toplevel.configure` size `(w, h)` a new tiled window will receive.
    #[must_use]
    pub fn predict_insert_configure_size(&self, target_ws: Option<WorkspaceId>) -> (i32, i32) {
        let ws_id = self.resolve_insert_workspace_readonly(target_ws);
        let (working_area, scale, gap_in) = self.workspace_layout_metrics(ws_id);

        let rect = if let Some(ws_id) = ws_id
            && let Some(ws) = self.workspaces.get(ws_id)
        {
            ws.tree.predict_next_rect(
                ws.focused_window,
                working_area,
                scale,
                gap_in,
                self.params.default_split_ratio,
                self.params.smart_split,
            )
        } else {
            working_area
        };

        let w = saturating_positive_dim(rect.width.round());
        let h = saturating_positive_dim(rect.height.round());
        (w, h)
    }

    fn add_or_update_output(
        &mut self,
        id: OutputId,
        logical_rect: LogicalRect,
        scale: OutputScale,
    ) {
        let ws_id = if let Some(existing) = self.monitors.get_mut(&id) {
            existing.logical_rect = logical_rect;
            existing.scale = scale;
            existing.active_workspace
        } else {
            let ws_id = if let Some(reclaimed) = self.detached_workspaces.pop() {
                reclaimed
            } else {
                self.workspaces.insert_with_key(Workspace::new)
            };
            self.monitors.insert(
                id,
                MonitorLayout {
                    id,
                    logical_rect,
                    scale,
                    active_workspace: ws_id,
                },
            );
            if self.focused_output.is_none() {
                self.focused_output = Some(id);
            }
            ws_id
        };

        self.recompute_workspace(ws_id);
    }

    fn remove_output(&mut self, id: OutputId) {
        let Some(removed) = self.monitors.shift_remove(&id) else {
            return;
        };

        if !self.detached_workspaces.contains(&removed.active_workspace) {
            self.detached_workspaces.push(removed.active_workspace);
        }

        if self.focused_output == Some(id) {
            self.focused_output = self.monitors.keys().next().copied();
        }

        // Keep cached_rect valid even while parked in detached_workspaces (0-output safety).
        self.recompute_workspace(removed.active_workspace);
    }

    fn insert_tiled(&mut self, window: W, info: ElementInfo, target_ws: Option<WorkspaceId>) {
        // Architectural Invariant #2: Never allow a WindowId to exist twice anywhere in Layout.
        if self.window_workspace(&window).is_some() {
            return;
        }

        let ws_id = self.resolve_or_create_insert_workspace(target_ws);
        let (working_area, scale, gap_in) = self.workspace_layout_metrics(Some(ws_id));
        let default_ratio = self.params.default_split_ratio;
        let smart_split = self.params.smart_split;

        if let Some(ws) = self.workspaces.get_mut(ws_id)
            && ws.tree.insert(
                window,
                ws.focused_window,
                working_area,
                default_ratio,
                smart_split,
            )
        {
            ws.elements.insert(window, info);
            ws.focused_window = Some(window);
            ws.tree.recompute_geometries(working_area, scale, gap_in);
        }

        if let Some(out_id) = self.output_for_workspace(ws_id) {
            self.focused_output = Some(out_id);
        }
    }

    fn remove_window(&mut self, window: W) {
        let Some(ws_id) = self.window_workspace(&window) else {
            return;
        };
        let (working_area, scale, gap_in) = self.workspace_layout_metrics(Some(ws_id));

        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            ws.elements.swap_remove(&window);
            let (removed, fallback) = ws.tree.remove(&window);
            if removed {
                if ws.focused_window == Some(window) {
                    ws.focused_window = fallback;
                }
                ws.tree.recompute_geometries(working_area, scale, gap_in);
            }
        }
    }

    fn focus_window(&mut self, window: W) {
        let Some(ws_id) = self.window_workspace(&window) else {
            return;
        };
        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            ws.focused_window = Some(window);
        }
        if let Some(out_id) = self.output_for_workspace(ws_id) {
            self.focused_output = Some(out_id);
        }
    }

    fn focus_direction(&mut self, dir: Direction) {
        let Some(curr_out_id) = self.focused_output else {
            return;
        };
        let Some(curr_mon) = self.monitors.get(&curr_out_id) else {
            return;
        };
        let ws_id = curr_mon.active_workspace;

        if let Some(ws) = self.workspaces.get_mut(ws_id)
            && let Some(src_win) = ws.focused_window
            && let Some(neighbor) = ws.tree.find_directional_neighbor(src_win, dir)
        {
            ws.focused_window = Some(neighbor);
            return;
        }

        // Cross-monitor focus jump when no candidate exists on the current output.
        if let Some(next_out) = self.find_neighbor_output(curr_out_id, dir) {
            self.focused_output = Some(next_out);
        }
    }

    fn swap_direction(&mut self, dir: Direction) {
        let Some(curr_out_id) = self.focused_output else {
            return;
        };
        let Some(curr_mon) = self.monitors.get(&curr_out_id) else {
            return;
        };
        let ws_id = curr_mon.active_workspace;
        let (working_area, scale, gap_in) = self.workspace_layout_metrics(Some(ws_id));

        if let Some(ws) = self.workspaces.get_mut(ws_id)
            && let Some(src_win) = ws.focused_window
            && let Some(neighbor) = ws.tree.find_directional_neighbor(src_win, dir)
            && ws.tree.swap_windows(src_win, neighbor)
        {
            ws.tree.recompute_geometries(working_area, scale, gap_in);
        }
    }

    fn resize_active(&mut self, dx: f64, dy: f64) {
        let ws_id = if let Some(out_id) = self.focused_output
            && let Some(mon) = self.monitors.get(&out_id)
        {
            mon.active_workspace
        } else if let Some(&detached_id) = self.detached_workspaces.first() {
            detached_id
        } else {
            return;
        };

        let (working_area, scale, gap_in) = self.workspace_layout_metrics(Some(ws_id));

        if let Some(ws) = self.workspaces.get_mut(ws_id)
            && let Some(active_win) = ws.focused_window
        {
            let changed_x = ws
                .tree
                .resize_from_leaf(active_win, SplitAxis::Horizontal, dx);
            let changed_y = ws
                .tree
                .resize_from_leaf(active_win, SplitAxis::Vertical, dy);
            if changed_x || changed_y {
                ws.tree.recompute_geometries(working_area, scale, gap_in);
            }
        }
    }

    fn resolve_insert_workspace_readonly(
        &self,
        target_ws: Option<WorkspaceId>,
    ) -> Option<WorkspaceId> {
        if let Some(ws_id) = target_ws
            && self.workspaces.contains_key(ws_id)
        {
            return Some(ws_id);
        }
        if let Some(out_id) = self.focused_output
            && let Some(mon) = self.monitors.get(&out_id)
        {
            return Some(mon.active_workspace);
        }
        if let Some(mon) = self.monitors.values().next() {
            return Some(mon.active_workspace);
        }
        self.detached_workspaces.first().copied()
    }

    fn resolve_or_create_insert_workspace(
        &mut self,
        target_ws: Option<WorkspaceId>,
    ) -> WorkspaceId {
        if let Some(ws_id) = self.resolve_insert_workspace_readonly(target_ws) {
            return ws_id;
        }
        let ws_id = self.workspaces.insert_with_key(Workspace::new);
        self.detached_workspaces.push(ws_id);
        ws_id
    }

    fn output_for_workspace(&self, ws_id: WorkspaceId) -> Option<OutputId> {
        self.monitors
            .iter()
            .find_map(|(&out_id, mon)| (mon.active_workspace == ws_id).then_some(out_id))
    }

    fn workspace_layout_metrics(
        &self,
        ws_id: Option<WorkspaceId>,
    ) -> (LogicalRect, OutputScale, f64) {
        if let Some(ws_id) = ws_id
            && let Some(out_id) = self.output_for_workspace(ws_id)
            && let Some(mon) = self.monitors.get(&out_id)
        {
            return compute_output_working_metrics(mon.logical_rect, mon.scale, &self.params);
        }
        compute_output_working_metrics(DETACHED_FALLBACK_RECT, OutputScale::default(), &self.params)
    }

    fn recompute_workspace(&mut self, ws_id: WorkspaceId) {
        let (working_area, scale, gap_in) = self.workspace_layout_metrics(Some(ws_id));
        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            ws.tree.recompute_geometries(working_area, scale, gap_in);
        }
    }

    fn find_neighbor_output(&self, src_out_id: OutputId, dir: Direction) -> Option<OutputId> {
        let src_mon = self.monitors.get(&src_out_id)?;
        let src_rect = src_mon.logical_rect;
        let src_cx = src_rect.x + src_rect.width * 0.5;
        let src_cy = src_rect.y + src_rect.height * 0.5;

        let mut best: Option<(OutputId, f64)> = None;
        for (&cand_id, cand_mon) in &self.monitors {
            if cand_id == src_out_id {
                continue;
            }
            let r = cand_mon.logical_rect;
            let dx = (r.x + r.width * 0.5) - src_cx;
            let dy = (r.y + r.height * 0.5) - src_cy;

            let (primary, orthogonal) = match dir {
                Direction::Left => (-dx, dy.abs()),
                Direction::Right => (dx, dy.abs()),
                Direction::Up => (-dy, dx.abs()),
                Direction::Down => (dy, dx.abs()),
            };
            if primary <= 1e-6 {
                continue;
            }
            let score = primary + 2.5 * orthogonal;
            if best.is_none_or(|(_, best_score)| score < best_score) {
                best = Some((cand_id, score));
            }
        }

        best.map(|(id, _)| id)
    }
}

/// Computes the physical-grid-snapped working area and effective inner half-gap for an output.
fn compute_output_working_metrics(
    output_rect: LogicalRect,
    scale: OutputScale,
    params: &LayoutParams,
) -> (LogicalRect, OutputScale, f64) {
    let min_unit = (1.0 / scale.as_f64()).max(1e-3);
    let safe_x = if output_rect.x.is_finite() {
        output_rect.x
    } else {
        0.0
    };
    let safe_y = if output_rect.y.is_finite() {
        output_rect.y
    } else {
        0.0
    };
    let safe_w = if output_rect.width.is_finite() && output_rect.width > min_unit {
        output_rect.width
    } else {
        min_unit
    };
    let safe_h = if output_rect.height.is_finite() && output_rect.height > min_unit {
        output_rect.height
    } else {
        min_unit
    };

    let border_s = if params.border_width.is_finite() && params.border_width > 0.0 {
        snap_to_physical_grid(params.border_width, scale).max(min_unit)
    } else {
        0.0
    };
    let gap_out_s = if params.gaps_out.is_finite() && params.gaps_out > 0.0 {
        snap_to_physical_grid(params.gaps_out, scale)
    } else {
        0.0
    };
    let gap_in_raw = if params.gaps_in.is_finite() && params.gaps_in > 0.0 {
        params.gaps_in
    } else {
        0.0
    };

    let outer_inset = gap_out_s + border_s;
    let (work_x, work_w) = if safe_w > 2.0 * outer_inset + min_unit {
        (safe_x + outer_inset, safe_w - 2.0 * outer_inset)
    } else {
        (safe_x, safe_w)
    };
    let (work_y, work_h) = if safe_h > 2.0 * outer_inset + min_unit {
        (safe_y + outer_inset, safe_h - 2.0 * outer_inset)
    } else {
        (safe_y, safe_h)
    };

    let snapped_area =
        LogicalRect::new(work_x, work_y, work_w, work_h).snap_edges(scale, (min_unit, min_unit));
    let effective_half_gap_in = snap_to_physical_grid(gap_in_raw + border_s, scale);

    (snapped_area, scale, effective_half_gap_in)
}

#[inline]
fn saturating_positive_dim(val: f64) -> i32 {
    if !val.is_finite() || val <= 1.0 {
        1
    } else if val >= f64::from(i32::MAX) {
        i32::MAX
    } else {
        val as i32
    }
}
