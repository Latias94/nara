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
