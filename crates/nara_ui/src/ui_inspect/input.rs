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

fn input_geometry(
    ui: &Ui,
    id: UiId,
    point: Option<[f32; 2]>,
    requested: f32,
    expected: Option<u64>,
) -> Option<(f32, bool)> {
    let surfaces = ui.surfaces.borrow();
    let surface = surfaces.get(&id)?;
    let scale = surface.document.scale_factor();
    if point.is_some_and(|p| {
        p.into_iter()
            .any(|x| !x.is_finite() || !(x * scale).is_finite())
    }) {
        return None;
    }
    let stale = surface.inspection_geometry().1
        || !requested.is_finite()
        || requested <= 0.
        || requested != scale
        || expected.is_some_and(|v| v != surface.document.layout_revision());
    Some((scale, stale))
}

/// Picks the visual foreground and actionable target in logical coordinates.
pub fn ui_hit_test(
    ui: &Ui,
    id: UiId,
    logical_point: [f32; 2],
    scale_factor: f32,
    expected_layout_revision: Option<u64>,
) -> Option<UiHitTestResult> {
    let (scale_factor, stale_frame) = input_geometry(
        ui,
        id,
        Some(logical_point),
        scale_factor,
        expected_layout_revision,
    )?;
    let document = ui.document(id)?;
    let tree = document.tree();
    let root = document.root();
    let layout_revision = document.layout_revision();
    if stale_frame {
        return Some(UiHitTestResult {
            ui_id: id.raw(),
            logical_point,
            physical_point: logical_point.map(|x| x * scale_factor),
            scale_factor,
            hit_nodes: Vec::new(),
            top_node: None,
            top_interactive: None,
            stale_frame,
            layout_revision,
        });
    }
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
        stale_frame,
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
    let (scale_factor, stale_rejected) = input_geometry(ui, id, point, scale_factor, expected)?;
    let mut receipt = UiInputReceipt {
        ui_id: id.raw(),
        kind: if point.is_some() { "click" } else { "key" }.into(),
        logical_point: point,
        physical_point: point.map(|p| p.map(|x| x * scale_factor)),
        scale_factor,
        consumed: false,
        target_node: None,
        emitted_actions: Vec::new(),
        stale_rejected,
        error: None,
    };
    if receipt.stale_rejected {
        return Some(receipt);
    }
    let mut document = ui.document_mut(id)?;
    let start = match document.dispatch_synthetic_events(|document| {
        for event in events {
            let response = document.dispatch(event);
            receipt.consumed |= response.consumed;
            if let Some(node) = document.tree().input_activation().or(response.target) {
                receipt.target_node = Some(document.tree().semantics_id(node));
            }
        }
    }) {
        Ok(start) => start,
        Err(error) => {
            receipt.error = Some(error.to_string());
            return Some(receipt);
        }
    };
    for action in document.tree().pending_actions().iter().skip(start) {
        use fret_core::UiAction;
        let name = crate::fret_plugin::action_name(&document, action);
        receipt.emitted_actions.push(match (action, name) {
            (UiAction::Trigger { payload: None, .. }, Some(name)) => name,
            (
                UiAction::Trigger {
                    payload: Some(value),
                    ..
                },
                Some(name),
            ) => format!("{name}({value:?})"),
            (
                UiAction::SetPath {
                    mode,
                    source,
                    source_kind,
                    ..
                },
                Some(path),
            ) => format!(
                "{path} = {mode:?} from {source_kind:?} node {}",
                document.tree().semantics_id(*source)
            ),
            _ => format!("{action:?}"),
        });
    }
    Some(receipt)
}
