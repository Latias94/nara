use std::{cell::RefCell, iter::successors};

use fret_core::{
    EventKind, FocusMode, InputEvent, KeyStroke, NodeId, NodeKind, PointerButton, PointerId,
    UiTree, behaviors::Interaction,
};
use nara_dev_protocol::ui_inspect::{UiHitTestResult, UiInputReceipt};

use crate::{Ui, UiId};

pub(super) fn interactive(tree: &UiTree, root: NodeId, node: NodeId) -> bool {
    tree.eligibility(node).is_pointer_hittable()
        && tree.can_interact_in(root, node, Interaction::Activate)
        && (tree.focus_mode(node) != FocusMode::None
            || matches!(
                tree.kind(node),
                Some(NodeKind::Viewport {
                    interactive: true,
                    ..
                })
            )
            || [
                EventKind::Click,
                EventKind::PointerDown,
                EventKind::PointerUp,
            ]
            .iter()
            .any(|event| tree.authored_handler(node, event).is_some()))
}

/// Picks the visual foreground and actionable target in logical coordinates.
pub fn ui_hit_test(
    ui: &Ui,
    id: UiId,
    logical_point: [f32; 2],
    scale_factor: f32,
    expected_layout_revision: Option<u64>,
) -> Option<UiHitTestResult> {
    let document = ui.document(id)?;
    let tree = document.tree();
    let root = document.root();
    let layout_revision = document.layout_revision();
    let top_node = tree.inspect_hit_test(root, logical_point);
    let picked = tree.hit_test(root, logical_point);
    let top_interactive =
        successors(picked, |&node| tree.parent(node)).find(|&node| interactive(tree, root, node));
    // Reject each candidate so Fret continues in reverse paint order, applying
    // the same transforms, pointer filters, modal scopes and clips as dispatch.
    let hits = RefCell::new(Vec::new());
    let _ = tree.hit_test_with(
        root,
        logical_point,
        Some(&|node, _| {
            hits.borrow_mut().push(node);
            false
        }),
    );
    let mut hits = hits.into_inner();
    if let Some(top) = top_node {
        hits.retain(|&node| node != top);
        hits.insert(0, top);
    }
    Some(UiHitTestResult {
        ui_id: id.raw(),
        logical_point,
        physical_point: logical_point.map(|x| x * scale_factor),
        scale_factor,
        hit_nodes: hits
            .into_iter()
            .map(|node| tree.semantics_id(node))
            .collect(),
        top_node: top_node.map(|node| tree.semantics_id(node)),
        top_interactive: top_interactive.map(|node| tree.semantics_id(node)),
        stale_frame: document.geometry_unprepared()
            || expected_layout_revision.is_some_and(|rev| rev != layout_revision),
        layout_revision,
    })
}

/// Sends a primary mouse click. A rejected revision leaves pending host actions untouched.
pub fn dispatch_synthetic_click(
    ui: &mut Ui,
    id: UiId,
    logical_point: [f32; 2],
    scale_factor: f32,
    expected_layout_revision: Option<u64>,
) -> Option<UiInputReceipt> {
    let pointer = PointerId::Mouse;
    let button = PointerButton::Primary;
    dispatch(
        ui,
        id,
        Some(logical_point),
        scale_factor,
        expected_layout_revision,
        [
            InputEvent::PointerMove {
                id: pointer,
                point: logical_point,
                delta: [0.0; 2],
            },
            InputEvent::PointerDown {
                id: pointer,
                point: logical_point,
                button,
            },
            InputEvent::PointerUp {
                id: pointer,
                point: logical_point,
                button,
            },
        ],
    )
}

/// Sends a non-repeating key press and release to the primary seat.
pub fn dispatch_synthetic_key(
    ui: &mut Ui,
    id: UiId,
    stroke: KeyStroke,
    scale_factor: f32,
    expected_layout_revision: Option<u64>,
) -> Option<UiInputReceipt> {
    dispatch(
        ui,
        id,
        None,
        scale_factor,
        expected_layout_revision,
        [
            InputEvent::KeyDown {
                stroke: stroke.clone(),
                repeat: false,
            },
            InputEvent::KeyUp { stroke },
        ],
    )
}

fn dispatch(
    ui: &mut Ui,
    id: UiId,
    point: Option<[f32; 2]>,
    scale_factor: f32,
    expected: Option<u64>,
    events: impl IntoIterator<Item = InputEvent>,
) -> Option<UiInputReceipt> {
    let mut document = ui.document_mut(id)?;
    let mut receipt = UiInputReceipt {
        ui_id: id.raw(),
        kind: if point.is_some() { "click" } else { "key" }.into(),
        logical_point: point,
        physical_point: point.map(|p| p.map(|x| x * scale_factor)),
        scale_factor,
        consumed: false,
        target_node: None,
        emitted_actions: Vec::new(),
        stale_rejected: expected.is_some_and(|rev| rev != document.layout_revision()),
    };
    if receipt.stale_rejected {
        return Some(receipt);
    }
    for event in events {
        let response = document.dispatch(event);
        receipt.consumed |= response.consumed;
        if let Some(node) = document.tree().input_activation().or(response.target) {
            receipt.target_node = Some(document.tree().semantics_id(node));
        }
    }
    receipt.emitted_actions = document
        .drain_actions()
        .iter()
        .filter_map(|action| crate::fret_plugin::action_name(&document, action))
        .collect();
    Some(receipt)
}
