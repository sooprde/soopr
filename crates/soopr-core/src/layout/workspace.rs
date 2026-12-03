use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::{
    geometry::{LogicalRect, OutputScale},
    id::WorkspaceId,
    layout::{
        Direction, ElementInfo, LayoutElement, LayoutParams, PositionedWindow, TargetMode,
        WindowPlacement,
        dwindle::{DwindleTree, SplitAxis},
        floating::FloatingStack,
    },
};

/// Classification of a workspace (`02_WM_SPEC.md` §1.4).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkspaceKind {
    /// Standard numbered workspace (`1..=10`, or dynamic overflow).
    Regular(u8),
    /// Scratchpad / overlay workspace (`special:<name>`).
    Special(String),
}

impl WorkspaceKind {
    #[inline]
    #[must_use]
    pub const fn is_special(&self) -> bool {
        matches!(self, Self::Special(_))
    }
}

/// Previous mode saved when a window enters `Fullscreen` so `ToggleFullscreen` restores accurately.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FullscreenRestoreMode {
    Tiled,
    Floating {
        saved_raw_local_rect: Option<LogicalRect>,
    },
}

impl FullscreenRestoreMode {
    #[inline]
    #[must_use]
    pub const fn was_floating(self) -> bool {
        matches!(self, Self::Floating { .. })
    }
}

/// Exclusive fullscreen slot on a workspace.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FullscreenEntry<W: LayoutElement> {
    pub window: W,
    pub restore: FullscreenRestoreMode,
}

/// Pre-snapped output & working-area metrics passed when computing workspace geometries.
#[derive(Debug, Clone, Copy)]
pub struct WorkspaceMetrics {
    pub output_rect: LogicalRect,
    pub working_area: LogicalRect,
    pub scale: OutputScale,
    pub effective_half_gap_in: f64,
}

/// Pure workspace container enforcing **Architectural Invariant #2 (Single Source of Window Mode)**:
/// every window in `elements` resides in **exactly one** of `tree` (Tiled), `floating` (Floating),
/// or `fullscreen` (Fullscreen).
#[derive(Debug, Clone)]
pub struct Workspace<W: LayoutElement> {
    pub id: WorkspaceId,
    pub kind: WorkspaceKind,
    pub tree: DwindleTree<W>,
    pub floating: FloatingStack<W>,
    pub fullscreen: Option<FullscreenEntry<W>>,
    pub elements: IndexMap<W, ElementInfo>,
    pub focused_window: Option<W>,
}

impl<W: LayoutElement> Workspace<W> {
    #[must_use]
    pub fn new(id: WorkspaceId, kind: WorkspaceKind) -> Self {
        Self {
            id,
            kind,
            tree: DwindleTree::new(),
            floating: FloatingStack::new(),
            fullscreen: None,
            elements: IndexMap::new(),
            focused_window: None,
        }
    }

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    /// Returns the exclusive placement mode of `window` within this workspace, if present.
    #[must_use]
    pub fn placement_of(&self, window: &W) -> Option<WindowPlacement> {
        if let Some(fs) = self.fullscreen
            && fs.window == *window
        {
            return Some(WindowPlacement::Fullscreen {
                was_floating: fs.restore.was_floating(),
            });
        }
        if self.floating.contains(window) {
            return Some(WindowPlacement::Floating);
        }
        if self.tree.contains(window) {
            return Some(WindowPlacement::Tiled);
        }
        None
    }

    /// Inserts `window` as `Tiled`. If another window is currently fullscreen on this workspace,
    /// that window is atomically restored to its previous mode first so the new window is visible.
    pub fn insert_tiled(
        &mut self,
        window: W,
        info: ElementInfo,
        metrics: WorkspaceMetrics,
        params: &LayoutParams,
    ) -> bool {
        if self.elements.contains_key(&window) {
            return false;
        }
        self.unfullscreen_existing(metrics, params);

        let focus_hint = self.focused_window.filter(|w| self.tree.contains(w));
        if self.tree.insert(
            window,
            focus_hint,
            metrics.working_area,
            params.default_split_ratio,
            params.smart_split,
        ) {
            self.elements.insert(window, info);
            self.focused_window = Some(window);
            self.tree.recompute_geometries(
                metrics.working_area,
                metrics.scale,
                metrics.effective_half_gap_in,
            );
            true
        } else {
            false
        }
    }

    /// Inserts `window` as `Floating` at the top of the Z-stack.
    pub fn insert_floating(
        &mut self,
        window: W,
        info: ElementInfo,
        explicit_rect: Option<LogicalRect>,
        center: bool,
        metrics: WorkspaceMetrics,
        params: &LayoutParams,
    ) -> bool {
        if self.elements.contains_key(&window) {
            return false;
        }
        self.unfullscreen_existing(metrics, params);

        if self.floating.insert(
            window,
            info,
            explicit_rect,
            center,
            metrics.output_rect,
            metrics.working_area,
            metrics.scale,
        ) {
            self.elements.insert(window, info);
            self.focused_window = Some(window);
            true
        } else {
            false
        }
    }

    /// Inserts `window` directly into `Fullscreen`. Any existing fullscreen window on this
    /// workspace is atomically restored to its prior mode first.
    pub fn insert_fullscreen(
        &mut self,
        window: W,
        info: ElementInfo,
        was_floating: bool,
        metrics: WorkspaceMetrics,
        params: &LayoutParams,
    ) -> bool {
        if self.elements.contains_key(&window) {
            return false;
        }
        self.unfullscreen_existing(metrics, params);

        let restore = if was_floating {
            FullscreenRestoreMode::Floating {
                saved_raw_local_rect: None,
            }
        } else {
            FullscreenRestoreMode::Tiled
        };

        self.fullscreen = Some(FullscreenEntry { window, restore });
        self.elements.insert(window, info);
        self.focused_window = Some(window);
        true
    }

    /// Removes `window` from whichever exclusive container holds it and returns `(info, placement, saved_local_rect)`
    /// so cross-workspace moves can preserve exact mode and floating geometry.
    pub fn remove_window(
        &mut self,
        window: &W,
        metrics: WorkspaceMetrics,
    ) -> Option<(ElementInfo, WindowPlacement, Option<LogicalRect>)> {
        let info = self.elements.swap_remove(window)?;
        let mut fallback_from_tree = None;

        let (placement, saved_local) = if let Some(fs) = self.fullscreen
            && fs.window == *window
        {
            self.fullscreen = None;
            let saved = match fs.restore {
                FullscreenRestoreMode::Tiled => None,
                FullscreenRestoreMode::Floating {
                    saved_raw_local_rect,
                } => saved_raw_local_rect,
            };
            (
                WindowPlacement::Fullscreen {
                    was_floating: fs.restore.was_floating(),
                },
                saved,
            )
        } else if let Some(entry) = self.floating.remove(window) {
            (WindowPlacement::Floating, Some(entry.raw_local_rect))
        } else {
            let (removed, fallback) = self.tree.remove(window);
            if removed {
                fallback_from_tree = fallback;
                self.tree.recompute_geometries(
                    metrics.working_area,
                    metrics.scale,
                    metrics.effective_half_gap_in,
                );
            }
            (WindowPlacement::Tiled, None)
        };

        if self.focused_window == Some(*window) {
            self.focused_window = self.choose_fallback_focus(fallback_from_tree);
        }

        Some((info, placement, saved_local))
    }

    /// Transitions `window` between `Tiled`, `Floating`, and `Fullscreen` strictly atomically:
    /// `window` is always detached from its source structure before entering the destination structure.
    pub fn set_window_mode(
        &mut self,
        window: W,
        target: TargetMode,
        metrics: WorkspaceMetrics,
        params: &LayoutParams,
    ) -> bool {
        let Some(&info) = self.elements.get(&window) else {
            return false;
        };
        let Some(current_placement) = self.placement_of(&window) else {
            return false;
        };

        let resolved_target = match (current_placement, target) {
            (WindowPlacement::Tiled, TargetMode::Tiled)
            | (WindowPlacement::Floating, TargetMode::Floating)
            | (WindowPlacement::Fullscreen { .. }, TargetMode::Fullscreen) => return false,

            (WindowPlacement::Tiled, TargetMode::ToggleFloating) => TargetMode::Floating,
            (WindowPlacement::Floating, TargetMode::ToggleFloating) => TargetMode::Tiled,
            (WindowPlacement::Fullscreen { .. }, TargetMode::ToggleFloating) => {
                TargetMode::Floating
            }

            (WindowPlacement::Tiled | WindowPlacement::Floating, TargetMode::ToggleFullscreen) => {
                TargetMode::Fullscreen
            }
            (
                WindowPlacement::Fullscreen { was_floating },
                TargetMode::ToggleFullscreen,
            ) => {
                if was_floating {
                    TargetMode::Floating
                } else {
                    TargetMode::Tiled
                }
            }
            (_, explicit) => explicit,
        };

        match (current_placement, resolved_target) {
            // Tiled -> Floating
            (WindowPlacement::Tiled, TargetMode::Floating) => {
                let prev_tile_rect = self.tree.leaf_rect(&window);
                let (removed, _) = self.tree.remove(&window);
                if !removed {
                    return false;
                }
                self.tree.recompute_geometries(
                    metrics.working_area,
                    metrics.scale,
                    metrics.effective_half_gap_in,
                );
                // Give newly floated window a centered, slightly inset size so floating state is visually distinct.
                let float_rect = prev_tile_rect.map(|r| {
                    let w = (r.width * 0.78).max(320.0).min(metrics.working_area.width);
                    let h = (r.height * 0.78)
                        .max(240.0)
                        .min(metrics.working_area.height);
                    LogicalRect::new(r.x + (r.width - w) * 0.5, r.y + (r.height - h) * 0.5, w, h)
                });
                let _ = self.floating.insert(
                    window,
                    info,
                    float_rect,
                    float_rect.is_none(),
                    metrics.output_rect,
                    metrics.working_area,
                    metrics.scale,
                );
                self.focused_window = Some(window);
                true
            }

            // Floating -> Tiled
            (WindowPlacement::Floating, TargetMode::Tiled) => {
                if self.floating.remove(&window).is_none() {
                    return false;
                }
                let focus_hint = self.focused_window.filter(|w| *w != window && self.tree.contains(w));
                let _ = self.tree.insert(
                    window,
                    focus_hint,
                    metrics.working_area,
                    params.default_split_ratio,
                    params.smart_split,
                );
                self.tree.recompute_geometries(
                    metrics.working_area,
                    metrics.scale,
                    metrics.effective_half_gap_in,
                );
                self.focused_window = Some(window);
                true
            }

            // Tiled -> Fullscreen
            (WindowPlacement::Tiled, TargetMode::Fullscreen) => {
                self.unfullscreen_existing(metrics, params);
                let (removed, _) = self.tree.remove(&window);
                if !removed {
                    return false;
                }
                self.tree.recompute_geometries(
                    metrics.working_area,
                    metrics.scale,
                    metrics.effective_half_gap_in,
                );
                self.fullscreen = Some(FullscreenEntry {
                    window,
                    restore: FullscreenRestoreMode::Tiled,
                });
                self.focused_window = Some(window);
                true
            }

            // Floating -> Fullscreen
            (WindowPlacement::Floating, TargetMode::Fullscreen) => {
                self.unfullscreen_existing(metrics, params);
                let Some(entry) = self.floating.remove(&window) else {
                    return false;
                };
                self.fullscreen = Some(FullscreenEntry {
                    window,
                    restore: FullscreenRestoreMode::Floating {
                        saved_raw_local_rect: Some(entry.raw_local_rect),
                    },
                });
                self.focused_window = Some(window);
                true
            }

            // Fullscreen -> Tiled
            (WindowPlacement::Fullscreen { .. }, TargetMode::Tiled) => {
                let Some(fs) = self.fullscreen.take() else {
                    return false;
                };
                debug_assert_eq!(fs.window, window);
                let focus_hint = self.tree.windows().last();
                let _ = self.tree.insert(
                    window,
                    focus_hint,
                    metrics.working_area,
                    params.default_split_ratio,
                    params.smart_split,
                );
                self.tree.recompute_geometries(
                    metrics.working_area,
                    metrics.scale,
                    metrics.effective_half_gap_in,
                );
                self.focused_window = Some(window);
                true
            }

            // Fullscreen -> Floating
            (WindowPlacement::Fullscreen { .. }, TargetMode::Floating) => {
                let Some(fs) = self.fullscreen.take() else {
                    return false;
                };
                debug_assert_eq!(fs.window, window);
                let saved_local = match fs.restore {
                    FullscreenRestoreMode::Floating {
                        saved_raw_local_rect,
                    } => saved_raw_local_rect,
                    FullscreenRestoreMode::Tiled => None,
                };
                if let Some(local_rect) = saved_local {
                    let _ = self.floating.insert_with_local_rect(
                        window,
                        info,
                        local_rect,
                        metrics.output_rect,
                        metrics.working_area,
                        metrics.scale,
                    );
                } else {
                    let _ = self.floating.insert(
                        window,
                        info,
                        None,
                        true,
                        metrics.output_rect,
                        metrics.working_area,
                        metrics.scale,
                    );
                }
                self.focused_window = Some(window);
                true
            }

            _ => false,
        }
    }

    /// Restores any active fullscreen window back to its previous `Tiled` or `Floating` container.
    pub fn unfullscreen_existing(
        &mut self,
        metrics: WorkspaceMetrics,
        params: &LayoutParams,
    ) -> Option<W> {
        let fs = self.fullscreen.take()?;
        let info = self.elements.get(&fs.window).copied().unwrap_or_default();

        match fs.restore {
            FullscreenRestoreMode::Tiled => {
                let focus_hint = self.focused_window.filter(|w| self.tree.contains(w));
                let _ = self.tree.insert(
                    fs.window,
                    focus_hint,
                    metrics.working_area,
                    params.default_split_ratio,
                    params.smart_split,
                );
                self.tree.recompute_geometries(
                    metrics.working_area,
                    metrics.scale,
                    metrics.effective_half_gap_in,
                );
            }
            FullscreenRestoreMode::Floating {
                saved_raw_local_rect,
            } => {
                if let Some(local_rect) = saved_raw_local_rect {
                    let _ = self.floating.insert_with_local_rect(
                        fs.window,
                        info,
                        local_rect,
                        metrics.output_rect,
                        metrics.working_area,
                        metrics.scale,
                    );
                } else {
                    let _ = self.floating.insert(
                        fs.window,
                        info,
                        None,
                        true,
                        metrics.output_rect,
                        metrics.working_area,
                        metrics.scale,
                    );
                }
            }
        }

        Some(fs.window)
    }

    /// Focuses `window` inside this workspace, raising it to the top of Z-order if floating.
    pub fn focus_window(&mut self, window: W) -> bool {
        if !self.elements.contains_key(&window) {
            return false;
        }
        if self.floating.contains(&window) {
            let _ = self.floating.raise(window);
        }
        self.focused_window = Some(window);
        true
    }

    /// Finds a directional focus target within this workspace across floating or tiled layers.
    #[must_use]
    pub fn find_directional_focus(&self, dir: Direction) -> Option<W> {
        if self.fullscreen.is_some() {
            return None;
        }
        let src = self.focused_window?;
        if self.floating.contains(&src) {
            self.floating
                .find_directional_neighbor(src, dir)
                .or_else(|| self.tree.windows().next())
        } else if self.tree.contains(&src) {
            self.tree.find_directional_neighbor(src, dir)
        } else {
            None
        }
    }

    /// Resizes the currently focused window in this workspace (either split ratio for `Tiled` or
    /// right/bottom edge for `Floating`).
    pub fn resize_active(&mut self, dx: f64, dy: f64, metrics: WorkspaceMetrics) -> bool {
        let Some(active_win) = self.focused_window else {
            return false;
        };
        if self.fullscreen.is_some_and(|fs| fs.window == active_win) {
            return false;
        }
        if let Some(curr_rect) = self.floating.rect_of(&active_win) {
            let constraints = self
                .elements
                .get(&active_win)
                .map(|i| i.constraints)
                .unwrap_or_default();
            let edges = match (dx.abs() > 1e-6, dy.abs() > 1e-6) {
                (true, true) => crate::geometry::ResizeEdge::BottomRight,
                (true, false) => crate::geometry::ResizeEdge::Right,
                (false, true) => crate::geometry::ResizeEdge::Bottom,
                (false, false) => return false,
            };
            return self.floating.resize_window(
                active_win,
                curr_rect,
                edges,
                dx,
                dy,
                constraints,
                metrics.output_rect,
                metrics.scale,
            );
        }

        let changed_x = self
            .tree
            .resize_from_leaf(active_win, SplitAxis::Horizontal, dx);
        let changed_y = self
            .tree
            .resize_from_leaf(active_win, SplitAxis::Vertical, dy);
        if changed_x || changed_y {
            self.tree.recompute_geometries(
                metrics.working_area,
                metrics.scale,
                metrics.effective_half_gap_in,
            );
            return true;
        }
        false
    }

    /// Recomputes both `DwindleTree` and `FloatingStack` geometries onto `metrics`.
    pub fn recompute_geometries(&mut self, metrics: WorkspaceMetrics) {
        self.tree.recompute_geometries(
            metrics.working_area,
            metrics.scale,
            metrics.effective_half_gap_in,
        );
        self.floating.recompute_geometries(
            &self.elements,
            metrics.output_rect,
            metrics.working_area,
            metrics.scale,
        );
    }

    /// Appends visible windows of this workspace in **front-to-back** order into `out`
    /// (`Fullscreen` OR `Floating` top-to-bottom followed by `Tiled`).
    pub fn collect_visible_front_to_back(
        &self,
        metrics: WorkspaceMetrics,
        effective_focus: Option<W>,
        allow_direct_scanout: bool,
        out: &mut Vec<PositionedWindow<W>>,
    ) {
        let is_special = self.kind.is_special();
        let min_unit = metrics.scale.min_logical_unit();

        if let Some(fs) = self.fullscreen {
            let fs_rect = metrics
                .output_rect
                .snap_edges(metrics.scale, (min_unit, min_unit));
            let cfg_w = saturating_positive_i32(fs_rect.width.round());
            let cfg_h = saturating_positive_i32(fs_rect.height.round());
            out.push(PositionedWindow {
                window: fs.window,
                render_rect: fs_rect,
                configure_size: (cfg_w, cfg_h),
                placement: WindowPlacement::Fullscreen {
                    was_floating: fs.restore.was_floating(),
                },
                is_focused: effective_focus == Some(fs.window),
                is_in_special_workspace: is_special,
                is_fullscreen_direct_scanout_candidate: allow_direct_scanout && !is_special,
            });
            return;
        }

        // 1. Floating windows from top of Z-stack down to bottom.
        for entry in self.floating.entries_front_to_back() {
            let r = entry.snapped_rect;
            let cfg_w = saturating_positive_i32(r.width.round());
            let cfg_h = saturating_positive_i32(r.height.round());
            out.push(PositionedWindow {
                window: entry.window,
                render_rect: r,
                configure_size: (cfg_w, cfg_h),
                placement: WindowPlacement::Floating,
                is_focused: effective_focus == Some(entry.window),
                is_in_special_workspace: is_special,
                is_fullscreen_direct_scanout_candidate: false,
            });
        }

        // 2. Tiled windows below floating windows.
        self.tree
            .collect_positioned_windows(effective_focus, is_special, out);
    }

    /// Appends **all** windows of this workspace (even tiled/floating windows behind an active
    /// fullscreen window) so `sync_layout_and_focus` keeps every window's mode and configure state accurate.
    pub fn collect_all_windows_for_configure(
        &self,
        metrics: WorkspaceMetrics,
        effective_focus: Option<W>,
        allow_direct_scanout: bool,
        out: &mut Vec<PositionedWindow<W>>,
    ) {
        let is_special = self.kind.is_special();
        let min_unit = metrics.scale.min_logical_unit();

        if let Some(fs) = self.fullscreen {
            let fs_rect = metrics
                .output_rect
                .snap_edges(metrics.scale, (min_unit, min_unit));
            let cfg_w = saturating_positive_i32(fs_rect.width.round());
            let cfg_h = saturating_positive_i32(fs_rect.height.round());
            out.push(PositionedWindow {
                window: fs.window,
                render_rect: fs_rect,
                configure_size: (cfg_w, cfg_h),
                placement: WindowPlacement::Fullscreen {
                    was_floating: fs.restore.was_floating(),
                },
                is_focused: effective_focus == Some(fs.window),
                is_in_special_workspace: is_special,
                is_fullscreen_direct_scanout_candidate: allow_direct_scanout && !is_special,
            });
        }

        for entry in self.floating.entries_front_to_back() {
            let r = entry.snapped_rect;
            let cfg_w = saturating_positive_i32(r.width.round());
            let cfg_h = saturating_positive_i32(r.height.round());
            out.push(PositionedWindow {
                window: entry.window,
                render_rect: r,
                configure_size: (cfg_w, cfg_h),
                placement: WindowPlacement::Floating,
                is_focused: effective_focus == Some(entry.window) && self.fullscreen.is_none(),
                is_in_special_workspace: is_special,
                is_fullscreen_direct_scanout_candidate: false,
            });
        }

        let tile_focus = if self.fullscreen.is_none() {
            effective_focus
        } else {
            None
        };
        self.tree
            .collect_positioned_windows(tile_focus, is_special, out);
    }

    fn choose_fallback_focus(&self, tree_fallback: Option<W>) -> Option<W> {
        if let Some(fs) = self.fullscreen {
            return Some(fs.window);
        }
        tree_fallback
            .or_else(|| self.floating.top_window())
            .or_else(|| self.tree.windows().last())
    }
}

#[inline]
fn saturating_positive_i32(val: f64) -> i32 {
    if !val.is_finite() || val <= 1.0 {
        1
    } else if val >= f64::from(i32::MAX) {
        i32::MAX
    } else {
        val as i32
    }
}
