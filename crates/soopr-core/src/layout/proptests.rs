use indexmap::IndexSet;
use proptest::prelude::*;
use slotmap::SlotMap;

use crate::{
    geometry::{LogicalRect, OutputScale},
    id::{OutputId, WindowId},
    layout::{
        Direction, ElementInfo, Layout, LayoutElement, LayoutOp, LayoutParams,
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
    InsertTiled {
        win_id: u64,
    },
    RemoveWindow {
        win_id: u64,
    },
    FocusDirection(Direction),
    SwapDirection(Direction),
    ResizeActive {
        dx: f64,
        dy: f64,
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
        3 => (
            0usize..4,
            -3840i16..=3840,
            -2160i16..=2160,
            64u16..=3840,
            64u16..=2160,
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
        6 => (0u64..24).prop_map(|win_id| FuzzStep::InsertTiled { win_id }),
        4 => (0u64..24).prop_map(|win_id| FuzzStep::RemoveWindow { win_id }),
        4 => arb_direction().prop_map(FuzzStep::FocusDirection),
        3 => arb_direction().prop_map(FuzzStep::SwapDirection),
        4 => (-300i16..=300, -300i16..=300)
            .prop_map(|(dx, dy)| FuzzStep::ResizeActive {
                dx: f64::from(dx),
                dy: f64::from(dy),
            }),
    ]
}

struct InvariantScratch {
    seen: IndexSet<TestWindow>,
    rendered_seen: IndexSet<TestWindow>,
    tiles: Vec<crate::layout::PositionedTile<TestWindow>>,
}

impl InvariantScratch {
    fn new() -> Self {
        Self {
            seen: IndexSet::with_capacity(32),
            rendered_seen: IndexSet::with_capacity(32),
            tiles: Vec::with_capacity(32),
        }
    }
}

fn verify_invariants(
    layout: &Layout<TestWindow>,
    expected_windows: &IndexSet<TestWindow>,
    scratch: &mut InvariantScratch,
) -> Result<(), TestCaseError> {
    scratch.seen.clear();
    for (_, ws) in &layout.workspaces {
        for win in ws.tree.windows() {
            prop_assert!(
                scratch.seen.insert(win),
                "Duplicate WindowId detected in Layout: {:?}",
                win
            );
            prop_assert!(
                expected_windows.contains(&win),
                "Unexpected phantom WindowId in Layout: {:?}",
                win
            );
        }
    }
    prop_assert_eq!(
        scratch.seen.len(),
        expected_windows.len(),
        "Window count mismatch between Layout and model"
    );

    // Verify internal DwindleTree structural & ratio invariants on every workspace.
    for (_, ws) in &layout.workspaces {
        let n = ws.elements.len();
        prop_assert_eq!(ws.tree.len(), n);
        let expected_nodes = if n == 0 { 0 } else { 2 * n - 1 };
        prop_assert_eq!(
            ws.tree.nodes.len(),
            expected_nodes,
            "Orphaned or missing SplitNodes detected in DwindleTree"
        );
        prop_assert_eq!(ws.focused_window.is_some(), n > 0);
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

    // Verify all rendered rectangles on active outputs have strictly positive finite dimensions.
    scratch.rendered_seen.clear();
    for &out_id in layout.monitors.keys() {
        layout.tiles_for_output_into(out_id, &mut scratch.tiles);
        for tile in &scratch.tiles {
            prop_assert!(
                scratch.rendered_seen.insert(tile.window),
                "Window rendered twice across outputs: {:?}",
                tile.window
            );
            prop_assert!(expected_windows.contains(&tile.window));
            prop_assert!(
                tile.render_rect.x.is_finite() && tile.render_rect.y.is_finite(),
                "Non-finite render_rect origin: {:?}",
                tile.render_rect
            );
            prop_assert!(
                tile.render_rect.width.is_finite() && tile.render_rect.width > 0.0,
                "Invalid render_rect width <= 0: {:?}",
                tile.render_rect
            );
            prop_assert!(
                tile.render_rect.height.is_finite() && tile.render_rect.height > 0.0,
                "Invalid render_rect height <= 0: {:?}",
                tile.render_rect
            );
            prop_assert!(tile.configure_size.0 > 0 && tile.configure_size.1 > 0);
        }
    }

    Ok(())
}

proptest! {
    #[test]
    fn dwindle_layout_preserves_invariants_across_random_ops(
        steps in prop::collection::vec(arb_step(), 1..200)
    ) {
        let mut out_arena: SlotMap<OutputId, ()> = SlotMap::with_key();
        let output_pool = [
            out_arena.insert(()),
            out_arena.insert(()),
            out_arena.insert(()),
            out_arena.insert(()),
        ];

        let mut layout: Layout<TestWindow> = Layout::new(LayoutParams::default());
        let mut expected_windows: IndexSet<TestWindow> = IndexSet::new();
        let mut scratch = InvariantScratch::new();

        // Start with one primary output so initial sequences exercise active monitors,
        // while RemoveOutput steps freely drop active outputs down to 0 outputs.
        if let Some(&first_out) = output_pool.first() {
            layout.apply(LayoutOp::AddOutput {
                id: first_out,
                logical_rect: LogicalRect::new(0.0, 0.0, 1920.0, 1080.0),
                scale: OutputScale::new(1.0),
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
                FuzzStep::InsertTiled { win_id } => {
                    let win = TestWindow(win_id);
                    expected_windows.insert(win);
                    layout.apply(LayoutOp::InsertTiled {
                        window: win,
                        info: ElementInfo::default(),
                        target_ws: None,
                    });
                }
                FuzzStep::RemoveWindow { win_id } => {
                    let win = TestWindow(win_id);
                    expected_windows.swap_remove(&win);
                    layout.apply(LayoutOp::RemoveWindow { window: win });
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
            }

            verify_invariants(&layout, &expected_windows, &mut scratch)?;
        }
    }
}

#[test]
fn four_windows_spiral_split_and_clean_reclaim_with_arena_window_id() {
    let mut out_arena: SlotMap<OutputId, ()> = SlotMap::with_key();
    let mut win_arena: SlotMap<WindowId, ()> = SlotMap::with_key();

    let out_id = out_arena.insert(());
    let w1 = win_arena.insert(());
    let w2 = win_arena.insert(());
    let w3 = win_arena.insert(());
    let w4 = win_arena.insert(());

    let mut layout: Layout<WindowId> = Layout::default();
    layout.apply(LayoutOp::AddOutput {
        id: out_id,
        logical_rect: LogicalRect::new(0.0, 0.0, 1920.0, 1080.0),
        scale: OutputScale::new(1.5),
    });

    for w in [w1, w2, w3, w4] {
        assert!(w.id_raw() > 0);
        let predicted = layout.predict_insert_configure_size(None);
        layout.apply(LayoutOp::InsertTiled {
            window: w,
            info: ElementInfo::default(),
            target_ws: None,
        });
        let tiles = layout.tiles_for_output(out_id);
        let inserted = tiles.iter().find(|t| t.window == w);
        assert_eq!(inserted.map(|t| t.configure_size), Some(predicted));
    }

    assert_eq!(layout.tiles_for_output(out_id).len(), 4);

    // Navigate and swap without losing or duplicating windows.
    layout.apply(LayoutOp::FocusDirection(Direction::Left));
    layout.apply(LayoutOp::SwapDirection(Direction::Right));

    // Close 3 windows in arbitrary order; remaining window must reclaim full working area.
    for w in [w2, w4, w1] {
        layout.apply(LayoutOp::RemoveWindow { window: w });
    }

    let remaining = layout.tiles_for_output(out_id);
    assert_eq!(remaining.len(), 1);
    if let Some(sole) = remaining.first() {
        assert_eq!(sole.window, w3);
        assert!(sole.is_focused);
        assert!(sole.render_rect.width > 1800.0);
        assert!(sole.render_rect.height > 1000.0);
    }
}
