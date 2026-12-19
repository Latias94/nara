//! Field-level source references for authoring tools. Paths share one project-relative VFS root.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use nara_core::vfs::VfsPath;

use crate::AssetId;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AuthoringDocKey {
    Asset(AssetId),
    Path(VfsPath),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AuthoringRefTarget {
    AssetId(AssetId),
    Path(VfsPath),
}

impl AuthoringRefTarget {
    fn key(&self) -> AuthoringDocKey {
        match self {
            Self::AssetId(id) => AuthoringDocKey::Asset(*id),
            Self::Path(path) => AuthoringDocKey::Path(path.clone()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AuthoringRefKind {
    /// A reference read from a typed schema field.
    ExactStructured,
    /// An advisory path paired with a stable ID. Rewriting the hint preserves the ID.
    PathHint,
    /// An uncertain text match that needs independent confirmation.
    HeuristicText,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AuthoringRefEdge {
    pub source: AuthoringDocKey,
    pub source_path: Option<VfsPath>,
    pub owner: String,
    pub field_path: String,
    pub target: AuthoringRefTarget,
    pub kind: AuthoringRefKind,
    pub rewritable: bool,
    pub source_revision: u64,
    pub from_unsaved_overlay: bool,
}

/// A complete snapshot. On insertion the document and layer supply each edge's provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthoringDocRecord {
    pub source: AuthoringDocKey,
    pub source_path: Option<VfsPath>,
    pub source_revision: u64,
    /// The format prevents exhaustive structured extraction.
    pub opaque: bool,
    pub edges: Vec<AuthoringRefEdge>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveImpactReport {
    pub asset: AssetId,
    pub old_path: Option<VfsPath>,
    pub new_path: VfsPath,
    pub exact_refs: Vec<AuthoringRefEdge>,
    pub hint_refs: Vec<AuthoringRefEdge>,
    pub heuristic_refs: Vec<AuthoringRefEdge>,
    pub unknown_opaque_docs: Vec<AuthoringDocKey>,
    pub target_path_conflict: Option<AssetId>,
}

#[derive(Clone, Debug, Default)]
struct Documents {
    records: BTreeMap<AuthoringDocKey, AuthoringDocRecord>,
    // Index field positions by authored spelling. Registry changes need no reindexing.
    reverse: BTreeMap<AuthoringDocKey, BTreeSet<(AuthoringDocKey, usize)>>,
}

impl Documents {
    fn upsert(&mut self, mut record: AuthoringDocRecord, overlay: bool) {
        self.remove(&record.source);
        for edge in &mut record.edges {
            edge.source.clone_from(&record.source);
            edge.source_path.clone_from(&record.source_path);
            edge.source_revision = record.source_revision;
            edge.from_unsaved_overlay = overlay;
        }
        record.edges.sort_unstable();
        record.edges.dedup();
        for (index, edge) in record.edges.iter().enumerate() {
            self.reverse
                .entry(edge.target.key())
                .or_default()
                .insert((record.source.clone(), index));
        }
        self.records.insert(record.source.clone(), record);
    }

    fn remove(&mut self, key: &AuthoringDocKey) {
        let Some(record) = self.records.remove(key) else {
            return;
        };
        for (index, edge) in record.edges.into_iter().enumerate() {
            if let Entry::Occupied(mut entry) = self.reverse.entry(edge.target.key()) {
                entry.get_mut().remove(&(edge.source, index));
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
    }
}

/// An unsaved snapshot shadows the entire saved document, including its opaque status.
/// Queries include all evidence kinds. Only structured edges establish a typed reference.
#[derive(Clone, Debug, Default)]
pub struct AuthoringReferenceGraph {
    paths: BTreeMap<AssetId, VfsPath>,
    ids: BTreeMap<VfsPath, AssetId>,
    disk: Documents,
    overlays: Documents,
}

impl AuthoringReferenceGraph {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace any previous binding of either the ID or the full path.
    pub fn register_asset(&mut self, id: AssetId, path: VfsPath) {
        self.unregister_asset(id);
        if let Some(previous) = self.ids.insert(path.clone(), id) {
            self.paths.remove(&previous);
        }
        self.paths.insert(id, path);
    }

    pub fn unregister_asset(&mut self, id: AssetId) {
        if let Some(path) = self.paths.remove(&id) {
            self.ids.remove(&path);
        }
    }

    #[must_use]
    pub fn resolve_path(&self, path: &VfsPath) -> Option<AssetId> {
        self.ids.get(path).copied()
    }

    #[must_use]
    pub fn resolve_id(&self, id: AssetId) -> Option<&VfsPath> {
        self.paths.get(&id)
    }

    pub fn upsert_disk_document(&mut self, record: AuthoringDocRecord) {
        self.disk.upsert(record, false);
    }

    pub fn remove_disk_document(&mut self, source: &AuthoringDocKey) {
        self.disk.remove(source);
    }

    pub fn upsert_unsaved_overlay(&mut self, record: AuthoringDocRecord) {
        self.overlays.upsert(record, true);
    }

    pub fn clear_unsaved_overlay(&mut self, source: &AuthoringDocKey) {
        self.overlays.remove(source);
    }

    pub fn clear_all_overlays(&mut self) {
        self.overlays = Documents::default();
    }

    // Prefer the stable ID when both spellings occur in a single layer.
    fn keys(&self, key: &AuthoringDocKey) -> impl Iterator<Item = AuthoringDocKey> {
        let (id, path) = match key {
            AuthoringDocKey::Asset(id) => (Some(*id), self.resolve_id(*id)),
            AuthoringDocKey::Path(path) => (self.resolve_path(path), Some(path)),
        };
        id.map(AuthoringDocKey::Asset)
            .into_iter()
            .chain(path.cloned().map(AuthoringDocKey::Path))
    }

    fn document(&self, key: &AuthoringDocKey) -> Option<&AuthoringDocRecord> {
        [&self.overlays, &self.disk]
            .into_iter()
            .find_map(|layer| self.keys(key).find_map(|alias| layer.records.get(&alias)))
    }

    fn outgoing(&self, key: &AuthoringDocKey) -> &[AuthoringRefEdge] {
        self.document(key).map_or(&[], |record| &record.edges)
    }

    fn is_active(&self, record: &AuthoringDocRecord) -> bool {
        // Only the selected snapshot owns its edge positions, even at equal revisions.
        self.document(&record.source)
            .is_some_and(|active| std::ptr::eq(active, record))
    }

    fn incoming(&self, key: &AuthoringDocKey) -> BTreeSet<&AuthoringRefEdge> {
        let mut edges = BTreeSet::new();
        for target in self.keys(key) {
            for layer in [&self.disk, &self.overlays] {
                let Some(matches) = layer.reverse.get(&target) else {
                    continue;
                };
                for (source, index) in matches {
                    let record = &layer.records[source];
                    if self.is_active(record) {
                        edges.insert(&record.edges[*index]);
                    }
                }
            }
        }
        edges
    }

    #[must_use]
    pub fn direct_dependencies(&self, source: &AuthoringDocKey) -> Vec<AuthoringRefEdge> {
        self.outgoing(source).to_vec()
    }

    #[must_use]
    pub fn direct_dependents(&self, target: &AuthoringRefTarget) -> Vec<AuthoringRefEdge> {
        self.incoming(&target.key()).into_iter().cloned().collect()
    }

    /// Return reachable documents and unresolved leaves in key order, excluding the source.
    #[must_use]
    pub fn recursive_dependencies(&self, source: &AuthoringDocKey) -> Vec<AuthoringDocKey> {
        self.walk(source, |key| {
            self.outgoing(key).iter().map(|edge| edge.target.key())
        })
    }

    /// Return all transitive users in key order, excluding the target.
    #[must_use]
    pub fn recursive_dependents(&self, target: &AuthoringRefTarget) -> Vec<AuthoringDocKey> {
        self.walk(&target.key(), |key| {
            self.incoming(key)
                .into_iter()
                .map(|edge| edge.source.clone())
        })
    }

    fn walk<I: IntoIterator<Item = AuthoringDocKey>>(
        &self,
        root: &AuthoringDocKey,
        neighbors: impl Fn(&AuthoringDocKey) -> I,
    ) -> Vec<AuthoringDocKey> {
        // Keep the active document's own key. Registered leaves use their stable ID.
        let canonical = |key: &AuthoringDocKey| {
            if let Some(doc) = self.document(key) {
                return doc.source.clone();
            }
            self.keys(key).next().unwrap_or_else(|| key.clone())
        };
        let root = canonical(root);
        let mut visited = BTreeSet::from([root.clone()]);
        let mut pending = vec![root.clone()];
        while let Some(key) = pending.pop() {
            for neighbor in neighbors(&key) {
                let next = canonical(&neighbor);
                if visited.insert(next.clone()) {
                    pending.push(next);
                }
            }
        }
        visited.remove(&root);
        visited.into_iter().collect()
    }

    #[must_use]
    pub fn opaque_documents(&self) -> Vec<AuthoringDocKey> {
        self.disk
            .records
            .values()
            .chain(self.overlays.records.values())
            .filter(|doc| doc.opaque && self.is_active(doc))
            .map(|doc| doc.source.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    #[must_use]
    pub fn move_impact(&self, asset: AssetId, new_path: &VfsPath) -> MoveImpactReport {
        let mut report = MoveImpactReport {
            asset,
            old_path: self.resolve_id(asset).cloned(),
            new_path: new_path.clone(),
            exact_refs: Vec::new(),
            hint_refs: Vec::new(),
            heuristic_refs: Vec::new(),
            unknown_opaque_docs: self.opaque_documents(),
            target_path_conflict: self.resolve_path(new_path).filter(|&id| id != asset),
        };
        for edge in self.direct_dependents(&AuthoringRefTarget::AssetId(asset)) {
            match edge.kind {
                AuthoringRefKind::ExactStructured => report.exact_refs.push(edge),
                AuthoringRefKind::PathHint => report.hint_refs.push(edge),
                AuthoringRefKind::HeuristicText => report.heuristic_refs.push(edge),
            }
        }
        report
    }
}

/// Decode a schema and select its asset fields in schema order. RON skips line and nested
/// block comments while preserving quoted literals. Resolve aliases in the author's scope
/// and project auxiliary products onto their owning source for file operations.
#[cfg(feature = "authoring")]
pub fn extract_structured_ron_refs<'de, T, I>(
    text: &'de str,
    scope: &crate::AssetPathScope,
    select: impl FnOnce(T) -> I,
) -> std::io::Result<Vec<AuthoringRefTarget>>
where
    T: serde::Deserialize<'de>,
    I: IntoIterator<Item = crate::AssetRef>,
{
    use crate::AssetRef;

    let document = crate::parse_authoring_ron(text)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    select(document)
        .into_iter()
        .map(|reference| match reference {
            AssetRef::Path(path) => {
                VfsPath::new(scope.resolve(&path).as_str()).map(AuthoringRefTarget::Path)
            }
            AssetRef::StableId(id) => Ok(AuthoringRefTarget::AssetId(id)),
            AssetRef::Product(product) => Ok(AuthoringRefTarget::AssetId(product.source_id())),
        })
        .collect()
}

#[cfg(test)]
#[path = "../tests/unit/authoring_refs.rs"]
mod tests;
