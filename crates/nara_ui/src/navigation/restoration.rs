use super::FocusKey;
use crate::UiDocument;
use fret_core::{NodeId, SeatId};

#[derive(Default)]
pub(super) struct Bookmark {
    pub(super) node_id: Option<u64>,
    key: Option<FocusKey>,
    neighbors: Vec<String>,
}
impl Bookmark {
    pub(super) fn save(doc: &UiDocument, seat: SeatId, scope: &str) -> Self {
        let tree = doc.tree();
        let Some(node) = tree.focused_for_seat(seat) else {
            return Self::default();
        };
        let key = tree.key(node).map(|item| FocusKey {
            scope: scope.into(),
            item: item.into(),
        });
        let order = tree.sequential_focus_order(doc.root(), seat);
        let neighbors = order
            .iter()
            .position(|n| *n == node)
            .map(|at| {
                order[at + 1..]
                    .iter()
                    .chain(order[..at].iter().rev())
                    .filter_map(|&n| tree.key(n).map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            key,
            neighbors,
            node_id: Some(tree.semantics_id(node)),
        }
    }
    pub(super) fn restore(
        &self,
        doc: &mut UiDocument,
        seat: SeatId,
        explicit: Option<&FocusKey>,
        default: &FocusKey,
    ) {
        let root = doc.root();
        let tree = doc.focus_tree();
        let order = tree.sequential_focus_order(root, seat);
        let by_key = |key: &str| {
            tree.find_unique_by_key(root, key)
                .filter(|id| order.contains(id))
        };
        let node = explicit
            .filter(|k| k.scope == default.scope)
            .and_then(|k| by_key(&k.item))
            .or_else(|| self.key.as_ref().and_then(|k| by_key(&k.item)))
            .or_else(|| self.neighbors.iter().find_map(|k| by_key(k)))
            .or_else(|| by_key(&default.item))
            .or_else(|| order.first().copied());
        if !node.is_some_and(|id| tree.set_focus_for_seat(root, seat, id)) {
            tree.clear_focus_for_seat(seat);
        }
    }
}
pub(super) fn initial(doc: &UiDocument, seat: SeatId, key: &FocusKey) -> Option<NodeId> {
    let tree = doc.tree();
    let root = doc.root();
    let node = tree.find_unique_by_key(root, &key.item)?;
    let order = tree.sequential_focus_order(root, seat);
    if order.contains(&node) {
        return Some(node);
    }
    // Composite controls may delegate focus to a keyboard stop (e.g. a tab's
    // close affordance). Respect the controller's explicit owner and seat trap.
    match tree.focus_on_pointer(node) {
        fret_core::FocusOnPointer::Redirect(owner)
            if tree.is_available(node) && order.contains(&owner) =>
        {
            Some(owner)
        }
        _ => None,
    }
}
