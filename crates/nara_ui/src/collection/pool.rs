use super::*;
pub(super) struct Resident {
    pub index: usize,
    pub revision: u64,
    pub logical: u64,
}
#[derive(Debug, Clone)]
pub struct RowLease<K> {
    pub collection: UiCollectionId,
    pub generation: u64,
    pub key: K,
    pub slot: NodeSlotToken,
    pub row_revision: u64,
    document: u64,
    surface: u64,
    scope_id: Option<MenuScopeId>,
    scope: u64,
}
impl<K: Clone + Eq + Hash> UiCollection<K> {
    pub fn node(&self, key: &K) -> Option<NodeId> {
        self.pool.get(key)
    }
    pub fn lease(&self, doc: &UiDocument, key: &K) -> Option<RowLease<K>> {
        if !self.live(doc) {
            return None;
        }
        let slot = self.pool.slot_token(key)?;
        self.pool.resolve_slot(doc.tree(), key, slot)?;
        Some(RowLease {
            collection: self.id,
            generation: self.revision?.generation,
            key: key.clone(),
            slot,
            row_revision: self.resident.get(key)?.revision,
            document: self.document,
            surface: doc.inner.collections.generation,
            scope_id: self.config.scope,
            scope: self.scope(doc)?,
        })
    }
    /// Resolve at commit time, before applying any mutation to the source.
    pub fn resolve_lease(
        &self,
        doc: &UiDocument,
        source: &impl UiCollectionSource<Key = K>,
        lease: &RowLease<K>,
    ) -> Result<NodeId, UiCollectionError> {
        let key = &lease.key;
        if !self.live(doc)
            || lease.collection != self.id
            || lease.document != doc.contract_revision()
            || lease.surface != doc.inner.collections.generation
            || self.config.scope != lease.scope_id
            || self.scope(doc) != Some(lease.scope)
            || source.revision().generation != lease.generation
            || self
                .revision
                .is_none_or(|r| r.generation != lease.generation)
            || source.index_of(key).and_then(|i| source.key_at(i)).as_ref() != Some(key)
            || self
                .resident
                .get(key)
                .is_none_or(|r| r.revision != lease.row_revision)
            || source.row_revision(key) != lease.row_revision
        {
            return Err(UiCollectionError::StaleLease);
        }
        self.pool
            .resolve_slot(doc.tree(), key, lease.slot)
            .ok_or(UiCollectionError::StaleLease)
    }
}

/// A logical identity survives reorder, but is never reassigned to another key.
#[derive(Debug, Clone)]
pub struct CollectionActivation(RowLease<u64>);
impl CollectionActivation {
    pub fn collection(&self) -> UiCollectionId {
        self.0.collection
    }
}
#[derive(Debug)]
pub(super) struct MountedRow {
    pub collection: UiCollectionId,
    pub logical: u64,
    pub slot: NodeSlotToken,
    pub generation: u64,
    pub revision: u64,
    pub endpoint: (WindowId, InputSeatId),
    pub scope: Option<MenuScopeId>,
}
impl CollectionRegistry {
    pub(crate) fn capture(
        &mut self,
        tree: &fret_core::UiTree,
        data: &fret_data::DataStore,
        document: u64,
    ) {
        if self.rows.is_empty() {
            return;
        }
        for action in tree.pending_actions() {
            let fret_core::UiAction::Trigger {
                source,
                tx,
                seat,
                action,
                ..
            } = action
            else {
                continue;
            };
            let Some(row) = self.rows.get(source) else {
                continue;
            };
            if data.action_interner().resolve(*action) != Some("collection.activate")
                || !self.captured.insert(*tx)
            {
                continue;
            }
            let (active, scope) = self.scopes.get(&row.endpoint).copied().unwrap_or_default();
            if *seat != SeatId(row.endpoint.1.get())
                || active.map(|v| v.1) != row.scope
                || active.is_some_and(|v| Some(v.0) != self.surface)
            {
                continue;
            }
            // A host that stops draining input must not retain an unbounded event history.
            if self.activations.len() == 256 {
                self.activations.pop_front();
            }
            self.activations.push_back(CollectionActivation(RowLease {
                collection: row.collection,
                generation: row.generation,
                key: row.logical,
                slot: row.slot,
                row_revision: row.revision,
                document,
                surface: self.generation,
                scope_id: row.scope,
                scope,
            }));
        }
    }
}
impl UiDocument {
    /// Drain once per host update. Resolve each activation against the current source.
    /// The queue retains the 256 most recent activations, dropping the oldest on overflow.
    pub fn drain_collection_activations(
        &mut self,
    ) -> impl Iterator<Item = CollectionActivation> + '_ {
        self.capture_row_actions();
        self.inner.collections.activations.drain(..)
    }
}
impl<K: Clone + Eq + Hash> UiCollection<K> {
    pub fn resolve_activation(
        &self,
        doc: &UiDocument,
        source: &impl UiCollectionSource<Key = K>,
        activation: CollectionActivation,
    ) -> Result<RowLease<K>, UiCollectionError> {
        let a = activation.0;
        let key = self
            .resident
            .iter()
            .find_map(|(key, row)| (row.logical == a.key).then(|| key.clone()))
            .ok_or(UiCollectionError::StaleLease)?;
        let lease = RowLease {
            collection: a.collection,
            generation: a.generation,
            key,
            slot: a.slot,
            row_revision: a.row_revision,
            document: a.document,
            surface: a.surface,
            scope_id: a.scope_id,
            scope: a.scope,
        };
        self.resolve_lease(doc, source, &lease)?;
        Ok(lease)
    }
}
