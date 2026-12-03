use indexmap::IndexMap;
use slotmap::SlotMap;

use crate::{
    geometry::{LogicalRect, OutputScale, snap_to_physical_grid},
    id::SplitNodeId,
    layout::{Direction, LayoutElement, PositionedTile, PositionedWindow, WindowPlacement},
};

/// Minimum allowed split ratio (`10%`) for an internal BSP node (`02_WM_SPEC.md` §1.2).
pub const MIN_SPLIT_RATIO: f64 = 0.10;
/// Maximum allowed split ratio (`90%`) for an internal BSP node (`02_WM_SPEC.md` §1.2).
pub const MAX_SPLIT_RATIO: f64 = 0.90;

/// Tangent of the 65-degree half-angle directional cone (`tan(65°)`).
const CONE_TAN_65_DEG: f64 = 2.144_506_920_509_558_6;

/// Partitioning axis of an internal Dwindle BSP node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitAxis {
    /// Divides available width into left (`first`) and right (`second`) children.
    Horizontal,
    /// Divides available height into top (`first`) and bottom (`second`) children.
    Vertical,
}

/// A single arena-allocated node inside [`DwindleTree`].
#[derive(Debug, Clone)]
pub struct SplitNode<W: LayoutElement> {
    pub parent: Option<SplitNodeId>,
    pub kind: SplitNodeKind<W>,
    /// Last computed logical rectangle used for smart-split and directional hit-testing.
    pub cached_rect: LogicalRect,
}

/// Discriminant payload of a [`SplitNode`].
#[derive(Debug, Clone)]
pub enum SplitNodeKind<W: LayoutElement> {
    Internal {
        axis: SplitAxis,
        /// Fraction of space allocated to `first`, strictly clamped to `[0.10, 0.90]`.
        ratio: f64,
        first: SplitNodeId,
        second: SplitNodeId,
    },
    Leaf {
        window: W,
    },
}

/// Dynamic Binary Space Partitioning (Dwindle BSP) tree backed by [`SlotMap`] with zero raw pointers.
#[derive(Debug, Clone)]
pub struct DwindleTree<W: LayoutElement> {
    pub nodes: SlotMap<SplitNodeId, SplitNode<W>>,
    pub root: Option<SplitNodeId>,
    pub preselect_direction: Option<Direction>,
    window_to_leaf: IndexMap<W, SplitNodeId>,
}

impl<W: LayoutElement> Default for DwindleTree<W> {
    fn default() -> Self {
        Self::new()
    }
}

impl<W: LayoutElement> DwindleTree<W> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            nodes: SlotMap::with_key(),
            root: None,
            preselect_direction: None,
            window_to_leaf: IndexMap::new(),
        }
    }

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.window_to_leaf.is_empty()
    }

    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.window_to_leaf.len()
    }

    #[inline]
    #[must_use]
    pub fn contains(&self, window: &W) -> bool {
        self.window_to_leaf.contains_key(window)
    }

    pub fn windows(&self) -> impl Iterator<Item = W> + '_ {
        self.window_to_leaf.keys().copied()
    }

    #[must_use]
    pub fn leaf_rect(&self, window: &W) -> Option<LogicalRect> {
        let leaf_id = *self.window_to_leaf.get(window)?;
        self.nodes.get(leaf_id).map(|n| n.cached_rect)
    }

    /// Predicts the snapped logical rectangle a newly inserted window would receive without mutating
    /// the tree, enabling accurate first-commit `xdg_toplevel.configure` sizing.
    #[must_use]
    pub fn predict_next_rect(
        &self,
        focused: Option<W>,
        working_area: LogicalRect,
        scale: OutputScale,
        gap_in: f64,
        default_ratio: f64,
        smart_split: bool,
    ) -> LogicalRect {
        let min_unit = min_logical_unit(scale);
        let safe_area = sanitize_working_area(working_area, scale, min_unit);

        let Some(target_leaf_id) = self.select_split_target(focused) else {
            return safe_area;
        };
        let Some(target_node) = self.nodes.get(target_leaf_id) else {
            return safe_area;
        };

        let parent_rect = sanitize_working_area(target_node.cached_rect, scale, min_unit);
        let (axis, new_is_first) = decide_split(self.preselect_direction, parent_rect, smart_split);
        let ratio = sanitize_ratio(default_ratio);
        let (first_rect, second_rect) =
            split_rect_snapped(parent_rect, axis, ratio, scale, gap_in, min_unit);

        if new_is_first {
            first_rect
        } else {
            second_rect
        }
    }

    /// Inserts `window` into the BSP tree in `O(1)` time.
    /// Returns `false` without mutating if `window` is already present.
    pub fn insert(
        &mut self,
        window: W,
        focused: Option<W>,
        working_area: LogicalRect,
        default_ratio: f64,
        smart_split: bool,
    ) -> bool {
        if self.window_to_leaf.contains_key(&window) {
            return false;
        }

        let Some(target_leaf_id) = self.select_split_target(focused) else {
            let root_id = self.nodes.insert(SplitNode {
                parent: None,
                kind: SplitNodeKind::Leaf { window },
                cached_rect: working_area,
            });
            self.root = Some(root_id);
            self.window_to_leaf.insert(window, root_id);
            self.preselect_direction = None;
            return true;
        };

        let Some(target_snapshot) = self.nodes.get(target_leaf_id).cloned() else {
            return false;
        };
        let SplitNodeKind::Leaf { window: old_window } = target_snapshot.kind else {
            return false;
        };

        let preselect = self.preselect_direction.take();
        let (axis, new_is_first) =
            decide_split(preselect, target_snapshot.cached_rect, smart_split);
        let ratio = sanitize_ratio(default_ratio);

        let moved_old_leaf = self.nodes.insert(SplitNode {
            parent: Some(target_leaf_id),
            kind: SplitNodeKind::Leaf { window: old_window },
            cached_rect: target_snapshot.cached_rect,
        });
        let new_leaf = self.nodes.insert(SplitNode {
            parent: Some(target_leaf_id),
            kind: SplitNodeKind::Leaf { window },
            cached_rect: target_snapshot.cached_rect,
        });

        let (first, second) = if new_is_first {
            (new_leaf, moved_old_leaf)
        } else {
            (moved_old_leaf, new_leaf)
        };

        if let Some(internal_slot) = self.nodes.get_mut(target_leaf_id) {
            internal_slot.kind = SplitNodeKind::Internal {
                axis,
                ratio,
                first,
                second,
            };
        }

        self.window_to_leaf.insert(old_window, moved_old_leaf);
        self.window_to_leaf.insert(window, new_leaf);
        true
    }

    /// Removes `window` from the BSP tree, promoting its sibling in `O(1)` while preserving all
    /// ancestor split ratios (`preserve_split = true`).
    ///
    /// Returns `(removed, fallback_focus)` where `fallback_focus` is the closest surviving window
    /// in the promoted sibling subtree (if any).
    pub fn remove(&mut self, window: &W) -> (bool, Option<W>) {
        let Some(leaf_id) = self.window_to_leaf.swap_remove(window) else {
            return (false, None);
        };
        let Some(leaf_node) = self.nodes.remove(leaf_id) else {
            return (false, None);
        };

        let Some(parent_id) = leaf_node.parent else {
            self.root = None;
            return (true, None);
        };

        let Some(parent_node) = self.nodes.remove(parent_id) else {
            return (true, self.window_to_leaf.keys().last().copied());
        };

        let SplitNodeKind::Internal { first, second, .. } = parent_node.kind else {
            return (true, self.window_to_leaf.keys().last().copied());
        };

        let sibling_id = if first == leaf_id { second } else { first };
        if let Some(sibling_node) = self.nodes.get_mut(sibling_id) {
            sibling_node.parent = parent_node.parent;
        }

        match parent_node.parent {
            None => {
                self.root = Some(sibling_id);
            }
            Some(grandparent_id) => {
                if let Some(gp_node) = self.nodes.get_mut(grandparent_id)
                    && let SplitNodeKind::Internal {
                        first: gp_first,
                        second: gp_second,
                        ..
                    } = &mut gp_node.kind
                {
                    if *gp_first == parent_id {
                        *gp_first = sibling_id;
                    } else if *gp_second == parent_id {
                        *gp_second = sibling_id;
                    }
                }
            }
        }

        let fallback = self
            .first_leaf_in_subtree(sibling_id)
            .or_else(|| self.window_to_leaf.keys().last().copied());
        (true, fallback)
    }

    /// Swaps two leaf windows directly in-place without altering tree topology or split ratios.
    pub fn swap_windows(&mut self, win_a: W, win_b: W) -> bool {
        if win_a == win_b {
            return false;
        }
        let Some(&leaf_a) = self.window_to_leaf.get(&win_a) else {
            return false;
        };
        let Some(&leaf_b) = self.window_to_leaf.get(&win_b) else {
            return false;
        };

        let Some([node_a, node_b]) = self.nodes.get_disjoint_mut([leaf_a, leaf_b]) else {
            return false;
        };
        node_a.kind = SplitNodeKind::Leaf { window: win_b };
        node_b.kind = SplitNodeKind::Leaf { window: win_a };

        self.window_to_leaf.insert(win_a, leaf_b);
        self.window_to_leaf.insert(win_b, leaf_a);
        true
    }

    /// Walks upward from `window`'s leaf to the nearest ancestor matching `target_axis` and adjusts
    /// its split ratio by `delta / parent_span`, clamped to `[0.10, 0.90]`.
    pub fn resize_from_leaf(&mut self, window: W, target_axis: SplitAxis, delta: f64) -> bool {
        if !delta.is_finite() || delta.abs() <= 1e-6 {
            return false;
        }
        let Some(&start_id) = self.window_to_leaf.get(&window) else {
            return false;
        };

        let mut cursor = self.nodes.get(start_id).and_then(|n| n.parent);
        let mut steps = 0usize;
        let max_steps = self.nodes.len().saturating_add(1);

        while let Some(curr_id) = cursor {
            if steps >= max_steps {
                break;
            }
            steps += 1;

            let Some(node) = self.nodes.get_mut(curr_id) else {
                break;
            };
            let parent_next = node.parent;
            let parent_rect = node.cached_rect;

            if let SplitNodeKind::Internal { axis, ratio, .. } = &mut node.kind
                && *axis == target_axis
            {
                let span = match target_axis {
                    SplitAxis::Horizontal => parent_rect.width,
                    SplitAxis::Vertical => parent_rect.height,
                };
                if span > 1e-3 && span.is_finite() {
                    *ratio = (*ratio + delta / span).clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
                    return true;
                }
                return false;
            }

            cursor = parent_next;
        }

        false
    }

    /// Recomputes all node rectangles from `working_area` snapped to the output's physical pixel grid.
    pub fn recompute_geometries(
        &mut self,
        working_area: LogicalRect,
        scale: OutputScale,
        gap_in: f64,
    ) {
        let Some(root_id) = self.root else {
            return;
        };

        let min_unit = min_logical_unit(scale);
        let root_rect = sanitize_working_area(working_area, scale, min_unit);

        let mut stack = Vec::with_capacity(self.nodes.len());
        stack.push((root_id, root_rect));

        while let Some((node_id, rect)) = stack.pop() {
            let children = if let Some(node) = self.nodes.get_mut(node_id) {
                node.cached_rect = rect;
                match node.kind {
                    SplitNodeKind::Internal {
                        axis,
                        ratio,
                        first,
                        second,
                    } => Some((axis, ratio, first, second)),
                    SplitNodeKind::Leaf { .. } => None,
                }
            } else {
                None
            };

            if let Some((axis, ratio, first, second)) = children {
                let (first_rect, second_rect) =
                    split_rect_snapped(rect, axis, ratio, scale, gap_in, min_unit);
                stack.push((second, second_rect));
                stack.push((first, first_rect));
            }
        }
    }

    /// Appends positioned tiles in tree order into `out`.
    pub fn collect_tiles(&self, focused: Option<W>, out: &mut Vec<PositionedTile<W>>) {
        let Some(root_id) = self.root else {
            return;
        };

        let mut stack = Vec::with_capacity(self.nodes.len());
        stack.push(root_id);

        while let Some(node_id) = stack.pop() {
            let Some(node) = self.nodes.get(node_id) else {
                continue;
            };
            match node.kind {
                SplitNodeKind::Internal { first, second, .. } => {
                    stack.push(second);
                    stack.push(first);
                }
                SplitNodeKind::Leaf { window } => {
                    let render_rect = node.cached_rect;
                    let cfg_w = saturating_positive_i32(render_rect.width.round());
                    let cfg_h = saturating_positive_i32(render_rect.height.round());
                    out.push(PositionedTile {
                        window,
                        render_rect,
                        configure_size: (cfg_w, cfg_h),
                        is_focused: focused == Some(window),
                    });
                }
            }
        }
    }

    /// Appends tiled windows as [`PositionedWindow`] entries in tree order into `out`.
    pub fn collect_positioned_windows(
        &self,
        focused: Option<W>,
        is_in_special_workspace: bool,
        out: &mut Vec<PositionedWindow<W>>,
    ) {
        let Some(root_id) = self.root else {
            return;
        };

        let mut stack = Vec::with_capacity(self.nodes.len());
        stack.push(root_id);

        while let Some(node_id) = stack.pop() {
            let Some(node) = self.nodes.get(node_id) else {
                continue;
            };
            match node.kind {
                SplitNodeKind::Internal { first, second, .. } => {
                    stack.push(second);
                    stack.push(first);
                }
                SplitNodeKind::Leaf { window } => {
                    let render_rect = node.cached_rect;
                    let cfg_w = saturating_positive_i32(render_rect.width.round());
                    let cfg_h = saturating_positive_i32(render_rect.height.round());
                    out.push(PositionedWindow {
                        window,
                        render_rect,
                        configure_size: (cfg_w, cfg_h),
                        placement: WindowPlacement::Tiled,
                        is_focused: focused == Some(window),
                        is_in_special_workspace,
                        is_fullscreen_direct_scanout_candidate: false,
                    });
                }
            }
        }
    }

    /// Finds the best neighbor in `dir` within the half-plane / `<= 65°` cone minimizing
    /// `D = Δ_primary + 2.5 * Δ_orthogonal - overlap_bonus` (`02_WM_SPEC.md` §1.2).
    #[must_use]
    pub fn find_directional_neighbor(&self, source: W, dir: Direction) -> Option<W> {
        let src_rect = self.leaf_rect(&source)?;
        let src_cx = src_rect.x + src_rect.width * 0.5;
        let src_cy = src_rect.y + src_rect.height * 0.5;

        let mut best: Option<(W, f64)> = None;

        for (&cand_win, &cand_leaf_id) in &self.window_to_leaf {
            if cand_win == source {
                continue;
            }
            let Some(cand_node) = self.nodes.get(cand_leaf_id) else {
                continue;
            };
            let cand_rect = cand_node.cached_rect;
            let cand_cx = cand_rect.x + cand_rect.width * 0.5;
            let cand_cy = cand_rect.y + cand_rect.height * 0.5;

            let dx = cand_cx - src_cx;
            let dy = cand_cy - src_cy;

            let (primary, orthogonal, overlap) = match dir {
                Direction::Left => (
                    -dx,
                    dy.abs(),
                    interval_overlap(
                        src_rect.y,
                        src_rect.y + src_rect.height,
                        cand_rect.y,
                        cand_rect.y + cand_rect.height,
                    ),
                ),
                Direction::Right => (
                    dx,
                    dy.abs(),
                    interval_overlap(
                        src_rect.y,
                        src_rect.y + src_rect.height,
                        cand_rect.y,
                        cand_rect.y + cand_rect.height,
                    ),
                ),
                Direction::Up => (
                    -dy,
                    dx.abs(),
                    interval_overlap(
                        src_rect.x,
                        src_rect.x + src_rect.width,
                        cand_rect.x,
                        cand_rect.x + cand_rect.width,
                    ),
                ),
                Direction::Down => (
                    dy,
                    dx.abs(),
                    interval_overlap(
                        src_rect.x,
                        src_rect.x + src_rect.width,
                        cand_rect.x,
                        cand_rect.x + cand_rect.width,
                    ),
                ),
            };

            if primary <= 1e-6 {
                continue;
            }

            let in_cone = orthogonal <= primary * CONE_TAN_65_DEG;
            if !in_cone && overlap <= 0.0 {
                continue;
            }

            let overlap_bonus = overlap.max(0.0) * 0.25;
            let score = primary + 2.5 * orthogonal - overlap_bonus;

            if best.is_none_or(|(_, best_score)| score < best_score) {
                best = Some((cand_win, score));
            }
        }

        best.map(|(win, _)| win)
    }

    fn select_split_target(&self, focused: Option<W>) -> Option<SplitNodeId> {
        if let Some(win) = focused
            && let Some(&leaf_id) = self.window_to_leaf.get(&win)
        {
            return Some(leaf_id);
        }
        self.window_to_leaf.values().last().copied()
    }

    fn first_leaf_in_subtree(&self, start_id: SplitNodeId) -> Option<W> {
        let mut cursor = start_id;
        let mut steps = 0usize;
        let max_steps = self.nodes.len().saturating_add(1);

        while steps < max_steps {
            steps += 1;
            let node = self.nodes.get(cursor)?;
            match node.kind {
                SplitNodeKind::Leaf { window } => return Some(window),
                SplitNodeKind::Internal { second, .. } => {
                    cursor = second;
                }
            }
        }
        None
    }
}

#[inline]
fn min_logical_unit(scale: OutputScale) -> f64 {
    (1.0 / scale.as_f64()).max(1e-3)
}

#[inline]
fn sanitize_ratio(raw: f64) -> f64 {
    if raw.is_finite() {
        raw.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
    } else {
        0.50
    }
}

fn sanitize_working_area(rect: LogicalRect, scale: OutputScale, min_unit: f64) -> LogicalRect {
    let x = if rect.x.is_finite() { rect.x } else { 0.0 };
    let y = if rect.y.is_finite() { rect.y } else { 0.0 };
    let w = if rect.width.is_finite() && rect.width > min_unit {
        rect.width
    } else {
        min_unit
    };
    let h = if rect.height.is_finite() && rect.height > min_unit {
        rect.height
    } else {
        min_unit
    };
    LogicalRect::new(x, y, w, h).snap_edges(scale, (min_unit, min_unit))
}

fn decide_split(
    preselect: Option<Direction>,
    rect: LogicalRect,
    smart_split: bool,
) -> (SplitAxis, bool) {
    if let Some(dir) = preselect {
        return match dir {
            Direction::Left => (SplitAxis::Horizontal, true),
            Direction::Right => (SplitAxis::Horizontal, false),
            Direction::Up => (SplitAxis::Vertical, true),
            Direction::Down => (SplitAxis::Vertical, false),
        };
    }

    if smart_split {
        let axis = if rect.width >= rect.height {
            SplitAxis::Horizontal
        } else {
            SplitAxis::Vertical
        };
        (axis, false)
    } else {
        (SplitAxis::Horizontal, false)
    }
}

fn split_rect_snapped(
    rect: LogicalRect,
    axis: SplitAxis,
    ratio: f64,
    scale: OutputScale,
    gap_in: f64,
    min_unit: f64,
) -> (LogicalRect, LogicalRect) {
    let r = sanitize_ratio(ratio);
    let inner_gap = snap_to_physical_grid(gap_in.max(0.0) * 2.0, scale);

    match axis {
        SplitAxis::Horizontal => {
            let eff_gap = if rect.width > inner_gap + 2.0 * min_unit {
                inner_gap
            } else {
                0.0
            };
            let usable_w = (rect.width - eff_gap).max(0.0);
            let split_x = snap_to_physical_grid(rect.x + usable_w * r, scale);
            let first_w = (split_x - rect.x)
                .max(min_unit)
                .min(rect.width.max(min_unit));
            let first_rect = LogicalRect::new(rect.x, rect.y, first_w, rect.height.max(min_unit));

            let second_x =
                snap_to_physical_grid(rect.x + first_w + eff_gap, scale).min(rect.x + rect.width);
            let second_w = (rect.x + rect.width - second_x).max(min_unit);
            let second_rect =
                LogicalRect::new(second_x, rect.y, second_w, rect.height.max(min_unit));

            (first_rect, second_rect)
        }
        SplitAxis::Vertical => {
            let eff_gap = if rect.height > inner_gap + 2.0 * min_unit {
                inner_gap
            } else {
                0.0
            };
            let usable_h = (rect.height - eff_gap).max(0.0);
            let split_y = snap_to_physical_grid(rect.y + usable_h * r, scale);
            let first_h = (split_y - rect.y)
                .max(min_unit)
                .min(rect.height.max(min_unit));
            let first_rect = LogicalRect::new(rect.x, rect.y, rect.width.max(min_unit), first_h);

            let second_y =
                snap_to_physical_grid(rect.y + first_h + eff_gap, scale).min(rect.y + rect.height);
            let second_h = (rect.y + rect.height - second_y).max(min_unit);
            let second_rect =
                LogicalRect::new(rect.x, second_y, rect.width.max(min_unit), second_h);

            (first_rect, second_rect)
        }
    }
}

#[inline]
fn interval_overlap(a0: f64, a1: f64, b0: f64, b1: f64) -> f64 {
    (a1.min(b1) - a0.max(b0)).max(0.0)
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
