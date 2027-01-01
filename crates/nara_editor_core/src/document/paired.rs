use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::ComponentValue;
use nara_scene::authoring::{SceneDocument, prefab::PrefabOverridePath};

#[cfg(any(unix, windows))]
use super::{DocumentLock, ReadLockedDocument, SceneDocumentLock};
use super::{
    DocumentMutation, DocumentRevision, EditorCommand, EditorError, EditorSession,
    PrefabFieldOverride, PrefabLayerTarget, SceneProjection, history::HistoryTransactionLink,
};
use crate::SelectionState;

mod edit;
mod gestures;
pub use edit::DocumentWorkspaceEdit;
mod prefab_apply;
pub use prefab_apply::PrefabApplyPlan;
mod provenance;
#[cfg(any(unix, windows))]
mod references;
mod replay;
#[cfg(any(unix, windows))]
mod save;
#[cfg(any(unix, windows))]
pub use save::{CloseRequirements, SavePlan, WorkspaceSaveError, WorkspaceSaveSummary};

/// Workspace-local identity shared by all participating history entries of one atomic prefab
/// apply transaction across N documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PairedTransactionId(DocumentRevision);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairedHistoryBlockReason {
    PartnerNotOpen,
    GestureActive,
    CursorNotAtBoundary,
    WouldDiscardPartnerBoundary,
}

#[derive(Clone)]
pub(super) struct PairedTransaction {
    /// Sorted, deduplicated list of all open documents participating in this transaction.
    pub(super) participants: Arc<[DocumentId]>,
    /// Consumer document where the override originated (may be a Scene, Prefab, or PrefabVariant).
    pub(super) scene: DocumentId,
    /// Target upstream source prefab document receiving the applied value.
    pub(super) source: DocumentId,
    /// Target upstream source prefab asset ID.
    pub(super) asset: AssetId,
    /// Immediate prefab asset referenced by `scene` (mount asset or variant `base_prefab`).
    pub(super) consumer_asset: AssetId,
    /// Intermediate prefab documents (variants or nested mounts) whose shadowed overrides were cleared.
    pub(super) intermediate_docs: Vec<(AssetId, DocumentId)>,
    pub(super) instance: EntityUuid,
    pub(super) path: PrefabOverridePath,
    pub(super) target_source: Vec<(AssetId, DocumentId, EntityUuid)>,
    pub(super) expected: Arc<ComponentValue>,
}

type Library = BTreeMap<AssetId, SceneDocument>;
type Projections = BTreeMap<DocumentId, (Library, SceneProjection)>;

/// Depth counts nonempty history steps, even if the next step is temporarily blocked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UndoActionStatus {
    pub available: bool,
    pub label: Option<String>,
    pub depth: usize,
}

/// Lifecycle events for services that track open documents and their published projections.
pub enum DocumentWorkspaceChange<'a> {
    Opened(&'a EditorSession),
    Closed(DocumentId),
    Edited,
    GestureStarted {
        prefab_source: bool,
        reservation: Option<&'a EditorSession>,
    },
    GestureEnded,
    GestureRefreshed(&'a EditorSession),
    ReviewedGizmoCommitted {
        review_id: &'a str,
        document: DocumentId,
    },
}

/// A workspace service can observe published edits and validate its reviewed gizmo gestures.
pub trait DocumentWorkspaceObserver: Send + Sync {
    fn workspace_changed(&mut self, change: DocumentWorkspaceChange<'_>);

    fn validate_gizmo_start(
        &mut self,
        _review_id: &str,
        _document: DocumentId,
        _entities: &BTreeSet<EntityUuid>,
    ) -> Result<(), EditorError> {
        Err(EditorError::StaleGesture)
    }

    fn validate_gizmo_commit(
        &mut self,
        _review_id: &str,
        _baseline: &EditorSession,
        _candidate: &EditorSession,
    ) -> Result<(), EditorError> {
        Err(EditorError::StaleGesture)
    }
}

/// Owns open sessions so no caller can advance one side of a paired history or bypass save order.
pub struct DocumentWorkspace {
    #[cfg(any(unix, windows))]
    pub(super) pending_saves: BTreeMap<DocumentId, EntityUuid>,
    identity: DocumentRevision,
    sessions: BTreeMap<DocumentId, EditorSession>,
    sources: BTreeMap<AssetId, DocumentId>,
    pairs: BTreeMap<PairedTransactionId, PairedTransaction>,
    observer: Option<Box<dyn DocumentWorkspaceObserver>>,
    clipboard: super::EditorClipboard,
    #[cfg(any(unix, windows))]
    obligations: BTreeMap<(DocumentId, EntityUuid, PrefabOverridePath), PairedTransaction>,
}

impl Default for DocumentWorkspace {
    fn default() -> Self {
        Self {
            #[cfg(any(unix, windows))]
            pending_saves: BTreeMap::new(),
            identity: DocumentRevision::fresh(),
            sessions: BTreeMap::new(),
            sources: BTreeMap::new(),
            pairs: BTreeMap::new(),
            observer: None,
            clipboard: super::EditorClipboard::default(),
            #[cfg(any(unix, windows))]
            obligations: BTreeMap::new(),
        }
    }
}

impl DocumentWorkspace {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_observer(observer: impl DocumentWorkspaceObserver + 'static) -> Self {
        Self {
            observer: Some(Box::new(observer)),
            ..Self::default()
        }
    }

    fn notify(&mut self, change: DocumentWorkspaceChange<'_>) {
        if let Some(observer) = &mut self.observer {
            observer.workspace_changed(change);
        }
    }

    fn notify_opened(&mut self, document: DocumentId) {
        if let Some(observer) = &mut self.observer {
            observer.workspace_changed(DocumentWorkspaceChange::Opened(&self.sessions[&document]));
        }
    }

    pub fn open_scene(&mut self, session: EditorSession) -> Result<DocumentId, EditorError> {
        self.open_session(None, session)
    }

    pub fn open_prefab(
        &mut self,
        asset: AssetId,
        session: EditorSession,
    ) -> Result<DocumentId, EditorError> {
        self.open_session(Some(asset), session)
    }

    fn open_session(
        &mut self,
        asset: Option<AssetId>,
        mut session: EditorSession,
    ) -> Result<DocumentId, EditorError> {
        self.require_idle_for_edit()?;
        session.poll_gizmo_lease();
        let document = self.check_new(&session)?;
        session.document.workspace_managed = true;
        let mut sources = self.sources.clone();
        if let Some(asset) = asset {
            if sources.insert(asset, document).is_some() {
                return Err(EditorError::PrefabAlreadyOpen(asset));
            }
            session.asset_id = Some(asset);
        }
        let projections = self.validate(&sources, &[(document, &session)], None, true)?;
        self.sources = sources;
        self.publish([(document, session)], projections);
        self.notify_opened(document);
        Ok(document)
    }

    fn check_new(&self, session: &EditorSession) -> Result<DocumentId, EditorError> {
        session.require_idle()?;
        let id = session.document.scene.id;
        if self.sessions.contains_key(&id) {
            return Err(EditorError::DocumentAlreadyOpen(id));
        }
        if let Some(link) = session
            .history
            .entries
            .iter()
            .find_map(|entry| entry.pair.as_ref())
        {
            return Err(EditorError::PairedHistoryBlocked {
                transaction: link.transaction,
                blocking_doc: link.first_partner(id).unwrap_or(id),
                reason: PairedHistoryBlockReason::PartnerNotOpen,
            });
        }
        Ok(id)
    }

    pub fn session(&self, document: DocumentId) -> Result<&EditorSession, EditorError> {
        self.sessions
            .get(&document)
            .ok_or(EditorError::DocumentNotOpen(document))
    }

    /// Rebind all histories and validate their reachable projections before publishing any tab.
    pub fn set_registry_all(
        &mut self,
        registry: crate::EditorRegistry,
    ) -> Result<Vec<super::SceneDocumentError>, EditorError> {
        self.require_idle_for_edit()?;
        let mut diagnostics = Vec::new();
        let mut staged = Vec::with_capacity(self.sessions.len());
        for (&id, current) in &self.sessions {
            let mut next = current.stage_edit();
            diagnostics.extend(next.set_registry(registry.clone())?);
            staged.push((id, next));
        }
        let refs: Vec<_> = staged.iter().map(|(id, session)| (*id, session)).collect();
        let projections = self.validate(&self.sources, &refs, None, true)?;
        self.publish(staged, projections);
        Ok(diagnostics)
    }

    pub fn open_sources(&self) -> impl Iterator<Item = (AssetId, &SceneDocument)> {
        self.sources
            .iter()
            .map(|(&asset, id)| (asset, self.sessions[id].document.scene()))
    }

    #[cfg(any(unix, windows))]
    pub fn reload_sources(
        &mut self,
        id: DocumentId,
        disk: Option<super::EditorDocument>,
        prefabs: Library,
    ) -> Result<bool, EditorError> {
        self.session(id)?;
        self.reload_open_sources(disk.map(|disk| (id, disk)).into_iter().collect(), prefabs)
    }

    /// Adopts clean disk versions and records dirty conflicts as one workspace update. Open
    /// prefab definitions come from the staged tabs, and all consumer histories are checked
    /// before publishing any of the new baselines or projections.
    #[cfg(any(unix, windows))]
    pub fn reload_open_sources(
        &mut self,
        disks: BTreeMap<DocumentId, super::EditorDocument>,
        mut prefabs: Library,
    ) -> Result<bool, EditorError> {
        self.require_idle_for_edit()?;
        let mut staged = BTreeMap::new();
        let deadline = DocumentLock::deadline();
        let mut conflicts = BTreeSet::new();
        let locks = loop {
            let paths = disks
                .values()
                .filter_map(super::EditorDocument::path)
                .filter(|path| !conflicts.contains(*path));
            match super::disk::lock_documents(paths, deadline) {
                Ok(locks) => break locks,
                Err(EditorError::ExternalModification(path)) if conflicts.insert(path.clone()) => {}
                Err(error) => return Err(error),
            }
        };
        for (id, disk) in disks {
            let local = self.session(id)?;
            let next = if let Some(path) = disk.path().filter(|path| conflicts.contains(*path)) {
                if !local.is_dirty() {
                    return Err(EditorError::ExternalModification(path.to_owned()));
                }
                local.stage_reload(super::disk::DiskReload::Unchanged, Some(path.to_owned()))?
            } else {
                local.stage_disk_source(disk, &locks)?
            };
            if let Some(next) = next {
                staged.insert(id, next);
            }
        }
        prefabs.retain(|asset, _| !self.sources.contains_key(asset));
        for (&id, local) in &self.sessions {
            if prefabs
                .iter()
                .any(|(asset, scene)| local.prefabs.get(asset) != Some(scene))
            {
                staged
                    .entry(id)
                    .or_insert_with(|| local.stage_edit())
                    .prefabs
                    .extend(prefabs.clone());
            }
        }
        self.publish_reloads(staged)
    }

    #[cfg(any(unix, windows))]
    fn publish_reloads(
        &mut self,
        staged: BTreeMap<DocumentId, EditorSession>,
    ) -> Result<bool, EditorError> {
        if staged.is_empty() {
            return Ok(false);
        }
        let replacements: Vec<_> = staged.iter().map(|(&id, session)| (id, session)).collect();
        // Journal recovery and ordinary reloads must validate the same changed baselines.
        let saved_changes = replacements
            .iter()
            .filter_map(|&(id, next)| {
                (next.document.saved_scene != self.sessions[&id].document.saved_scene
                    || self.pending_saves.contains_key(&id))
                .then_some(id)
            })
            .collect();
        self.validate_saved_reloads(&replacements, &saved_changes)?;
        let projections = self.validate(&self.sources, &replacements, None, true)?;
        self.publish(staged, projections);
        self.prune_records();
        Ok(true)
    }

    pub(super) fn session_mut(
        &mut self,
        document: DocumentId,
    ) -> Result<&mut EditorSession, EditorError> {
        self.sessions
            .get_mut(&document)
            .ok_or(EditorError::DocumentNotOpen(document))
    }

    pub fn selection_mut(
        &mut self,
        document: DocumentId,
    ) -> Result<&mut SelectionState, EditorError> {
        self.poll_gizmo_lease()?;
        Ok(self.session_mut(document)?.selection_mut())
    }

    pub fn has_clipboard_entities(&self) -> bool {
        !self.clipboard.is_empty()
    }

    pub fn copy_selected_entities(&mut self, document: DocumentId) -> Result<bool, EditorError> {
        self.require_idle_for_edit()?;
        let Some(snapshot) = super::EditorClipboard::capture(self.session(document)?)? else {
            return Ok(false);
        };
        self.clipboard = snapshot;
        Ok(true)
    }

    pub fn paste_clipboard_entities(
        &mut self,
        document: DocumentId,
    ) -> Result<Vec<EntityUuid>, EditorError> {
        let clipboard = self.clipboard.clone();
        let mut roots = Vec::new();
        self.edit_local(document, |session| {
            roots = clipboard.paste(session)?;
            Ok(!roots.is_empty())
        })?;
        Ok(roots)
    }

    #[cfg(any(unix, windows))]
    pub fn enable_autosave(
        &mut self,
        document: DocumentId,
        root: &std::path::Path,
    ) -> Result<(), EditorError> {
        self.poll_gizmo_lease()?;
        self.session_mut(document)?.enable_autosave(root)
    }

    #[cfg(any(unix, windows))]
    pub fn restore_autosave_recovery(
        &mut self,
        document: DocumentId,
        project: &crate::EditorProject,
    ) -> Result<bool, EditorError> {
        self.edit_local(document, |session| {
            session.restore_autosave_with(Some(project))
        })
    }

    #[cfg(any(unix, windows))]
    pub fn discard_autosave_recovery(&mut self, document: DocumentId) -> Result<(), EditorError> {
        self.poll_gizmo_lease()?;
        self.session(document)?.discard_autosave_recovery()
    }

    pub fn apply(
        &mut self,
        document: DocumentId,
        command: EditorCommand,
    ) -> Result<bool, EditorError> {
        self.apply_with_consumer_validation(document, command, |_, _, _| Ok(()))
    }

    /// Applies one edit and checks each affected consumer's projected scene before publishing.
    /// An error from the validator preserves the authored scenes and all history cursors.
    pub fn apply_with_consumer_validation(
        &mut self,
        document: DocumentId,
        command: EditorCommand,
        mut validate: impl FnMut(DocumentId, &SceneDocument, &SceneDocument) -> Result<(), EditorError>,
    ) -> Result<bool, EditorError> {
        self.edit_local_validated(
            document,
            |session| session.apply(command),
            |workspace, projections| {
                for (&consumer, (_, projection)) in projections {
                    if consumer != document {
                        let tab = &workspace.sessions[&consumer];
                        validate(
                            consumer,
                            tab.preview_scene(),
                            projection.scene(tab.document.scene()),
                        )?;
                    }
                }
                Ok(())
            },
        )
    }

    /// Adopts a clean tab's disk changes after validating its rebased history and all paired tabs.
    /// A paired entry stays linked if its changes are already present. A reload that makes either
    /// side of a reachable transaction invalid returns a history error.
    #[cfg(any(unix, windows))]
    pub fn reload_document(&mut self, document: DocumentId) -> Result<bool, EditorError> {
        self.reload_disk(document, false)
    }

    /// Explicitly adopts the disk version as an Undo step, subject to paired history admission.
    #[cfg(any(unix, windows))]
    pub fn accept_disk_version(&mut self, document: DocumentId) -> Result<bool, EditorError> {
        self.reload_disk(document, true)
    }

    #[cfg(any(unix, windows))]
    fn reload_disk(
        &mut self,
        document: DocumentId,
        accept_disk: bool,
    ) -> Result<bool, EditorError> {
        self.require_idle_for_edit()?;
        let local = self.session(document)?;
        let path = local.document.path().ok_or(EditorError::NoPath)?;
        let lock = DocumentLock::acquire(path)?;
        let disk = lock.read(path, local.registry.catalog().components())?;
        let reload = match local.plan_disk_reload(disk, accept_disk) {
            Err(EditorError::ExternalModification(path)) => {
                self.session_mut(document)?.document.reload_conflict = Some(path.clone());
                return Err(EditorError::ExternalModification(path));
            }
            other => other?,
        };
        let Some(disk_scene) = reload.scene() else {
            self.session_mut(document)?.document.reload_conflict = None;
            return Ok(false);
        };
        let mut staged = local.stage_edit();
        let authored_changed = *disk_scene != local.document.scene;
        if authored_changed {
            staged.history = local.disk_history(disk_scene)?;
            staged.document.scene.clone_from(disk_scene);
            staged.advance_revision();
        }
        staged.saved_revision = Some(staged.history.revision());
        reload.publish(&mut staged.document);
        staged.document.reload_conflict = None;
        self.validate_saved_reloads(&[(document, &staged)], &BTreeSet::from([document]))?;
        let projections = self.validate(
            &self.sources,
            &[(document, &staged)],
            None,
            authored_changed,
        )?;
        self.publish([(document, staged)], projections);
        self.prune_records();
        Ok(true)
    }

    /// Closes an unpaired tab. A closed prefab reverts to its saved definition in consumers.
    pub fn close_document(&mut self, document: DocumentId) -> Result<(), EditorError> {
        self.require_idle_for_edit()?;
        self.check_has_no_pair(document)?;
        #[cfg(any(unix, windows))]
        if self
            .obligations
            .values()
            .any(|target| target.participants.contains(&document))
        {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        let projections = self.validate(&self.sources, &[], Some(document), true)?;
        #[cfg(any(unix, windows))]
        self.session(document)?.clear_clean_autosave()?;
        #[cfg(any(unix, windows))]
        self.pending_saves.remove(&document);
        self.sessions.remove(&document);
        self.sources.retain(|_, id| *id != document);
        self.notify(DocumentWorkspaceChange::Closed(document));
        self.publish([], projections);
        Ok(())
    }

    fn check_has_no_pair(&self, document: DocumentId) -> Result<(), EditorError> {
        if let Some(link) = self
            .session(document)?
            .history
            .entries
            .iter()
            .find_map(|entry| entry.pair.as_ref())
        {
            return Err(EditorError::PairedHistoryBlocked {
                transaction: link.transaction,
                blocking_doc: link.first_partner(document).unwrap_or(document),
                reason: PairedHistoryBlockReason::WouldDiscardPartnerBoundary,
            });
        }
        Ok(())
    }

    fn require_idle(&self) -> Result<(), EditorError> {
        self.sessions
            .values()
            .try_for_each(EditorSession::require_idle)
    }

    fn edit_local(
        &mut self,
        document: DocumentId,
        edit: impl FnOnce(&mut EditorSession) -> Result<bool, EditorError>,
    ) -> Result<bool, EditorError> {
        self.edit_local_validated(document, edit, |_, _| Ok(()))
    }

    fn edit_local_validated(
        &mut self,
        document: DocumentId,
        edit: impl FnOnce(&mut EditorSession) -> Result<bool, EditorError>,
        validate_consumers: impl FnOnce(&Self, &Projections) -> Result<(), EditorError>,
    ) -> Result<bool, EditorError> {
        self.require_idle_for_edit()?;
        let local = self.session(document)?;
        let is_source = self.sources.values().any(|id| *id == document);
        if !is_source && local.history.pairs_discarded_by_push().next().is_none() {
            let changed = edit(self.session_mut(document)?)?;
            if changed {
                self.notify(DocumentWorkspaceChange::Edited);
            }
            return Ok(changed);
        }
        let mut staged = local.stage_edit();
        if !edit(&mut staged)? {
            return Ok(false);
        }
        if local
            .history
            .pairs_discarded_by_push()
            .any(|link| !staged.history.has_transaction(link.transaction))
        {
            self.check_pair_insertion(&[local])?;
        }
        let projections = if is_source {
            self.validate(&self.sources, &[(document, &staged)], None, true)?
        } else {
            BTreeMap::new()
        };
        validate_consumers(self, &projections)?;
        self.publish([(document, staged)], projections);
        Ok(true)
    }

    fn session_overlay<'a>(
        &'a self,
        replacements: &[(DocumentId, &'a EditorSession)],
    ) -> BTreeMap<DocumentId, &'a EditorSession> {
        let mut sessions: BTreeMap<_, _> = self
            .sessions
            .iter()
            .map(|(&id, session)| (id, session))
            .collect();
        sessions.extend(replacements.iter().copied());
        sessions
    }

    fn publish(
        &mut self,
        replacements: impl IntoIterator<Item = (DocumentId, EditorSession)>,
        projections: Projections,
    ) {
        let mut replaced = BTreeSet::new();
        for (id, session) in replacements {
            replaced.insert(id);
            self.sessions.insert(id, session);
        }
        for (id, (library, projection)) in projections {
            let session = self
                .sessions
                .get_mut(&id)
                .expect("prevalidated open document");
            session.prefabs = library;
            if session.projection != projection {
                session.projection = projection;
                session.advance_revision();
                replaced.insert(id);
            }
        }
        for id in replaced {
            self.sessions
                .get_mut(&id)
                .expect("published tab")
                .prune_selection();
        }
        self.notify(DocumentWorkspaceChange::Edited);
    }

    // A failed write or replay can reveal an external modification before the watcher.
    fn note_history_conflict(&mut self, error: &EditorError) {
        #[cfg(any(unix, windows))]
        if let EditorError::ExternalModification(path) = error
            && let Some(tab) = self
                .sessions
                .values_mut()
                .find(|s| s.document.path() == Some(path))
        {
            tab.document.reload_conflict = Some(path.clone());
        }
        #[cfg(not(any(unix, windows)))]
        let _ = error;
    }

    #[cfg(not(any(unix, windows)))]
    pub fn save_prerequisites(&self, document: DocumentId) -> Result<Vec<DocumentId>, EditorError> {
        self.session(document)?;
        Ok(Vec::new())
    }
}

#[cfg(all(test, any(unix, windows)))]
#[path = "../../tests/unit/document/paired.rs"]
mod tests;
