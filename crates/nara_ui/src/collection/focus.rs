use super::*;
impl<K: Clone + Hash + Eq> UiCollection<K> {
    pub(super) fn focused_key(&self, doc: &UiDocument) -> Option<K> {
        let node = doc.tree().focused_for_seat(self.seat())?;
        self.pool
            .slots()
            .find_map(|(key, id)| (node == id).then(|| key.clone()))
    }
    pub(super) fn recovery(
        &self,
        doc: &mut UiDocument,
        source: &impl UiCollectionSource<Key = K>,
        changed: bool,
    ) -> Option<usize> {
        let seat = self.seat();
        let root = doc.root();
        let tree = doc.focus_tree();
        let restore = tree
            .take_logical_focus_restores(|owner| owner == self.owner)
            .into_iter()
            .find(|r| r.seat == seat && r.is_current(tree));
        let (key, old) = if let Some(request) = restore {
            (
                self.resident.iter().find_map(|(key, r)| {
                    (r.logical.to_string() == request.key).then(|| key.clone())
                }),
                request.previous_index,
            )
        } else if changed {
            let key = self.focused_key(doc)?;
            let index = self.resident.get(&key)?.index;
            (Some(key), index)
        } else {
            return None;
        };
        if let Some(index) = key.as_ref().and_then(|k| source.index_of(k)) {
            return Some(index);
        }
        // Move off the retiring occupant before recycling it, including when empty.
        let _ = doc.focus_tree().set_focus_for_seat(root, seat, self.owner);
        Some(old.min(source.len().checked_sub(1)?))
    }
    pub(super) fn restore(&self, doc: &mut UiDocument, key: &K) {
        let Some(row) = self.resident.get(key) else {
            return;
        };
        let Some(node) = self.node(key) else { return };
        let root = doc.root();
        let seat = self.seat();
        let tree = doc.focus_tree();
        if tree.focused_for_seat(seat) == Some(node) {
            return;
        }
        if let Some(request) =
            tree.request_logical_focus(root, seat, self.owner, row.logical.to_string().into())
            && let Some(occupant) = tree.occupant_id(node)
            && !tree.complete_logical_focus(root, seat, request, occupant)
        {
            tree.cancel_logical_focus(root, seat, request);
        }
    }
}
