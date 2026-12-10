pub mod dwindle;
pub mod floating;
pub mod workspace;

pub use workspace::WorkspaceKind;

#[cfg(test)]
mod proptests;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use slotmap::{Key, SlotMap};

use crate::{
    geometry::{
        LogicalRect, OutputScale, ResizeEdge, SizeConstraints, snap_border_width, snap_gap,
        snap_to_physical_grid,
    },
    id::{OutputId, WindowId, WorkspaceId},
    layout::workspace::{Workspace, WorkspaceMetrics},
    rules::WorkspaceTargetSpec,
};

/// Number of pre-registered numbered workspaces (`1..=10`, `02_WM_SPEC.md` §1.4).
pub const NUM_REGULAR_WORKSPACES: u8 = 10;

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

/// Exclusive placement state of a managed window inside [`Layout`] (`Invariant #2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowPlacement {
    Tiled,
    Floating,
    Fullscreen { was_floating: bool },
}

/// Target mode transition requested via keybind, rule, or `xdg_toplevel` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TargetMode {
    Tiled,
    Floating,
    Fullscreen,
    ToggleFloating,
    ToggleFullscreen,
}

/// Target workspace selector for `MoveWindowToWorkspace`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkspaceTarget {
    Id(WorkspaceId),
    Number(u8),
    Special(String),
}

impl From<WorkspaceTargetSpec> for WorkspaceTarget {
    fn from(spec: WorkspaceTargetSpec) -> Self {
        match spec {
            WorkspaceTargetSpec::Number(n) => Self::Number(n),
            WorkspaceTargetSpec::Special(name) => Self::Special(name),
        }
    }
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
    pub workspace_auto_back_and_forth: bool,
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
            workspace_auto_back_and_forth: false,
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
    UpdateOutputExclusiveZone {
        id: OutputId,
        non_exclusive_rect: Option<LogicalRect>,
    },
    UpdateParams {
        params: LayoutParams,
    },
    InsertTiled {
        window: W,
        info: ElementInfo,
        target_ws: Option<WorkspaceId>,
    },
    InsertFloating {
        window: W,
        info: ElementInfo,
        rect: Option<LogicalRect>,
        center: bool,
        target_ws: Option<WorkspaceId>,
    },
    InsertFullscreen {
        window: W,
        info: ElementInfo,
        was_floating: bool,
        target_ws: Option<WorkspaceId>,
    },
    RemoveWindow {
        window: W,
    },
    SetMode {
        window: W,
        mode: TargetMode,
    },
    MoveFloating {
        window: W,
        new_pos: (f64, f64),
        snap_to_edges: bool,
    },
    ResizeFloating {
        window: W,
        initial_rect: LogicalRect,
        edges: ResizeEdge,
        dx: f64,
        dy: f64,
    },
    SwapWindows {
        win_a: W,
        win_b: W,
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
    SwitchWorkspace {
        output: Option<OutputId>,
        index: u8,
    },
    MoveWindowToWorkspace {
        window: W,
        target: WorkspaceTarget,
        follow: bool,
    },
    ToggleSpecialWorkspace {
        name: String,
    },
}

/// Computed render and configure geometry for a tiled window (kept for direct BSP queries).
#[derive(Debug, Clone, PartialEq)]
pub struct PositionedTile<W> {
    pub window: W,
    pub render_rect: LogicalRect,
    pub configure_size: (i32, i32),
    pub is_focused: bool,
}

/// Computed render, configure, and placement metadata for any visible window (`Tiled`, `Floating`,
/// `Fullscreen`, or `SpecialWorkspace`).
#[derive(Debug, Clone, PartialEq)]
pub struct PositionedWindow<W> {
    pub window: W,
    /// Client content area already snapped onto the owning output's physical pixel grid.
    pub render_rect: LogicalRect,
    /// Positive logical integer dimensions `(width, height)` for `xdg_toplevel.configure`.
    pub configure_size: (i32, i32),
    pub placement: WindowPlacement,
    pub is_focused: bool,
    pub is_in_special_workspace: bool,
    pub is_fullscreen_direct_scanout_candidate: bool,
}

/// Per-output layout binding.
#[derive(Debug, Clone)]
pub struct MonitorLayout {
    pub id: OutputId,
    pub logical_rect: LogicalRect,
    /// Optional non-exclusive zone (`wlr-layer-shell-v1` remaining rectangle in global logical coords).
    pub non_exclusive_rect: Option<LogicalRect>,
    pub scale: OutputScale,
    pub active_workspace: WorkspaceId,
    pub previous_workspace: Option<WorkspaceId>,
}

/// Fallback logical geometry used while a workspace is parked in `detached_workspaces` (0 outputs).
const DETACHED_FALLBACK_RECT: LogicalRect = LogicalRect::new(0.0, 0.0, 1280.0, 720.0);

/// Wayland-free multi-output layout engine (`soopr-core`).
#[derive(Debug, Clone)]
pub struct Layout<W: LayoutElement> {
    pub monitors: IndexMap<OutputId, MonitorLayout>,
    pub workspaces: SlotMap<WorkspaceId, Workspace<W>>,
    pub numbered_workspaces: IndexMap<u8, WorkspaceId>,
    pub special_workspaces: IndexMap<String, WorkspaceId>,
    pub active_special_workspace: Option<WorkspaceId>,
    /// Regular workspaces not currently bound to an active monitor (ordered by preference).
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
        let mut numbered_workspaces = IndexMap::with_capacity(usize::from(NUM_REGULAR_WORKSPACES));
        let mut detached_workspaces = Vec::with_capacity(usize::from(NUM_REGULAR_WORKSPACES));

        for num in 1..=NUM_REGULAR_WORKSPACES {
            let ws_id =
                workspaces.insert_with_key(|id| Workspace::new(id, WorkspaceKind::Regular(num)));
            numbered_workspaces.insert(num, ws_id);
            detached_workspaces.push(ws_id);
        }

        Self {
            monitors: IndexMap::new(),
            workspaces,
            numbered_workspaces,
            special_workspaces: IndexMap::new(),
            active_special_workspace: None,
            detached_workspaces,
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
            LayoutOp::UpdateOutputExclusiveZone {
                id,
                non_exclusive_rect,
            } => self.update_output_exclusive_zone(id, non_exclusive_rect),
            LayoutOp::RemoveOutput { id } => self.remove_output(id),
            LayoutOp::UpdateParams { params } => {
                self.params = params;
                self.recompute_all_workspaces();
            }
            LayoutOp::InsertTiled {
                window,
                info,
                target_ws,
            } => self.insert_tiled(window, info, target_ws),
            LayoutOp::InsertFloating {
                window,
                info,
                rect,
                center,
                target_ws,
            } => self.insert_floating(window, info, rect, center, target_ws),
            LayoutOp::InsertFullscreen {
                window,
                info,
                was_floating,
                target_ws,
            } => self.insert_fullscreen(window, info, was_floating, target_ws),
            LayoutOp::RemoveWindow { window } => self.remove_window(window),
            LayoutOp::SetMode { window, mode } => self.set_window_mode(window, mode),
            LayoutOp::MoveFloating {
                window,
                new_pos,
                snap_to_edges,
            } => self.move_floating(window, new_pos, snap_to_edges),
            LayoutOp::ResizeFloating {
                window,
                initial_rect,
                edges,
                dx,
                dy,
            } => self.resize_floating(window, initial_rect, edges, dx, dy),
            LayoutOp::SwapWindows { win_a, win_b } => self.swap_tiled_windows(win_a, win_b),
            LayoutOp::FocusWindow { window } => self.focus_window(window),
            LayoutOp::FocusDirection(dir) => self.focus_direction(dir),
            LayoutOp::SwapDirection(dir) => self.swap_direction(dir),
            LayoutOp::ResizeActive { dx, dy } => self.resize_active(dx, dy),
            LayoutOp::SwitchWorkspace { output, index } => self.switch_workspace(output, index),
            LayoutOp::MoveWindowToWorkspace {
                window,
                target,
                follow,
            } => self.move_window_to_workspace(window, target, follow),
            LayoutOp::ToggleSpecialWorkspace { name } => self.toggle_special_workspace(&name),
        }
    }

    /// Resolves or creates a [`WorkspaceId`] for a declarative [`WorkspaceTarget`].
    pub fn ensure_workspace_target(&mut self, target: &WorkspaceTarget) -> WorkspaceId {
        match target {
            WorkspaceTarget::Id(id) => {
                if self.workspaces.contains_key(*id) {
                    *id
                } else {
                    self.resolve_or_create_insert_workspace(None)
                }
            }
            WorkspaceTarget::Number(raw_num) => {
                let clamped = (*raw_num).clamp(1, NUM_REGULAR_WORKSPACES);
                if let Some(&id) = self.numbered_workspaces.get(&clamped) {
                    id
                } else {
                    let id = self
                        .workspaces
                        .insert_with_key(|k| Workspace::new(k, WorkspaceKind::Regular(clamped)));
                    self.numbered_workspaces.insert(clamped, id);
                    self.detached_workspaces.push(id);
                    id
                }
            }
            WorkspaceTarget::Special(raw_name) => self.ensure_special_workspace(raw_name),
        }
    }

    /// Returns the currently focused window on the active special workspace or focused output
    /// (falling back to the primary detached workspace when 0 outputs are connected).
    #[must_use]
    pub fn focused_window(&self) -> Option<W> {
        if let Some(spec_id) = self.active_special_workspace
            && let Some(spec_ws) = self.workspaces.get(spec_id)
            && let Some(win) = spec_ws.focused_window
        {
            return Some(win);
        }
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

    /// Returns `true` when the scratchpad/special overlay workspace is currently visible on `output`.
    #[must_use]
    pub fn is_special_active_on_output(&self, output: OutputId) -> bool {
        self.active_special_workspace.is_some() && self.focused_output == Some(output)
    }

    /// Returns the workspace currently owning `window`, if any.
    #[must_use]
    pub fn window_workspace(&self, window: &W) -> Option<WorkspaceId> {
        self.workspaces
            .iter()
            .find_map(|(ws_id, ws)| ws.elements.contains_key(window).then_some(ws_id))
    }

    /// Returns the exclusive [`WindowPlacement`] of `window`, if managed.
    #[must_use]
    pub fn window_placement(&self, window: &W) -> Option<WindowPlacement> {
        let ws_id = self.window_workspace(window)?;
        self.workspaces.get(ws_id)?.placement_of(window)
    }

    /// Returns `true` if `window` resides on a workspace currently displayed on any monitor or on
    /// the open special overlay workspace.
    #[must_use]
    pub fn is_window_on_visible_workspace(&self, window: &W) -> bool {
        let Some(ws_id) = self.window_workspace(window) else {
            return false;
        };
        if self.active_special_workspace == Some(ws_id) {
            return true;
        }
        self.monitors
            .values()
            .any(|mon| mon.active_workspace == ws_id)
    }

    /// Total number of windows tracked across all active, detached, and special workspaces.
    #[must_use]
    pub fn window_count(&self) -> usize {
        self.workspaces.values().map(|ws| ws.elements.len()).sum()
    }

    /// Collects every window currently managed by the layout engine across all modes.
    #[must_use]
    pub fn all_windows(&self) -> Vec<W> {
        let mut out = Vec::with_capacity(self.window_count());
        for (_, ws) in &self.workspaces {
            if let Some(fs) = ws.fullscreen {
                out.push(fs.window);
            }
            out.extend(ws.floating.windows());
            out.extend(ws.tree.windows());
        }
        out
    }

    /// Appends visible windows for `output` in **front-to-back** Z-order into a caller-reused
    /// buffer (`SpecialWorkspace` frontmost -> `RegularWorkspace` behind).
    pub fn visible_windows_for_output_into(
        &self,
        output: OutputId,
        out: &mut Vec<PositionedWindow<W>>,
    ) {
        out.clear();
        let Some(mon) = self.monitors.get(&output) else {
            return;
        };
        let is_output_focused = self.focused_output == Some(output);

        let mut special_holds_focus = false;
        if is_output_focused
            && let Some(spec_id) = self.active_special_workspace
            && let Some(spec_ws) = self.workspaces.get(spec_id)
        {
            let spec_metrics = self.special_workspace_metrics(output);
            let spec_focus = spec_ws.focused_window;
            special_holds_focus = spec_focus.is_some();
            spec_ws.collect_visible_front_to_back(spec_metrics, spec_focus, false, out);
        }

        if let Some(reg_ws) = self.workspaces.get(mon.active_workspace) {
            let reg_metrics = compute_output_working_metrics_with_zone(
                mon.logical_rect,
                mon.non_exclusive_rect,
                mon.scale,
                &self.params,
            );
            let reg_focus = if is_output_focused && !special_holds_focus {
                reg_ws.focused_window
            } else {
                None
            };
            let allow_scanout = self.active_special_workspace.is_none() || !is_output_focused;
            reg_ws.collect_visible_front_to_back(reg_metrics, reg_focus, allow_scanout, out);
        }
    }

    /// Returns visible windows for `output` in **front-to-back** order.
    #[must_use]
    pub fn visible_windows_for_output(&self, output: OutputId) -> Vec<PositionedWindow<W>> {
        let mut out = Vec::new();
        self.visible_windows_for_output_into(output, &mut out);
        out
    }

    /// Appends visible windows of a specific regular `workspace_id` on `output` in front-to-back
    /// order into `out` (used to render outgoing workspaces during `workspace_slide` transitions).
    pub fn regular_workspace_windows_for_output_into(
        &self,
        output: OutputId,
        workspace_id: WorkspaceId,
        out: &mut Vec<PositionedWindow<W>>,
    ) {
        out.clear();
        let Some(mon) = self.monitors.get(&output) else {
            return;
        };
        let Some(ws) = self.workspaces.get(workspace_id) else {
            return;
        };
        let metrics = compute_output_working_metrics_with_zone(
            mon.logical_rect,
            mon.non_exclusive_rect,
            mon.scale,
            &self.params,
        );
        ws.collect_visible_front_to_back(metrics, None, false, out);
    }

    /// Returns positioned tiles for `output` in deterministic tree order (compat helper).
    #[must_use]
    pub fn tiles_for_output(&self, output: OutputId) -> Vec<PositionedTile<W>> {
        let mut tiles = Vec::new();
        self.tiles_for_output_into(output, &mut tiles);
        tiles
    }

    /// Appends positioned tiles for `output`'s active regular workspace into `out`.
    pub fn tiles_for_output_into(&self, output: OutputId, out: &mut Vec<PositionedTile<W>>) {
        out.clear();
        let Some(mon) = self.monitors.get(&output) else {
            return;
        };
        let Some(ws) = self.workspaces.get(mon.active_workspace) else {
            return;
        };
        let is_output_focused =
            self.focused_output == Some(output) && self.active_special_workspace.is_none();
        let effective_focus = if is_output_focused {
            ws.focused_window
        } else {
            None
        };
        ws.tree.collect_tiles(effective_focus, out);
    }

    /// Collects configure targets across all active workspaces (including `active_special_workspace`
    /// and windows temporarily behind a fullscreen window).
    #[must_use]
    pub fn all_active_windows_for_configure(&self) -> Vec<(OutputId, PositionedWindow<W>)> {
        let mut all = Vec::with_capacity(self.window_count());
        let mut scratch = Vec::new();
        let global_focus = self.focused_window();

        for (&out_id, mon) in &self.monitors {
            if self.focused_output == Some(out_id)
                && let Some(spec_id) = self.active_special_workspace
                && let Some(spec_ws) = self.workspaces.get(spec_id)
            {
                scratch.clear();
                let spec_metrics = self.special_workspace_metrics(out_id);
                let spec_focus = global_focus.filter(|w| spec_ws.elements.contains_key(w));
                spec_ws.collect_all_windows_for_configure(
                    spec_metrics,
                    spec_focus,
                    false,
                    &mut scratch,
                );
                for item in scratch.drain(..) {
                    all.push((out_id, item));
                }
            }

            if let Some(reg_ws) = self.workspaces.get(mon.active_workspace) {
                scratch.clear();
                let reg_metrics = compute_output_working_metrics_with_zone(
                    mon.logical_rect,
                    mon.non_exclusive_rect,
                    mon.scale,
                    &self.params,
                );
                let reg_focus = global_focus.filter(|w| reg_ws.elements.contains_key(w));
                let allow_scanout =
                    self.active_special_workspace.is_none() || self.focused_output != Some(out_id);
                reg_ws.collect_all_windows_for_configure(
                    reg_metrics,
                    reg_focus,
                    allow_scanout,
                    &mut scratch,
                );
                for item in scratch.drain(..) {
                    all.push((out_id, item));
                }
            }
        }
        all
    }

    /// Predicts the initial `xdg_toplevel.configure` size `(w, h)` for a new `Tiled` window.
    #[must_use]
    pub fn predict_insert_configure_size(&self, target_ws: Option<WorkspaceId>) -> (i32, i32) {
        let ws_id = self.resolve_insert_workspace_readonly(target_ws);
        let metrics = self.workspace_metrics(ws_id);

        let rect = if let Some(ws_id) = ws_id
            && let Some(ws) = self.workspaces.get(ws_id)
        {
            ws.tree.predict_next_rect(
                ws.focused_window.filter(|w| ws.tree.contains(w)),
                metrics.working_area,
                metrics.scale,
                metrics.effective_half_gap_in,
                self.params.default_split_ratio,
                self.params.smart_split,
            )
        } else {
            metrics.working_area
        };

        (
            saturating_positive_dim(rect.width.round()),
            saturating_positive_dim(rect.height.round()),
        )
    }

    /// Predicts the initial `xdg_toplevel.configure` size `(w, h)` for a new `Floating` window.
    #[must_use]
    pub fn predict_floating_configure_size(
        &self,
        info: ElementInfo,
        explicit_size: Option<(f64, f64)>,
        center: bool,
        target_ws: Option<WorkspaceId>,
    ) -> (i32, i32) {
        let ws_id = self.resolve_insert_workspace_readonly(target_ws);
        let metrics = self.workspace_metrics(ws_id);
        let explicit_rect = explicit_size
            .map(|(w, h)| LogicalRect::new(metrics.working_area.x, metrics.working_area.y, w, h));

        let rect = if let Some(ws_id) = ws_id
            && let Some(ws) = self.workspaces.get(ws_id)
        {
            ws.floating.predict_insert_rect(
                info,
                explicit_rect,
                center,
                metrics.output_rect,
                metrics.working_area,
                metrics.scale,
            )
        } else {
            metrics.working_area
        };

        (
            saturating_positive_dim(rect.width.round()),
            saturating_positive_dim(rect.height.round()),
        )
    }

    /// Predicts the initial `xdg_toplevel.configure` size `(w, h)` for a new `Fullscreen` window.
    #[must_use]
    pub fn predict_fullscreen_configure_size(&self, target_ws: Option<WorkspaceId>) -> (i32, i32) {
        let ws_id = self.resolve_insert_workspace_readonly(target_ws);
        let metrics = self.workspace_metrics(ws_id);
        (
            saturating_positive_dim(metrics.output_rect.width.round()),
            saturating_positive_dim(metrics.output_rect.height.round()),
        )
    }

    /// Returns the physical-grid-snapped working area for `output` (after subtracting both
    /// `wlr-layer-shell` `exclusive_zone` and `gaps_out + border_width`).
    #[must_use]
    pub fn output_working_area(&self, output: OutputId) -> Option<LogicalRect> {
        let mon = self.monitors.get(&output)?;
        Some(
            compute_output_working_metrics_with_zone(
                mon.logical_rect,
                mon.non_exclusive_rect,
                mon.scale,
                &self.params,
            )
            .working_area,
        )
    }

    fn add_or_update_output(
        &mut self,
        id: OutputId,
        logical_rect: LogicalRect,
        scale: OutputScale,
    ) {
        let ws_id = if let Some(existing) = self.monitors.get_mut(&id) {
            if existing.logical_rect != logical_rect {
                existing.non_exclusive_rect = None;
            }
            existing.logical_rect = logical_rect;
            existing.scale = scale;
            existing.active_workspace
        } else {
            let ws_id = if !self.detached_workspaces.is_empty() {
                self.detached_workspaces.remove(0)
            } else {
                let overflow_num =
                    u8::try_from(self.workspaces.len().saturating_add(1)).unwrap_or(u8::MAX);
                self.workspaces
                    .insert_with_key(|k| Workspace::new(k, WorkspaceKind::Regular(overflow_num)))
            };
            self.monitors.insert(
                id,
                MonitorLayout {
                    id,
                    logical_rect,
                    non_exclusive_rect: None,
                    scale,
                    active_workspace: ws_id,
                    previous_workspace: None,
                },
            );
            if self.focused_output.is_none() {
                self.focused_output = Some(id);
            }
            ws_id
        };

        self.recompute_workspace(ws_id);
        if self.focused_output == Some(id)
            && let Some(spec_id) = self.active_special_workspace
        {
            self.recompute_workspace(spec_id);
        }
    }

    fn update_output_exclusive_zone(
        &mut self,
        id: OutputId,
        non_exclusive_rect: Option<LogicalRect>,
    ) {
        let Some(ws_id) = self.monitors.get_mut(&id).and_then(|mon| {
            if mon.non_exclusive_rect == non_exclusive_rect {
                None
            } else {
                mon.non_exclusive_rect = non_exclusive_rect;
                Some(mon.active_workspace)
            }
        }) else {
            return;
        };

        self.recompute_workspace(ws_id);
        if self.focused_output == Some(id)
            && let Some(spec_id) = self.active_special_workspace
        {
            self.recompute_workspace(spec_id);
        }
    }

    fn remove_output(&mut self, id: OutputId) {
        let Some(removed) = self.monitors.shift_remove(&id) else {
            return;
        };

        if !self.detached_workspaces.contains(&removed.active_workspace) {
            // Insert at front so a newly reconnected primary output reclaims the most recently active workspace.
            self.detached_workspaces.insert(0, removed.active_workspace);
        }

        if self.focused_output == Some(id) {
            self.focused_output = self.monitors.keys().next().copied();
        }
        if self.monitors.is_empty() {
            self.active_special_workspace = None;
        } else if let Some(spec_id) = self.active_special_workspace {
            self.recompute_workspace(spec_id);
        }

        // Keep geometries valid even while parked in `detached_workspaces` (0-output safety).
        self.recompute_workspace(removed.active_workspace);
    }

    fn insert_tiled(&mut self, window: W, info: ElementInfo, target_ws: Option<WorkspaceId>) {
        if self.window_workspace(&window).is_some() {
            return;
        }
        let ws_id = self.resolve_or_create_insert_workspace(target_ws);
        let metrics = self.workspace_metrics(Some(ws_id));
        let params = self.params;

        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            let _ = ws.insert_tiled(window, info, metrics, &params);
        }
        if let Some(out_id) = self.output_for_workspace(ws_id) {
            self.focused_output = Some(out_id);
        }
    }

    fn insert_floating(
        &mut self,
        window: W,
        info: ElementInfo,
        rect: Option<LogicalRect>,
        center: bool,
        target_ws: Option<WorkspaceId>,
    ) {
        if self.window_workspace(&window).is_some() {
            return;
        }
        let ws_id = self.resolve_or_create_insert_workspace(target_ws);
        let metrics = self.workspace_metrics(Some(ws_id));
        let params = self.params;

        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            let _ = ws.insert_floating(window, info, rect, center, metrics, &params);
        }
        if let Some(out_id) = self.output_for_workspace(ws_id) {
            self.focused_output = Some(out_id);
        }
    }

    fn insert_fullscreen(
        &mut self,
        window: W,
        info: ElementInfo,
        was_floating: bool,
        target_ws: Option<WorkspaceId>,
    ) {
        if self.window_workspace(&window).is_some() {
            return;
        }
        let ws_id = self.resolve_or_create_insert_workspace(target_ws);
        let metrics = self.workspace_metrics(Some(ws_id));
        let params = self.params;

        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            let _ = ws.insert_fullscreen(window, info, was_floating, metrics, &params);
        }
        if let Some(out_id) = self.output_for_workspace(ws_id) {
            self.focused_output = Some(out_id);
        }
    }

    fn remove_window(&mut self, window: W) {
        let Some(ws_id) = self.window_workspace(&window) else {
            return;
        };
        let metrics = self.workspace_metrics(Some(ws_id));
        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            let _ = ws.remove_window(&window, metrics);
        }
    }

    fn set_window_mode(&mut self, window: W, mode: TargetMode) {
        let Some(ws_id) = self.window_workspace(&window) else {
            return;
        };
        let metrics = self.workspace_metrics(Some(ws_id));
        let params = self.params;
        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            let _ = ws.set_window_mode(window, mode, metrics, &params);
        }
    }

    fn move_floating(&mut self, window: W, new_pos: (f64, f64), snap_to_edges: bool) {
        let Some(ws_id) = self.window_workspace(&window) else {
            return;
        };

        // Cross-monitor drag migration: if the window is dragged onto a different monitor's
        // territory (and is not in a special workspace), migrate it to that monitor's active workspace.
        let is_special = self
            .workspaces
            .get(ws_id)
            .is_some_and(|ws| ws.kind.is_special());
        let mut effective_ws_id = ws_id;
        if !is_special
            && new_pos.0.is_finite()
            && new_pos.1.is_finite()
            && let Some(dest_out) = self.output_at_point(new_pos.0, new_pos.1)
            && let Some(dest_mon) = self.monitors.get(&dest_out)
            && dest_mon.active_workspace != ws_id
        {
            let dest_ws = dest_mon.active_workspace;
            self.move_window_to_workspace(window, WorkspaceTarget::Id(dest_ws), false);
            self.focused_output = Some(dest_out);
            effective_ws_id = dest_ws;
        }

        let metrics = self.workspace_metrics(Some(effective_ws_id));
        let gaps_in = self.params.gaps_in;
        let border_width = self.params.border_width;
        if let Some(ws) = self.workspaces.get_mut(effective_ws_id) {
            let _ = ws.floating.move_window(
                window,
                new_pos,
                snap_to_edges,
                metrics.output_rect,
                metrics.working_area,
                metrics.scale,
                gaps_in,
                border_width,
            );
            let _ = ws.floating.raise(window);
            ws.focused_window = Some(window);
        }
    }

    fn resize_floating(
        &mut self,
        window: W,
        initial_rect: LogicalRect,
        edges: ResizeEdge,
        dx: f64,
        dy: f64,
    ) {
        let Some(ws_id) = self.window_workspace(&window) else {
            return;
        };
        let metrics = self.workspace_metrics(Some(ws_id));
        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            let constraints = ws
                .elements
                .get(&window)
                .map(|i| i.constraints)
                .unwrap_or_default();
            let _ = ws.floating.resize_window(
                window,
                initial_rect,
                edges,
                dx,
                dy,
                constraints,
                metrics.output_rect,
                metrics.scale,
            );
        }
    }

    fn swap_tiled_windows(&mut self, win_a: W, win_b: W) {
        if win_a == win_b {
            return;
        }
        let Some(ws_a) = self.window_workspace(&win_a) else {
            return;
        };
        let Some(ws_b) = self.window_workspace(&win_b) else {
            return;
        };
        if ws_a == ws_b {
            let metrics = self.workspace_metrics(Some(ws_a));
            if let Some(ws) = self.workspaces.get_mut(ws_a)
                && ws.tree.swap_windows(win_a, win_b)
            {
                ws.tree.recompute_geometries(
                    metrics.working_area,
                    metrics.scale,
                    metrics.effective_half_gap_in,
                );
            }
        }
    }

    fn focus_window(&mut self, window: W) {
        let Some(ws_id) = self.window_workspace(&window) else {
            return;
        };
        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            let _ = ws.focus_window(window);
        }
        if let Some(out_id) = self.output_for_workspace(ws_id) {
            self.focused_output = Some(out_id);
            // Clicking a window on the underlying regular workspace dismisses an empty/unfocused special overlay.
            if self.active_special_workspace.is_some()
                && self.active_special_workspace != Some(ws_id)
            {
                self.active_special_workspace = None;
            }
        }
    }

    fn focus_direction(&mut self, dir: Direction) {
        if let Some(spec_id) = self.active_special_workspace {
            if let Some(ws) = self.workspaces.get_mut(spec_id)
                && let Some(next) = ws.find_directional_focus(dir)
            {
                let _ = ws.focus_window(next);
            }
            return;
        }

        let Some(curr_out_id) = self.focused_output else {
            return;
        };
        let Some(curr_mon) = self.monitors.get(&curr_out_id) else {
            return;
        };
        let ws_id = curr_mon.active_workspace;

        if let Some(ws) = self.workspaces.get_mut(ws_id)
            && let Some(neighbor) = ws.find_directional_focus(dir)
        {
            let _ = ws.focus_window(neighbor);
            return;
        }

        if let Some(next_out) = self.find_neighbor_output(curr_out_id, dir) {
            self.focused_output = Some(next_out);
        }
    }

    fn swap_direction(&mut self, dir: Direction) {
        let active_ws_id = if let Some(spec_id) = self.active_special_workspace {
            spec_id
        } else if let Some(curr_out_id) = self.focused_output
            && let Some(curr_mon) = self.monitors.get(&curr_out_id)
        {
            curr_mon.active_workspace
        } else {
            return;
        };

        let metrics = self.workspace_metrics(Some(active_ws_id));
        if let Some(ws) = self.workspaces.get_mut(active_ws_id)
            && let Some(src_win) = ws.focused_window
            && let Some(neighbor) = ws.tree.find_directional_neighbor(src_win, dir)
            && ws.tree.swap_windows(src_win, neighbor)
        {
            ws.tree.recompute_geometries(
                metrics.working_area,
                metrics.scale,
                metrics.effective_half_gap_in,
            );
        }
    }

    fn resize_active(&mut self, dx: f64, dy: f64) {
        let ws_id = if let Some(spec_id) = self.active_special_workspace {
            spec_id
        } else if let Some(out_id) = self.focused_output
            && let Some(mon) = self.monitors.get(&out_id)
        {
            mon.active_workspace
        } else if let Some(&detached_id) = self.detached_workspaces.first() {
            detached_id
        } else {
            return;
        };

        let metrics = self.workspace_metrics(Some(ws_id));
        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            let _ = ws.resize_active(dx, dy, metrics);
        }
    }

    fn switch_workspace(&mut self, output: Option<OutputId>, index: u8) {
        let clamped_idx = index.clamp(1, NUM_REGULAR_WORKSPACES);
        let target_ws = self.ensure_workspace_target(&WorkspaceTarget::Number(clamped_idx));

        // Dismiss special scratchpad overlay when explicitly switching numbered workspaces.
        self.active_special_workspace = None;

        let Some(target_out) = output
            .filter(|id| self.monitors.contains_key(id))
            .or(self.focused_output)
            .or_else(|| self.monitors.keys().next().copied())
        else {
            // 0-output mode: promote `target_ws` to the head of `detached_workspaces`.
            self.detached_workspaces.retain(|&id| id != target_ws);
            self.detached_workspaces.insert(0, target_ws);
            return;
        };

        self.focused_output = Some(target_out);

        let Some(curr_ws) = self.monitors.get(&target_out).map(|m| m.active_workspace) else {
            return;
        };

        if curr_ws == target_ws {
            if self.params.workspace_auto_back_and_forth
                && let Some(prev_ws) = self
                    .monitors
                    .get(&target_out)
                    .and_then(|m| m.previous_workspace)
                && prev_ws != curr_ws
                && self.detached_workspaces.contains(&prev_ws)
            {
                self.detached_workspaces.retain(|&id| id != prev_ws);
                self.detached_workspaces.push(curr_ws);
                if let Some(mon) = self.monitors.get_mut(&target_out) {
                    mon.previous_workspace = Some(curr_ws);
                    mon.active_workspace = prev_ws;
                }
                self.recompute_workspace(prev_ws);
                self.recompute_workspace(curr_ws);
            }
            return;
        }

        // Case A: `target_ws` is currently active on another monitor -> swap workspaces cleanly
        // and recalculate both on their new mixed-DPI output scales!
        if let Some(other_out) = self.output_for_workspace(target_ws) {
            if let Some(mon_a) = self.monitors.get_mut(&target_out) {
                mon_a.previous_workspace = Some(curr_ws);
                mon_a.active_workspace = target_ws;
            }
            if let Some(mon_b) = self.monitors.get_mut(&other_out) {
                mon_b.previous_workspace = Some(target_ws);
                mon_b.active_workspace = curr_ws;
            }
            self.recompute_workspace(target_ws);
            self.recompute_workspace(curr_ws);
            return;
        }

        // Case B: `target_ws` is parked in `detached_workspaces`.
        self.detached_workspaces.retain(|&id| id != target_ws);
        if !self.detached_workspaces.contains(&curr_ws) {
            self.detached_workspaces.push(curr_ws);
        }
        if let Some(mon) = self.monitors.get_mut(&target_out) {
            mon.previous_workspace = Some(curr_ws);
            mon.active_workspace = target_ws;
        }
        self.recompute_workspace(target_ws);
        self.recompute_workspace(curr_ws);
    }

    fn move_window_to_workspace(&mut self, window: W, target: WorkspaceTarget, follow: bool) {
        let Some(src_ws_id) = self.window_workspace(&window) else {
            return;
        };
        let dst_ws_id = self.ensure_workspace_target(&target);

        if src_ws_id == dst_ws_id {
            if follow {
                self.follow_workspace_target(dst_ws_id, window);
            }
            return;
        }

        let src_metrics = self.workspace_metrics(Some(src_ws_id));
        let Some((info, placement, saved_local_rect)) = self
            .workspaces
            .get_mut(src_ws_id)
            .and_then(|ws| ws.remove_window(&window, src_metrics))
        else {
            return;
        };

        let dst_metrics = self.workspace_metrics(Some(dst_ws_id));
        let params = self.params;
        if let Some(dst_ws) = self.workspaces.get_mut(dst_ws_id) {
            match placement {
                WindowPlacement::Tiled => {
                    let _ = dst_ws.insert_tiled(window, info, dst_metrics, &params);
                }
                WindowPlacement::Floating => {
                    if let Some(local_rect) = saved_local_rect {
                        dst_ws.unfullscreen_existing(dst_metrics, &params);
                        if dst_ws.floating.insert_with_local_rect(
                            window,
                            info,
                            local_rect,
                            dst_metrics.output_rect,
                            dst_metrics.working_area,
                            dst_metrics.scale,
                        ) {
                            dst_ws.elements.insert(window, info);
                            dst_ws.focused_window = Some(window);
                        }
                    } else {
                        let _ =
                            dst_ws.insert_floating(window, info, None, true, dst_metrics, &params);
                    }
                }
                WindowPlacement::Fullscreen { was_floating } => {
                    let _ =
                        dst_ws.insert_fullscreen(window, info, was_floating, dst_metrics, &params);
                }
            }
        }

        if follow {
            self.follow_workspace_target(dst_ws_id, window);
        }
    }

    fn follow_workspace_target(&mut self, dst_ws_id: WorkspaceId, window: W) {
        let Some(kind) = self.workspaces.get(dst_ws_id).map(|ws| ws.kind.clone()) else {
            return;
        };
        match kind {
            WorkspaceKind::Special(_) => {
                if !self.monitors.is_empty() {
                    self.active_special_workspace = Some(dst_ws_id);
                    self.recompute_workspace(dst_ws_id);
                }
            }
            WorkspaceKind::Regular(num) => {
                if let Some(out_id) = self.output_for_workspace(dst_ws_id) {
                    self.focused_output = Some(out_id);
                    self.active_special_workspace = None;
                } else {
                    self.switch_workspace(None, num);
                }
            }
        }
        if let Some(ws) = self.workspaces.get_mut(dst_ws_id) {
            let _ = ws.focus_window(window);
        }
    }

    fn toggle_special_workspace(&mut self, raw_name: &str) {
        let spec_id = self.ensure_special_workspace(raw_name);
        if self.active_special_workspace == Some(spec_id) {
            self.active_special_workspace = None;
        } else if !self.monitors.is_empty() {
            self.active_special_workspace = Some(spec_id);
            self.recompute_workspace(spec_id);
        }
    }

    fn ensure_special_workspace(&mut self, raw_name: &str) -> WorkspaceId {
        let clean = normalize_special_name(raw_name);
        if let Some(&id) = self.special_workspaces.get(&clean) {
            return id;
        }
        let id = self
            .workspaces
            .insert_with_key(|k| Workspace::new(k, WorkspaceKind::Special(clean.clone())));
        self.special_workspaces.insert(clean, id);
        id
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
        if let Some(spec_id) = self.active_special_workspace
            && self.workspaces.contains_key(spec_id)
        {
            return Some(spec_id);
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
        let ws_id = self
            .workspaces
            .insert_with_key(|k| Workspace::new(k, WorkspaceKind::Regular(1)));
        self.detached_workspaces.push(ws_id);
        ws_id
    }

    fn output_for_workspace(&self, ws_id: WorkspaceId) -> Option<OutputId> {
        self.monitors
            .iter()
            .find_map(|(&out_id, mon)| (mon.active_workspace == ws_id).then_some(out_id))
    }

    fn output_at_point(&self, x: f64, y: f64) -> Option<OutputId> {
        self.monitors
            .iter()
            .find_map(|(&out_id, mon)| mon.logical_rect.contains_point(x, y).then_some(out_id))
    }

    fn special_workspace_metrics(&self, out_id: OutputId) -> WorkspaceMetrics {
        let Some(mon) = self.monitors.get(&out_id) else {
            return compute_output_working_metrics(
                DETACHED_FALLBACK_RECT,
                OutputScale::default(),
                &self.params,
            );
        };
        let base = compute_output_working_metrics_with_zone(
            mon.logical_rect,
            mon.non_exclusive_rect,
            mon.scale,
            &self.params,
        );
        // Inset special scratchpad working area by 5% on each side so the dimmed regular
        // workspace backdrop (`dim_special = 0.25`) frames the overlay cleanly.
        let inset_x = snap_to_physical_grid(base.working_area.width * 0.05, mon.scale);
        let inset_y = snap_to_physical_grid(base.working_area.height * 0.05, mon.scale);
        let min_unit = mon.scale.min_logical_unit();
        let spec_work = if base.working_area.width > 2.0 * inset_x + 64.0
            && base.working_area.height > 2.0 * inset_y + 48.0
        {
            LogicalRect::new(
                base.working_area.x + inset_x,
                base.working_area.y + inset_y,
                base.working_area.width - 2.0 * inset_x,
                base.working_area.height - 2.0 * inset_y,
            )
            .snap_edges(mon.scale, (min_unit, min_unit))
        } else {
            base.working_area
        };

        WorkspaceMetrics {
            output_rect: base.output_rect,
            working_area: spec_work,
            scale: base.scale,
            effective_half_gap_in: base.effective_half_gap_in,
        }
    }

    fn workspace_metrics(&self, ws_id: Option<WorkspaceId>) -> WorkspaceMetrics {
        if let Some(ws_id) = ws_id {
            if self
                .workspaces
                .get(ws_id)
                .is_some_and(|ws| ws.kind.is_special())
                && let Some(out_id) = self
                    .focused_output
                    .or_else(|| self.monitors.keys().next().copied())
            {
                return self.special_workspace_metrics(out_id);
            }
            if let Some(out_id) = self.output_for_workspace(ws_id)
                && let Some(mon) = self.monitors.get(&out_id)
            {
                return compute_output_working_metrics_with_zone(
                    mon.logical_rect,
                    mon.non_exclusive_rect,
                    mon.scale,
                    &self.params,
                );
            }
        }
        compute_output_working_metrics(DETACHED_FALLBACK_RECT, OutputScale::default(), &self.params)
    }

    fn recompute_workspace(&mut self, ws_id: WorkspaceId) {
        let metrics = self.workspace_metrics(Some(ws_id));
        if let Some(ws) = self.workspaces.get_mut(ws_id) {
            ws.recompute_geometries(metrics);
        }
    }

    fn recompute_all_workspaces(&mut self) {
        let ids: Vec<WorkspaceId> = self.workspaces.keys().collect();
        for ws_id in ids {
            self.recompute_workspace(ws_id);
        }
    }

    fn find_neighbor_output(&self, src_out_id: OutputId, dir: Direction) -> Option<OutputId> {
        let src_mon = self.monitors.get(&src_out_id)?;
        let (src_cx, src_cy) = src_mon.logical_rect.center();

        let mut best: Option<(OutputId, f64)> = None;
        for (&cand_id, cand_mon) in &self.monitors {
            if cand_id == src_out_id {
                continue;
            }
            let (cand_cx, cand_cy) = cand_mon.logical_rect.center();
            let dx = cand_cx - src_cx;
            let dy = cand_cy - src_cy;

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

/// Computes the physical-grid-snapped output bounds, working area, and effective inner half-gap.
#[must_use]
pub fn compute_output_working_metrics(
    output_rect: LogicalRect,
    scale: OutputScale,
    params: &LayoutParams,
) -> WorkspaceMetrics {
    compute_output_working_metrics_with_zone(output_rect, None, scale, params)
}

/// Computes physical-grid-snapped output metrics while honoring an optional `wlr-layer-shell`
/// `non_exclusive_rect` (`02_WM_SPEC.md` §1.3 item 1). Fullscreen windows continue to span
/// `output_rect`, while tiled and floating windows respect `non_exclusive_rect`.
#[must_use]
pub fn compute_output_working_metrics_with_zone(
    output_rect: LogicalRect,
    non_exclusive_rect: Option<LogicalRect>,
    scale: OutputScale,
    params: &LayoutParams,
) -> WorkspaceMetrics {
    let min_unit = scale.min_logical_unit();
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
    let safe_out =
        LogicalRect::new(safe_x, safe_y, safe_w, safe_h).snap_edges(scale, (min_unit, min_unit));

    let zone_base = match non_exclusive_rect {
        Some(zr)
            if zr.x.is_finite()
                && zr.y.is_finite()
                && zr.width.is_finite()
                && zr.height.is_finite()
                && zr.width > 0.0
                && zr.height > 0.0 =>
        {
            let x1 = zr.x.max(safe_out.x).min(safe_out.x + safe_out.width);
            let y1 = zr.y.max(safe_out.y).min(safe_out.y + safe_out.height);
            let x2 = (zr.x + zr.width).max(x1).min(safe_out.x + safe_out.width);
            let y2 = (zr.y + zr.height).max(y1).min(safe_out.y + safe_out.height);
            if x2 - x1 >= min_unit && y2 - y1 >= min_unit {
                LogicalRect::new(x1, y1, x2 - x1, y2 - y1).snap_edges(scale, (min_unit, min_unit))
            } else {
                safe_out
            }
        }
        _ => safe_out,
    };

    let border_s = snap_border_width(params.border_width, scale);
    let gap_out_s = snap_gap(params.gaps_out, scale);
    let gap_in_raw = if params.gaps_in.is_finite() && params.gaps_in > 0.0 {
        params.gaps_in
    } else {
        0.0
    };

    let outer_inset = gap_out_s + border_s;
    let (work_x, work_w) = if zone_base.width > 2.0 * outer_inset + min_unit {
        (
            zone_base.x + outer_inset,
            zone_base.width - 2.0 * outer_inset,
        )
    } else {
        (zone_base.x, zone_base.width)
    };
    let (work_y, work_h) = if zone_base.height > 2.0 * outer_inset + min_unit {
        (
            zone_base.y + outer_inset,
            zone_base.height - 2.0 * outer_inset,
        )
    } else {
        (zone_base.y, zone_base.height)
    };

    let snapped_area =
        LogicalRect::new(work_x, work_y, work_w, work_h).snap_edges(scale, (min_unit, min_unit));
    let effective_half_gap_in = snap_to_physical_grid(gap_in_raw + border_s, scale);

    WorkspaceMetrics {
        output_rect: safe_out,
        working_area: snapped_area,
        scale,
        effective_half_gap_in,
    }
}

fn normalize_special_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("special:").unwrap_or(trimmed).trim();
    if stripped.is_empty() {
        String::from("scratch")
    } else {
        String::from(stripped)
    }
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
