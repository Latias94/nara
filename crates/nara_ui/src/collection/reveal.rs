use super::*;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevealFollowUp {
    RevealOnly,
    Focus,
    Activate,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevealStatus {
    Pending,
    Completed,
    Missing,
    Cancelled,
    Stale,
}
#[derive(Debug, Clone)]
pub struct RevealVirtual<K> {
    pub key: K,
    pub expected_generation: u64,
    pub alignment: ScrollAlign,
    pub follow_up: RevealFollowUp,
}
pub(super) struct Pending<K> {
    lease: RowLease<K>,
    request: Option<u64>,
    follow_up: RevealFollowUp,
    order: u64,
}
impl UiDocument {
    /// Begin a reveal. The handle identifies the collection, document, window and seat.
    pub fn reveal_collection_item<S: UiCollectionSource>(
        &mut self,
        collection: &mut UiCollection<S::Key>,
        source: &S,
        request: RevealVirtual<S::Key>,
        present: impl FnMut(&S::Key, S::Row) -> String,
    ) -> Result<RevealStatus, UiCollectionError> {
        collection.begin(self, source, request, present)
    }
}
impl<K: Clone + Hash + Eq> UiCollection<K> {
    fn cancel(&self, doc: &mut UiDocument, id: Option<u64>) {
        let root = doc.root();
        if let Some(id) = id {
            doc.focus_tree().cancel_logical_focus(root, self.seat(), id);
        }
    }
    fn begin<S: UiCollectionSource<Key = K>>(
        &mut self,
        doc: &mut UiDocument,
        source: &S,
        jump: RevealVirtual<K>,
        present: impl FnMut(&K, S::Row) -> String,
    ) -> Result<RevealStatus, UiCollectionError> {
        if !self.live(doc)
            || self.scope(doc).is_none()
            || source.revision().generation != jump.expected_generation
        {
            return Ok(RevealStatus::Stale);
        }
        if let Some(old) = self.pending.take() {
            self.cancel(doc, old.request);
        }
        let Some(index) = source.index_of(&jump.key) else {
            return Ok(RevealStatus::Missing);
        };
        let axis = self.axis(source.len())?;
        doc.settle_collection()?;
        let offset = axis
            .scroll_to_index_with_insets(
                index,
                jump.alignment,
                doc.tree().scroll_offset(self.owner)[1] as f64,
                self.config.viewport,
                self.config.insets,
            )
            .ok_or(UiCollectionError::InvalidGeometry)?;
        let root = doc.root();
        let seat = self.seat();
        let logical = self
            .resident
            .get(&jump.key)
            .map_or_else(identity, |r| r.logical);
        let request = if jump.follow_up == RevealFollowUp::RevealOnly {
            None
        } else {
            if doc.tree().focused_for_seat(seat).is_none() {
                let _ = doc.focus_tree().set_focus_for_seat(root, seat, self.owner);
            }
            let Some(id) = doc.focus_tree().request_logical_focus(
                root,
                seat,
                self.owner,
                logical.to_string().into(),
            ) else {
                return Ok(RevealStatus::Cancelled);
            };
            Some(id)
        };
        if let Err(error) = self.window(doc, source, offset, present, Some((&jump.key, logical))) {
            self.cancel(doc, request);
            return Err(error);
        }
        let Some(lease) = self.lease(doc, &jump.key) else {
            self.cancel(doc, request);
            return Ok(RevealStatus::Missing);
        };
        self.pending = Some(Pending {
            lease,
            request,
            follow_up: jump.follow_up,
            order: source.revision().order,
        });
        Ok(RevealStatus::Pending)
    }
    /// Consume one staged operation. A completed operation cannot be replayed.
    pub fn complete_reveal(
        &mut self,
        doc: &mut UiDocument,
        source: &impl UiCollectionSource<Key = K>,
    ) -> Result<RevealStatus, UiCollectionError> {
        let Some(p) = self.pending.take() else {
            return Ok(RevealStatus::Cancelled);
        };
        if source.index_of(&p.lease.key).is_none() {
            self.cancel(doc, p.request);
            return Ok(RevealStatus::Missing);
        }
        if let Err(error) = doc.settle_collection() {
            self.cancel(doc, p.request);
            return Err(error);
        }
        let Ok(node) = self.resolve_lease(doc, source, &p.lease) else {
            self.cancel(doc, p.request);
            return Ok(RevealStatus::Stale);
        };
        if source.revision().order != p.order {
            self.cancel(doc, p.request);
            return Ok(RevealStatus::Stale);
        }
        let root = doc.root();
        let seat = self.seat();
        if let Some(id) = p.request
            && !doc
                .focus_tree()
                .complete_logical_focus(root, seat, id, p.lease.slot.occupant())
        {
            self.cancel(doc, p.request);
            return Ok(RevealStatus::Cancelled);
        }
        if p.follow_up == RevealFollowUp::Activate {
            if self.resolve_lease(doc, source, &p.lease) != Ok(node)
                || doc.tree().focused_for_seat(seat) != Some(node)
                || !doc.tree().semantic_action_allowed_for_seat(
                    root,
                    seat,
                    node,
                    SemanticsActions::ACTIVATE,
                )
            {
                return Ok(RevealStatus::Stale);
            }
            if !doc
                .focus_tree()
                .with_input_origin(root, seat, |tree| tree.activate_semantic(root, node))
            {
                return Ok(RevealStatus::Cancelled);
            }
        }
        Ok(RevealStatus::Completed)
    }
}

impl<K: Clone + Hash + Eq> UiCollection<K> {
    /// Call before ordinary focus traversal. None delegates to Fret within the mounted window.
    pub fn navigate_boundary<S: UiCollectionSource<Key = K>>(
        &mut self,
        doc: &mut UiDocument,
        source: &S,
        action: nara_input::NavigationAction,
        present: impl FnMut(&K, S::Row) -> String,
    ) -> Result<Option<RevealStatus>, UiCollectionError> {
        use nara_input::NavigationAction::*;
        let Some(key) = self.focused_key(doc) else {
            return Ok(None);
        };
        let Some(index) = source.index_of(&key) else {
            return Ok(Some(RevealStatus::Stale));
        };
        let lanes = self.config.lanes;
        let next = match action {
            Down => index.checked_add(lanes),
            Up => index.checked_sub(lanes),
            TabNext => index.checked_add(1),
            TabPrevious => index.checked_sub(1),
            Right if index % lanes + 1 < lanes => index.checked_add(1),
            Left if !index.is_multiple_of(lanes) => index.checked_sub(1),
            _ => None,
        };
        let Some(key) = next.and_then(|i| source.key_at(i)) else {
            return Ok(None);
        };
        if self.node(&key).is_some() {
            return Ok(None);
        }
        let request = RevealVirtual {
            key,
            expected_generation: self
                .revision
                .ok_or(UiCollectionError::StaleLease)?
                .generation,
            alignment: ScrollAlign::Nearest,
            follow_up: RevealFollowUp::Focus,
        };
        let status = doc.reveal_collection_item(self, source, request, present)?;
        if status == RevealStatus::Pending {
            self.complete_reveal(doc, source).map(Some)
        } else {
            Ok(Some(status))
        }
    }
}
