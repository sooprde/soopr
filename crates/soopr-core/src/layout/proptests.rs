use indexmap::IndexSet;
use proptest::prelude::*;
use slotmap::SlotMap;

use crate::{
    geometry::{LogicalRect, OutputScale, ResizeEdge},
    id::{OutputId, WindowId},
    layout::{
        Direction, ElementInfo, Layout, LayoutElement, LayoutOp, LayoutParams, PositionedWindow,
        TargetMode, WindowPlacement, WorkspaceTarget,
        dwindle::{MAX_SPLIT_RATIO, MIN_SPLIT_RATIO, SplitNodeKind},
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TestWindow(u64);

impl LayoutElement for TestWindow {
    fn id_raw(&self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone)]
enum FuzzStep {
    AddOutput {
        slot: usize,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        scale: f64,
    },
    RemoveOutput {
        slot: usize,
    },
    UpdateParams {
        gaps_in: f64,
        gaps_out: f64,
        border_width: f64,
    },
    InsertTiled {
        win_id: u64,
    },
    InsertFloating {
        win_id: u64,
        center: bool,
    },
    InsertFullscreen {
        win_id: u64,
        was_floating: bool,
    },
    RemoveWindow {
        win_id: u64,
    },
    SetMode {
        win_id: u64,
        mode: TargetMode,
    },
    MoveFloating {
        win_id: u64,
        x: f64,
        y: f64,
        snap: bool,
    },
    ResizeFloating {
        win_id: u64,
        edge: ResizeEdge,
        dx: f64,
        dy: f64,
    },
    FocusWindow {
        win_id: u64,
    },
    FocusDirection(Direction),
    SwapDirection(Direction),
    ResizeActive {
        dx: f64,
        dy: f64,
    },
    SwitchWorkspace {
        index: u8,
    },
    MoveWindowToWorkspace {
        win_id: u64,
        target: WorkspaceTarget,
        follow: bool,
    },
    ToggleSpecial {
        slot: u8,
    },
}

fn arb_direction() -> impl Strategy<Value = Direction> {
    prop_oneof![
        Just(Direction::Left),
        Just(Direction::Right),
        Just(Direction::Up),
        Just(Direction::Down),
    ]
}

fn arb_target_mode() -> impl Strategy<Value = TargetMode> {
    prop_oneof![
        Just(TargetMode::Tiled),
        Just(TargetMode::Floating),
        Just(TargetMode::Fullscreen),
        Just(TargetMode::ToggleFloating),
        Just(TargetMode::ToggleFullscreen),
    ]
}

fn arb_resize_edge() -> impl Strategy<Value = ResizeEdge> {
    prop_oneof![
        Just(ResizeEdge::Top),
        Just(ResizeEdge::Bottom),
        Just(ResizeEdge::Left),
        Just(ResizeEdge::Right),
        Just(ResizeEdge::TopLeft),
        Just(ResizeEdge::TopRight),
        Just(ResizeEdge::BottomLeft),
        Just(ResizeEdge::BottomRight),
    ]
}

fn arb_workspace_target() -> impl Strategy<Value = WorkspaceTarget> {
    prop_oneof![
        4 => (1u8..=10).prop_map(WorkspaceTarget::Number),
        1 => (0u8..2).prop_map(|s| {
            if s == 0 {
                WorkspaceTarget::Special(String::from("scratch"))
            } else {
                WorkspaceTarget::Special(String::from("music"))
            }
        }),
    ]
}

fn arb_scale() -> impl Strategy<Value = f64> {
    (0u8..8).prop_map(|idx| match idx {
        0 => 1.0,
        1 => 1.25,
        2 => 1.5,
        3 => 1.75,
        4 => 2.0,
        5 => 0.75,
        6 => 2.25,
        _ => 1.333_333_333_333_333_3,
    })
}

fn arb_step() -> impl Strategy<Value = FuzzStep> {
    prop_oneof![
        2 => (
            0usize..4,
            -3840i16..=3840,
            -2160i16..=2160,
            96u16..=3840,
            96u16..=2160,
            arb_scale(),
        )
            .prop_map(|(slot, x, y, width, height, scale)| FuzzStep::AddOutput {
                slot,
                x: f64::from(x) + 0.25,
                y: f64::from(y) + 0.5,
                width: f64::from(width),
                height: f64::from(height),
                scale,
            }),
        2 => (0usize..4).prop_map(|slot| FuzzStep::RemoveOutput { slot }),
        1 => (0u8..=20, 0u8..=30, 0u8..=6).prop_map(|(gi, go, bw)| FuzzStep::UpdateParams {
            gaps_in: f64::from(gi),
            gaps_out: f64::from(go),
            border_width: f64::from(bw),
        }),
        5 => (0u64..24).prop_map(|win_id| FuzzStep::InsertTiled { win_id }),
        3 => (0u64..24, any::<bool>())
            .prop_map(|(win_id, center)| FuzzStep::InsertFloating { win_id, center }),
        2 => (0u64..24, any::<bool>()).prop_map(|(win_id, was_floating)| {
            FuzzStep::InsertFullscreen {
                win_id,
                was_floating,
            }
        }),
        4 => (0u64..24).prop_map(|win_id| FuzzStep::RemoveWindow { win_id }),
        6 => (0u64..24, arb_target_mode())
            .prop_map(|(win_id, mode)| FuzzStep::SetMode { win_id, mode }),
        3 => (0u64..24, -400i16..=2400, -400i16..=1600, any::<bool>()).prop_map(
            |(win_id, x, y, snap)| FuzzStep::MoveFloating {
                win_id,
                x: f64::from(x),
                y: f64::from(y),
                snap,
            },
        ),
        3 => (0u64..24, arb_resize_edge(), -300i16..=300, -300i16..=300).prop_map(
            |(win_id, edge, dx, dy)| FuzzStep::ResizeFloating {
                win_id,
                edge,
                dx: f64::from(dx),
                dy: f64::from(dy),
            },
        ),
        2 => (0u64..24).prop_map(|win_id| FuzzStep::FocusWindow { win_id }),
        3 => arb_direction().prop_map(FuzzStep::FocusDirection),
        2 => arb_direction().prop_map(FuzzStep::SwapDirection),
        3 => (-300i16..=300, -300i16..=300).prop_map(|(dx, dy)| FuzzStep::ResizeActive {
            dx: f64::from(dx),
            dy: f64::from(dy),
        }),
        3 => (1u8..=10).prop_map(|index| FuzzStep::SwitchWorkspace { index }),
        3 => (0u64..24, arb_workspace_target(), any::<bool>()).prop_map(
            |(win_id, target, follow)| FuzzStep::MoveWindowToWorkspace {
                win_id,
                target,
                follow,
            },
        ),
        2 => (0u8..2).prop_map(|slot| FuzzStep::ToggleSpecial { slot }),
    ]
}

struct InvariantScratch {
    global_seen: IndexSet<TestWindow>,
    ws_seen: IndexSet<TestWindow>,
    rendered_seen: IndexSet<TestWindow>,
    visible: Vec<PositionedWindow<TestWindow>>,
}

impl InvariantScratch {
    fn new() -> Self {
        Self {
            global_seen: IndexSet::with_capacity(32),
            ws_seen: IndexSet::with_capacity(32),
            rendered_seen: IndexSet::with_capacity(32),
            visible: Vec::with_capacity(32),
        }
    }
}

/// Strictly verifies all Architectural & Milestone 2 invariants after every single mutation:
/// 1. **Anti-Double-Mapping (Invariant #2):** Every `WindowId` lives in at most ONE workspace and
///    in **at most ONE** container (`tree` XOR `floating` XOR `fullscreen`) — never two at once.
/// 2. Exact conservation of expected windows (zero lost or phantom windows).
/// 3. Valid `DwindleTree` node counts (`2 * n_tiled - 1`) and clamped split ratios `[0.10, 0.90]`.
/// 4. Non-empty workspaces always maintain a valid `focused_window` belonging to `ws.elements`.
/// 5. Every visible `render_rect` has finite coordinates, strictly positive `(width, height)`, and
///    positive `configure_size`, with zero duplicate windows rendered across outputs.
fn verify_invariants(
    layout: &Layout<TestWindow>,
    expected_windows: &IndexSet<TestWindow>,
    scratch: &mut InvariantScratch,
) -> Result<(), TestCaseError> {
    scratch.global_seen.clear();

    for (_, ws) in &layout.workspaces {
        scratch.ws_seen.clear();

        // 1. Check `fullscreen` slot.
        let mut fs_count = 0usize;
        if let Some(fs) = ws.fullscreen {
            fs_count = 1;
            prop_assert!(
                scratch.ws_seen.insert(fs.window),
                "Double-mapping inside workspace (fullscreen): {:?}",
                fs.window
            );
            prop_assert!(
                scratch.global_seen.insert(fs.window),
                "Window duplicated across multiple workspaces: {:?}",
                fs.window
            );
            prop_assert!(
                !ws.tree.contains(&fs.window),
                "Anti-double-mapping violation: window {:?} in BOTH fullscreen and DwindleTree!",
                fs.window
            );
            prop_assert!(
                !ws.floating.contains(&fs.window),
                "Anti-double-mapping violation: window {:?} in BOTH fullscreen and FloatingStack!",
                fs.window
            );
        }

        // 2. Check `floating` Z-stack.
        for win in ws.floating.windows() {
            prop_assert!(
                scratch.ws_seen.insert(win),
                "Anti-double-mapping violation: window {:?} duplicated in FloatingStack or Fullscreen!",
                win
            );
            prop_assert!(
                scratch.global_seen.insert(win),
                "Window duplicated across multiple workspaces: {:?}",
                win
            );
            prop_assert!(
                !ws.tree.contains(&win),
                "Anti-double-mapping violation: window {:?} in BOTH FloatingStack and DwindleTree!",
                win
            );
        }

        // 3. Check `tree` (Dwindle BSP).
        for win in ws.tree.windows() {
            prop_assert!(
                scratch.ws_seen.insert(win),
                "Anti-double-mapping violation: window {:?} in DwindleTree AND another container!",
                win
            );
            prop_assert!(
                scratch.global_seen.insert(win),
                "Window duplicated across multiple workspaces: {:?}",
                win
            );
        }

        // 4. Verify `ws.elements` matches `tree + floating + fullscreen` 1-to-1.
        let total_in_containers = ws.tree.len() + ws.floating.len() + fs_count;
        prop_assert_eq!(
            ws.elements.len(),
            total_in_containers,
            "Workspace elements map out of sync with mode containers"
        );
        for &elem_win in ws.elements.keys() {
            prop_assert!(
                scratch.ws_seen.contains(&elem_win),
                "Window {:?} in ws.elements missing from mode containers",
                elem_win
            );
            prop_assert!(
                expected_windows.contains(&elem_win),
                "Unexpected phantom WindowId in Layout: {:?}",
                elem_win
            );
        }

        // 5. Verify internal DwindleTree topology & ratio bounds.
        let n_tiled = ws.tree.len();
        let expected_nodes = if n_tiled == 0 { 0 } else { 2 * n_tiled - 1 };
        prop_assert_eq!(
            ws.tree.nodes.len(),
            expected_nodes,
            "Orphaned or missing SplitNodes detected in DwindleTree"
        );

        prop_assert_eq!(ws.focused_window.is_some(), !ws.elements.is_empty());
        if let Some(fw) = ws.focused_window {
            prop_assert!(ws.elements.contains_key(&fw));
        }

        for (_, node) in &ws.tree.nodes {
            if let SplitNodeKind::Internal { ratio, .. } = node.kind {
                prop_assert!(
                    ratio.is_finite() && (MIN_SPLIT_RATIO..=MAX_SPLIT_RATIO).contains(&ratio),
                    "Split ratio out of bounds: {}",
                    ratio
                );
            }
        }
    }

    prop_assert_eq!(
        scratch.global_seen.len(),
        expected_windows.len(),
        "Window count mismatch between Layout and reference set"
    );

    // 6. Verify active monitor <-> detached_workspaces disjointness for regular workspaces.
    for mon in layout.monitors.values() {
        prop_assert!(
            !layout.detached_workspaces.contains(&mon.active_workspace),
            "Active monitor workspace must not simultaneously sit in detached_workspaces"
        );
    }

    // 7. Verify all visible windows on active outputs have strictly positive finite dimensions.
    scratch.rendered_seen.clear();
    for &out_id in layout.monitors.keys() {
        layout.visible_windows_for_output_into(out_id, &mut scratch.visible);
        for item in &scratch.visible {
            prop_assert!(
                scratch.rendered_seen.insert(item.window),
                "Window rendered twice across outputs: {:?}",
                item.window
            );
            prop_assert!(expected_windows.contains(&item.window));
            prop_assert!(
                item.render_rect.x.is_finite() && item.render_rect.y.is_finite(),
                "Non-finite render_rect origin: {:?}",
                item.render_rect
            );
            prop_assert!(
                item.render_rect.width.is_finite() && item.render_rect.width > 0.0,
                "Invalid render_rect width <= 0: {:?}",
                item.render_rect
            );
            prop_assert!(
                item.render_rect.height.is_finite() && item.render_rect.height > 0.0,
                "Invalid render_rect height <= 0: {:?}",
                item.render_rect
            );
            prop_assert!(item.configure_size.0 > 0 && item.configure_size.1 > 0);
        }
    }

    Ok(())
}

proptest! {
    #[test]
    fn layout_preserves_all_m2_invariants_and_anti_double_mapping(
        steps in prop::collection::vec(arb_step(), 1..180)
    ) {
        let mut out_arena: SlotMap<OutputId, ()> = SlotMap::with_key();
        let output_pool = [
            out_arena.insert(()),
            out_arena.insert(()),
            out_arena.insert(()),
            out_arena.insert(()),
        ];

        let mut layout: Layout<TestWindow> = Layout::new(LayoutParams {
            workspace_auto_back_and_forth: true,
            ..LayoutParams::default()
        });
        let mut expected_windows: IndexSet<TestWindow> = IndexSet::new();
        let mut scratch = InvariantScratch::new();

        if let Some(&first_out) = output_pool.first() {
            layout.apply(LayoutOp::AddOutput {
                id: first_out,
                logical_rect: LogicalRect::new(0.0, 0.0, 1920.0, 1080.0),
                scale: OutputScale::new(1.5),
            });
        }

        for step in steps {
            match step {
                FuzzStep::AddOutput {
                    slot,
                    x,
                    y,
                    width,
                    height,
                    scale,
                } => {
                    if let Some(&id) = output_pool.get(slot) {
                        layout.apply(LayoutOp::AddOutput {
                            id,
                            logical_rect: LogicalRect::new(x, y, width, height),
                            scale: OutputScale::new(scale),
                        });
                    }
                }
                FuzzStep::RemoveOutput { slot } => {
                    if let Some(&id) = output_pool.get(slot) {
                        layout.apply(LayoutOp::RemoveOutput { id });
                    }
                }
                FuzzStep::UpdateParams {
                    gaps_in,
                    gaps_out,
                    border_width,
                } => {
                    layout.apply(LayoutOp::UpdateParams {
                        params: LayoutParams {
                            gaps_in,
                            gaps_out,
                            border_width,
                            ..layout.params
                        },
                    });
                }
                FuzzStep::InsertTiled { win_id } => {
                    let win = TestWindow(win_id);
                    expected_windows.insert(win);
                    layout.apply(LayoutOp::InsertTiled {
                        window: win,
                        info: ElementInfo::default(),
                        target_ws: None,
                    });
                }
                FuzzStep::InsertFloating { win_id, center } => {
                    let win = TestWindow(win_id);
                    expected_windows.insert(win);
                    layout.apply(LayoutOp::InsertFloating {
                        window: win,
                        info: ElementInfo::default(),
                        rect: None,
                        center,
                        target_ws: None,
                    });
                }
                FuzzStep::InsertFullscreen {
                    win_id,
                    was_floating,
                } => {
                    let win = TestWindow(win_id);
                    expected_windows.insert(win);
                    layout.apply(LayoutOp::InsertFullscreen {
                        window: win,
                        info: ElementInfo::default(),
                        was_floating,
                        target_ws: None,
                    });
                }
                FuzzStep::RemoveWindow { win_id } => {
                    let win = TestWindow(win_id);
                    expected_windows.swap_remove(&win);
                    layout.apply(LayoutOp::RemoveWindow { window: win });
                }
                FuzzStep::SetMode { win_id, mode } => {
                    layout.apply(LayoutOp::SetMode {
                        window: TestWindow(win_id),
                        mode,
                    });
                }
                FuzzStep::MoveFloating { win_id, x, y, snap } => {
                    layout.apply(LayoutOp::MoveFloating {
                        window: TestWindow(win_id),
                        new_pos: (x, y),
                        snap_to_edges: snap,
                    });
                }
                FuzzStep::ResizeFloating {
                    win_id,
                    edge,
                    dx,
                    dy,
                } => {
                    let win = TestWindow(win_id);
                    let init_rect = layout
                        .window_workspace(&win)
                        .and_then(|ws_id| layout.workspaces.get(ws_id))
                        .and_then(|ws| ws.floating.rect_of(&win))
                        .unwrap_or_else(|| LogicalRect::new(100.0, 100.0, 400.0, 300.0));
                    layout.apply(LayoutOp::ResizeFloating {
                        window: win,
                        initial_rect: init_rect,
                        edges: edge,
                        dx,
                        dy,
                    });
                }
                FuzzStep::FocusWindow { win_id } => {
                    layout.apply(LayoutOp::FocusWindow {
                        window: TestWindow(win_id),
                    });
                }
                FuzzStep::FocusDirection(dir) => {
                    layout.apply(LayoutOp::FocusDirection(dir));
                }
                FuzzStep::SwapDirection(dir) => {
                    layout.apply(LayoutOp::SwapDirection(dir));
                }
                FuzzStep::ResizeActive { dx, dy } => {
                    layout.apply(LayoutOp::ResizeActive { dx, dy });
                }
                FuzzStep::SwitchWorkspace { index } => {
                    layout.apply(LayoutOp::SwitchWorkspace {
                        output: None,
                        index,
                    });
                }
                FuzzStep::MoveWindowToWorkspace {
                    win_id,
                    target,
                    follow,
                } => {
                    layout.apply(LayoutOp::MoveWindowToWorkspace {
                        window: TestWindow(win_id),
                        target,
                        follow,
                    });
                }
                FuzzStep::ToggleSpecial { slot } => {
                    let name = if slot == 0 {
                        String::from("scratch")
                    } else {
                        String::from("music")
                    };
                    layout.apply(LayoutOp::ToggleSpecialWorkspace { name });
                }
            }

            verify_invariants(&layout, &expected_windows, &mut scratch)?;
        }
    }
}

#[test]
fn mode_transitions_and_mixed_dpi_workspace_migration_have_zero_drift() {
    let mut out_arena: SlotMap<OutputId, ()> = SlotMap::with_key();
    let mut win_arena: SlotMap<WindowId, ()> = SlotMap::with_key();

    let out_100 = out_arena.insert(());
    let out_150 = out_arena.insert(());
    let w1 = win_arena.insert(());
    let w2 = win_arena.insert(());

    let mut layout: Layout<WindowId> = Layout::default();
    layout.apply(LayoutOp::AddOutput {
        id: out_100,
        logical_rect: LogicalRect::new(0.0, 0.0, 1920.0, 1080.0),
        scale: OutputScale::new(1.0),
    });
    layout.apply(LayoutOp::AddOutput {
        id: out_150,
        logical_rect: LogicalRect::new(1920.0, 0.0, 1920.0, 1080.0),
        scale: OutputScale::new(1.5),
    });

    layout.apply(LayoutOp::InsertTiled {
        window: w1,
        info: ElementInfo::default(),
        target_ws: None,
    });
    layout.apply(LayoutOp::InsertTiled {
        window: w2,
        info: ElementInfo::default(),
        target_ws: None,
    });

    let initial_rects: Vec<LogicalRect> = layout
        .tiles_for_output(out_100)
        .into_iter()
        .map(|t| t.render_rect)
        .collect();

    // Tiled -> Floating -> Fullscreen -> ToggleFullscreen (back to Floating) -> Tiled
    layout.apply(LayoutOp::SetMode {
        window: w1,
        mode: TargetMode::ToggleFloating,
    });
    assert_eq!(
        layout.window_placement(&w1),
        Some(WindowPlacement::Floating)
    );

    layout.apply(LayoutOp::SetMode {
        window: w1,
        mode: TargetMode::ToggleFullscreen,
    });
    assert_eq!(
        layout.window_placement(&w1),
        Some(WindowPlacement::Fullscreen { was_floating: true })
    );

    layout.apply(LayoutOp::SetMode {
        window: w1,
        mode: TargetMode::ToggleFullscreen,
    });
    assert_eq!(
        layout.window_placement(&w1),
        Some(WindowPlacement::Floating)
    );

    layout.apply(LayoutOp::SetMode {
        window: w1,
        mode: TargetMode::ToggleFloating,
    });
    assert_eq!(layout.window_placement(&w1), Some(WindowPlacement::Tiled));

    // Swap workspace 1 onto 1.5x monitor and back onto 1.0x monitor -> zero rounding drift!
    layout.apply(LayoutOp::SwitchWorkspace {
        output: Some(out_150),
        index: 1,
    });
    layout.apply(LayoutOp::SwitchWorkspace {
        output: Some(out_100),
        index: 1,
    });

    let restored_rects: Vec<LogicalRect> = layout
        .tiles_for_output(out_100)
        .into_iter()
        .map(|t| t.render_rect)
        .collect();
    assert_eq!(initial_rects.len(), restored_rects.len());
    for (a, b) in initial_rects.iter().zip(&restored_rects) {
        assert!((a.width - b.width).abs() < 1e-9);
        assert!((a.height - b.height).abs() < 1e-9);
    }
}

#[test]
fn layer_shell_exclusive_zone_shrinks_working_area_while_fullscreen_spans_output() {
    let mut out_arena: SlotMap<OutputId, ()> = SlotMap::with_key();
    let mut win_arena: SlotMap<WindowId, ()> = SlotMap::with_key();
    let out_id = out_arena.insert(());
    let win = win_arena.insert(());

    let mut layout: Layout<WindowId> = Layout::default();
    layout.apply(LayoutOp::AddOutput {
        id: out_id,
        logical_rect: LogicalRect::new(0.0, 0.0, 1920.0, 1080.0),
        scale: OutputScale::new(1.5),
    });
    layout.apply(LayoutOp::InsertTiled {
        window: win,
        info: ElementInfo::default(),
        target_ws: None,
    });

    // Simulate top bar (Waybar) reserving a 32px exclusive zone.
    layout.apply(LayoutOp::UpdateOutputExclusiveZone {
        id: out_id,
        non_exclusive_rect: Some(LogicalRect::new(0.0, 32.0, 1920.0, 1048.0)),
    });

    let tiled = layout.visible_windows_for_output(out_id);
    assert_eq!(tiled.len(), 1);
    if let Some(first) = tiled.first() {
        assert!(first.render_rect.y >= 32.0);
        assert!(first.render_rect.height < 1048.0);
    }

    // Entering Fullscreen bypasses the bar's exclusive zone and spans the full 1920x1080 output!
    layout.apply(LayoutOp::SetMode {
        window: win,
        mode: TargetMode::Fullscreen,
    });
    let fs = layout.visible_windows_for_output(out_id);
    assert_eq!(fs.len(), 1);
    if let Some(first) = fs.first() {
        assert!((first.render_rect.x - 0.0).abs() < 1e-9);
        assert!((first.render_rect.y - 0.0).abs() < 1e-9);
        assert!((first.render_rect.width - 1920.0).abs() < 1e-9);
        assert!((first.render_rect.height - 1080.0).abs() < 1e-9);
    }
}
