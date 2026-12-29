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
    DocumentRevision, EditorCommand, EditorError, EditorSession, PrefabFieldOverride,
    PrefabLayerTarget, ScenePatch, SceneProjection, history::HistoryTransactionLink,
};
use crate::SelectionState;

mod edit;
mod gestures;
pub use edit::DocumentWorkspaceEdit;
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

/// A read-only confirmation preview. Passing it to `confirm_prefab_apply` revalidates every tab.
pub struct PrefabApplyPlan {
    workspace: DocumentRevision,
    target: PairedTransaction,
    layer_target: PrefabLayerTarget,
    edit: PrefabFieldOverride,
    revisions: BTreeMap<DocumentId, DocumentRevision>,
    updated_documents: BTreeMap<DocumentId, SceneDocument>,
}

impl PrefabApplyPlan {
    pub fn prefab_id(&self) -> AssetId {
        self.target.asset
    }

    pub fn instance(&self) -> EntityUuid {
        self.target.instance
    }

    pub fn override_path(&self) -> &PrefabOverridePath {
        &self.target.path
    }

    pub fn layer_target(&self) -> PrefabLayerTarget {
        self.layer_target
    }

    pub fn participants(&self) -> &[DocumentId] {
        &self.target.participants
    }

    pub fn updated_documents(&self) -> &BTreeMap<DocumentId, SceneDocument> {
        &self.updated_documents
    }

    pub fn source_after(&self) -> &SceneDocument {
        &self.updated_documents[&self.target.source]
    }

    pub fn scene_after(&self) -> &SceneDocument {
        &self.updated_documents[&self.target.scene]
    }
}

enum EditPublication {
    Unchanged,
    Local,
    Published,
}

impl HistoryTransactionLink {
    fn matches_boundary(&self, other: Option<&Self>) -> bool {
        other.is_some_and(|entry| {
            entry.transaction == self.transaction && entry.participants == self.participants
        })
    }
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

    pub fn open_scene(&mut self, mut session: EditorSession) -> Result<DocumentId, EditorError> {
        self.require_idle_for_edit()?;
        session.poll_gizmo_lease();
        let document = self.check_new(&session)?;
        session.document.workspace_managed = true;
        let projections = self.validate(&self.sources, &[(document, &session)], None, true)?;
        self.publish([(document, session)], projections);
        self.notify_opened(document);
        Ok(document)
    }

    pub fn open_prefab(
        &mut self,
        asset: AssetId,
        mut session: EditorSession,
    ) -> Result<DocumentId, EditorError> {
        self.require_idle_for_edit()?;
        session.poll_gizmo_lease();
        let document = self.check_new(&session)?;
        if self.sources.contains_key(&asset) {
            return Err(EditorError::PrefabAlreadyOpen(asset));
        }
        session.document.workspace_managed = true;
        session.asset_id = Some(asset);
        let mut sources = self.sources.clone();
        sources.insert(asset, document);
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
        let mut saved_changes = BTreeSet::new();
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
                if next.document.saved_scene != local.document.saved_scene {
                    saved_changes.insert(id);
                }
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
        self.publish_reloads(staged, &saved_changes)
    }

    #[cfg(any(unix, windows))]
    fn publish_reloads(
        &mut self,
        staged: BTreeMap<DocumentId, EditorSession>,
        saved_changes: &BTreeSet<DocumentId>,
    ) -> Result<bool, EditorError> {
        if staged.is_empty() {
            return Ok(false);
        }
        let replacements: Vec<_> = staged.iter().map(|(&id, session)| (id, session)).collect();
        self.validate_saved_reloads(&replacements, saved_changes)?;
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

    /// The shell supplies its active tab. A closed tab has no available actions.
    pub fn undo_status(&self, document: DocumentId) -> UndoActionStatus {
        self.history_status(document, false)
    }
    pub fn redo_status(&self, document: DocumentId) -> UndoActionStatus {
        self.history_status(document, true)
    }
    fn history_status(&self, document: DocumentId, forward: bool) -> UndoActionStatus {
        let Some(local) = self.sessions.get(&document) else {
            return UndoActionStatus::default();
        };
        let Some(index) = local.history_index(forward) else {
            return UndoActionStatus::default();
        };
        let entry = &local.history.entries[index];
        let (undo, redo) = local.history.entries.split_at(local.history.cursor);
        let steps = if forward { redo } else { undo };
        UndoActionStatus {
            available: !self.sessions.values().any(EditorSession::gesture_active)
                && entry.pair.as_ref().is_none_or(|link| {
                    self.partner_steps(document, forward, link).is_ok()
                        && !self
                            .sessions
                            .values()
                            .any(|session| session.document.has_disk_conflict())
                }),
            label: Some(entry.label().into()),
            depth: steps.iter().filter(|step| step.is_step()).count(),
        }
    }

    pub fn undo(&mut self, document: DocumentId) -> Result<bool, EditorError> {
        self.step_history(document, false)
    }

    pub fn redo(&mut self, document: DocumentId) -> Result<bool, EditorError> {
        self.step_history(document, true)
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

    /// Prepares an atomic Apply targeting the immediate mounted prefab or base variant.
    pub fn prepare_prefab_apply(
        &self,
        scene: DocumentId,
        edit: &PrefabFieldOverride,
    ) -> Result<PrefabApplyPlan, EditorError> {
        self.prepare_prefab_apply_to_layer(scene, edit, PrefabLayerTarget::Immediate)
    }

    /// Prepares an atomic N-document Apply targeting any ancestor layer (`Immediate`,
    /// `Asset(id)`, or `RootBase`), clearing shadowed overrides across intermediate `PrefabVariant`
    /// and nested `PrefabInstance` documents. Consumers may be Scenes, Prefabs, or PrefabVariants.
    pub fn prepare_prefab_apply_to_layer(
        &self,
        consumer: DocumentId,
        edit: &PrefabFieldOverride,
        layer_target: PrefabLayerTarget,
    ) -> Result<PrefabApplyPlan, EditorError> {
        // Source rollback also rebuilds consumer projections. Stage the same
        // cancellation without notifying observers or mutating live history.
        if self
            .sessions
            .values()
            .any(|s| s.abandoned_gesture().is_some())
        {
            let mut restored = Self {
                identity: self.identity,
                sessions: self
                    .sessions
                    .iter()
                    .map(|(&id, s)| (id, s.stage_edit()))
                    .collect(),
                sources: self.sources.clone(),
                pairs: self.pairs.clone(),
                #[cfg(any(unix, windows))]
                obligations: self.obligations.clone(),
                ..Self::default()
            };
            restored.require_idle_for_edit()?;
            let mut plan = restored.prepare_prefab_apply_to_layer(consumer, edit, layer_target)?;
            // The live revision will advance on actual rollback. Check this
            // token before polling, then rederive and compare the entire plan.
            plan.revisions = self.revisions();
            return Ok(plan);
        }
        self.require_idle()?;
        let consumer_session = self.session(consumer)?;
        let prepared = consumer_session.prepare_override_to_layer(edit, layer_target)?;
        let target_asset = prepared.target_asset;
        let target_source_doc = *self
            .sources
            .get(&target_asset)
            .ok_or(EditorError::MissingPrefab(target_asset))?;
        if target_source_doc == consumer {
            return Err(EditorError::StalePrefabOverride);
        }
        let target_source_session = self.session(target_source_doc)?;
        let component = prepared.path.component();
        let consumer_schema = consumer_session.registry.editable(component)?;
        if target_source_session.registry.editable(component)? != consumer_schema {
            return Err(EditorError::ReadOnlyComponent(component.clone()));
        }

        let mut updated_documents = BTreeMap::new();
        let mut participant_docs = BTreeSet::from([consumer, target_source_doc]);
        let mut intermediate_docs = Vec::new();
        for (inter_asset, _doc_id, inter_after) in prepared.intermediate_updates {
            let inter_doc = *self
                .sources
                .get(&inter_asset)
                .ok_or(EditorError::MissingPrefab(inter_asset))?;
            let inter_session = self.session(inter_doc)?;
            if inter_session.registry.editable(component)? != consumer_schema {
                return Err(EditorError::ReadOnlyComponent(component.clone()));
            }
            participant_docs.insert(inter_doc);
            intermediate_docs.push((inter_asset, inter_doc));
            updated_documents.insert(inter_doc, inter_after);
        }
        updated_documents.insert(target_source_doc, prepared.target_after);
        updated_documents.insert(consumer, prepared.consumer_after);

        let participant_sessions: Vec<&EditorSession> = participant_docs
            .iter()
            .map(|id| self.session(*id))
            .collect::<Result<_, _>>()?;
        self.check_pair_insertion(&participant_sessions)?;

        let participants: Arc<[DocumentId]> =
            participant_docs.into_iter().collect::<Vec<_>>().into();
        let plan = PrefabApplyPlan {
            workspace: self.identity,
            target: PairedTransaction {
                participants,
                scene: consumer,
                source: target_source_doc,
                asset: target_asset,
                consumer_asset: edit.prefab_id(),
                intermediate_docs,
                instance: edit.instance,
                path: prepared.path,
                target_source: prepared.target_source,
                expected: Arc::new(prepared.expected),
            },
            layer_target,
            edit: edit.clone(),
            revisions: self.revisions(),
            updated_documents,
        };
        self.stage_apply(&plan, PairedTransactionId(DocumentRevision::fresh()))?;
        self.check_baselines()?;
        Ok(plan)
    }

    pub fn confirm_prefab_apply(
        &mut self,
        plan: PrefabApplyPlan,
    ) -> Result<PairedTransactionId, EditorError> {
        let current = plan.revisions == self.revisions();
        self.poll_gizmo_lease()?;
        if plan.workspace != self.identity
            || !current
            || self.sources.get(&plan.target.asset) != Some(&plan.target.source)
        {
            return Err(EditorError::StalePrefabApplyPlan);
        }
        for &(inter_asset, inter_doc) in &plan.target.intermediate_docs {
            if self.sources.get(&inter_asset) != Some(&inter_doc) {
                return Err(EditorError::StalePrefabApplyPlan);
            }
        }
        self.require_idle()?;
        let participant_sessions: Vec<&EditorSession> = plan
            .target
            .participants
            .iter()
            .map(|id| self.session(*id))
            .collect::<Result<_, _>>()?;
        self.check_pair_insertion(&participant_sessions)?;

        let prepared = self
            .session(plan.target.scene)?
            .prepare_override_to_layer(&plan.edit, plan.layer_target)?;
        if prepared.target_after != *plan.source_after()
            || prepared.consumer_after != *plan.scene_after()
            || prepared.intermediate_updates.len() != plan.target.intermediate_docs.len()
        {
            return Err(EditorError::StalePrefabApplyPlan);
        }
        for (inter_asset, _, inter_after) in &prepared.intermediate_updates {
            let Some(&inter_doc) = self.sources.get(inter_asset) else {
                return Err(EditorError::StalePrefabApplyPlan);
            };
            if plan.updated_documents.get(&inter_doc) != Some(inter_after) {
                return Err(EditorError::StalePrefabApplyPlan);
            }
        }

        let transaction = PairedTransactionId(DocumentRevision::fresh());
        let (staged, projections) = self.stage_apply(&plan, transaction)?;
        self.check_baselines()
            .inspect_err(|error| self.note_history_conflict(error))?;
        #[cfg(any(unix, windows))]
        self.record_obligation(&plan.target);
        self.pairs.insert(transaction, plan.target);
        self.publish(staged, projections);
        self.prune_records();
        Ok(transaction)
    }

    fn stage_apply(
        &self,
        plan: &PrefabApplyPlan,
        transaction: PairedTransactionId,
    ) -> Result<(Vec<(DocumentId, EditorSession)>, Projections), EditorError> {
        let link =
            HistoryTransactionLink::new(transaction, plan.target.participants.iter().copied());
        let mut staged = Vec::with_capacity(plan.target.participants.len());
        for &document in plan.target.participants.iter() {
            let after = &plan.updated_documents[&document];
            let mut session = self.sessions[&document].stage_edit();
            let patch = ScenePatch::between(&session.document.scene, after);
            session.history.push_paired(patch, link.clone());
            session.document.scene.clone_from(after);
            session.advance_revision();
            staged.push((document, session));
        }
        let replacements: Vec<(DocumentId, &EditorSession)> =
            staged.iter().map(|(id, session)| (*id, session)).collect();
        let projections = self.validate(&self.sources, &replacements, None, true)?;
        #[cfg(any(unix, windows))]
        self.reject_save_cycles(&replacements, &plan.target)?;
        Ok((staged, projections))
    }

    pub(crate) fn review_revisions(
        &mut self,
    ) -> Result<BTreeMap<DocumentId, DocumentRevision>, EditorError> {
        self.require_idle_for_edit()?;
        Ok(self.revisions())
    }

    fn revisions(&self) -> BTreeMap<DocumentId, DocumentRevision> {
        self.sessions
            .iter()
            .map(|(&id, session)| (id, session.revision()))
            .collect()
    }

    fn check_pair_insertion(&self, participants: &[&EditorSession]) -> Result<(), EditorError> {
        for session in participants {
            let self_doc = session.document.scene.id;
            for link in session.history.pairs_discarded_by_push() {
                // Only safe to discard an earlier transaction if EVERY remaining open participant
                // of that transaction is ALSO discarding it in this exact atomic step!
                let mut blocking = None;
                for partner_doc in link.partners(self_doc) {
                    let partner_still_has_it = self.sessions.get(&partner_doc).is_some_and(|p| {
                        p.history.entries.iter().any(|entry| {
                            entry
                                .pair
                                .as_ref()
                                .is_some_and(|entry| entry.transaction == link.transaction)
                        })
                    });
                    if !partner_still_has_it {
                        continue;
                    }
                    let partner_discarding_now = participants.iter().any(|candidate| {
                        candidate.document.scene.id == partner_doc
                            && candidate
                                .history
                                .pairs_discarded_by_push()
                                .any(|other| other.transaction == link.transaction)
                    });
                    if !partner_discarding_now {
                        blocking = Some(partner_doc);
                        break;
                    }
                }
                if let Some(blocking_doc) = blocking {
                    return Err(EditorError::PairedHistoryBlocked {
                        transaction: link.transaction,
                        blocking_doc,
                        reason: PairedHistoryBlockReason::WouldDiscardPartnerBoundary,
                    });
                }
            }
        }
        Ok(())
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
        let outcome = self.stage_local_edit(document, edit, validate_consumers)?;
        if matches!(outcome, EditPublication::Local) {
            self.notify(DocumentWorkspaceChange::Edited);
        }
        Ok(!matches!(outcome, EditPublication::Unchanged))
    }

    fn stage_local_edit(
        &mut self,
        document: DocumentId,
        edit: impl FnOnce(&mut EditorSession) -> Result<bool, EditorError>,
        validate_consumers: impl FnOnce(&Self, &Projections) -> Result<(), EditorError>,
    ) -> Result<EditPublication, EditorError> {
        self.require_idle_for_edit()?;
        let local = self.session(document)?;
        let is_source = self.sources.values().any(|id| *id == document);
        if !is_source && local.history.pairs_discarded_by_push().next().is_none() {
            return Ok(if edit(self.session_mut(document)?)? {
                EditPublication::Local
            } else {
                EditPublication::Unchanged
            });
        }
        let mut staged = local.stage_edit();
        if !edit(&mut staged)? {
            return Ok(EditPublication::Unchanged);
        }
        if local
            .history
            .entries
            .iter()
            .filter_map(|entry| entry.pair.as_ref())
            .any(|link| {
                !staged.history.entries.iter().any(|entry| {
                    entry
                        .pair
                        .as_ref()
                        .is_some_and(|retained| retained.transaction == link.transaction)
                })
            })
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
        Ok(EditPublication::Published)
    }

    fn partner_steps(
        &self,
        document: DocumentId,
        forward: bool,
        link: &HistoryTransactionLink,
    ) -> Result<Vec<(&EditorSession, usize)>, EditorError> {
        let mut steps = Vec::with_capacity(link.participants.len().saturating_sub(1));
        for partner_doc in link.partners(document) {
            let blocked = |reason| EditorError::PairedHistoryBlocked {
                transaction: link.transaction,
                blocking_doc: partner_doc,
                reason,
            };
            let partner = self
                .sessions
                .get(&partner_doc)
                .ok_or_else(|| blocked(PairedHistoryBlockReason::PartnerNotOpen))?;
            if partner.gesture_active() {
                return Err(blocked(PairedHistoryBlockReason::GestureActive));
            }
            let partner_index = partner
                .history_index(forward)
                .filter(|&index| {
                    link.matches_boundary(partner.history.entries[index].pair.as_ref())
                })
                .ok_or_else(|| blocked(PairedHistoryBlockReason::CursorNotAtBoundary))?;
            steps.push((partner, partner_index));
        }
        Ok(steps)
    }

    fn step_history(&mut self, document: DocumentId, forward: bool) -> Result<bool, EditorError> {
        self.poll_gizmo_lease()?;
        let local = self.session(document)?;
        local.require_idle()?;
        let Some(index) = local.history_index(forward) else {
            return Ok(false);
        };
        let Some(link) = local.history.entries[index].pair.clone() else {
            return self.edit_local(document, |session| session.step_history(forward));
        };
        let partners = self.partner_steps(document, forward, &link)?;
        self.require_idle()?;
        let stage = |session: &EditorSession, index: usize| {
            let mut staged = session.stage_edit();
            session.history.entries[index]
                .patch()
                .apply(&mut staged.document.scene, forward);
            staged.history.cursor = index + usize::from(forward);
            staged.advance_revision();
            (staged.document.scene.id, staged)
        };
        let mut staged = Vec::with_capacity(1 + partners.len());
        staged.push(stage(local, index));
        for (partner, partner_index) in partners {
            staged.push(stage(partner, partner_index));
        }
        let replacements: Vec<(DocumentId, &EditorSession)> =
            staged.iter().map(|(id, session)| (*id, session)).collect();
        let projections = self.validate(&self.sources, &replacements, None, true)?;
        let target = &self.pairs[&link.transaction];
        if forward {
            let (_, scene) = replacements
                .iter()
                .find(|(id, _)| *id == target.scene)
                .expect("paired consumer staged");
            target.validate_redo(
                &scene.document.scene,
                &scene.registry,
                &projections[&target.scene],
            )?;
        }
        if let Err(error) = self.check_baselines() {
            self.note_history_conflict(&error);
            return Err(error);
        }
        #[cfg(any(unix, windows))]
        {
            self.reject_save_cycles(&replacements, target)?;
            let target = target.clone();
            self.record_obligation(&target);
        }
        self.publish(staged, projections);
        self.prune_records();
        Ok(true)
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

    fn prune_records(&mut self) {
        let reachable: BTreeSet<_> = self
            .sessions
            .values()
            .flat_map(|session| &session.history.entries)
            .filter_map(|entry| Some(entry.pair.as_ref()?.transaction))
            .collect();
        self.pairs.retain(|id, _| reachable.contains(id));
        #[cfg(any(unix, windows))]
        self.prune_obligations();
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

    fn check_baselines(&self) -> Result<(), EditorError> {
        #[cfg(any(unix, windows))]
        {
            let locks = super::disk::lock_documents(
                self.sessions.values().filter_map(|s| s.document.path()),
                DocumentLock::deadline(),
            )?;
            for session in self.sessions.values() {
                session.document.check_locked_baseline(&locks)?;
            }
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    pub fn save_prerequisites(&self, document: DocumentId) -> Result<Vec<DocumentId>, EditorError> {
        self.session(document)?;
        Ok(Vec::new())
    }

    /// Queries compact or opt-in field-level prefab provenance for an open document with strict
    /// pagination and wire byte-budget enforcement.
    pub fn query_prefab_provenance(
        &self,
        query: &nara_dev_protocol::editor_ipc::QueryPrefabProvenanceWire,
    ) -> Result<
        nara_dev_protocol::editor_ipc::PrefabProvenanceReplyWire,
        (nara_dev_protocol::editor_ipc::EditorIpcErrorCode, String),
    > {
        use nara_dev_protocol::editor_ipc::{
            ComponentProvenanceWire, EditorIpcErrorCode, EntityPrefabProvenanceWire,
            FieldLayerContributionWire, PrefabEdgeKindWire, PrefabGraphEdgeWire,
            PrefabProvenanceReplyWire,
        };
        use nara_scene::authoring::prefab::{
            ExpandOptions, PrefabEdgeKind, expand_prefab_variant_for_editor_with_options,
            expand_prefabs_for_editor_with_options,
        };

        let (limit, max_bytes) = query.validate_bounds().map_err(|code| {
            (
                code,
                "Invalid limit or max_bytes for prefab provenance query".to_owned(),
            )
        })?;
        let session = self.sessions.get(&query.document_id).ok_or_else(|| {
            (
                EditorIpcErrorCode::NotFound,
                format!("Document {} is not open", query.document_id),
            )
        })?;

        let owned_expanded;
        let expanded = if query.include_field_provenance {
            let mut library = session.prefabs.clone();
            for (&asset, &doc_id) in &self.sources {
                if let Some(source) = self.sessions.get(&doc_id) {
                    library.insert(asset, source.document.scene.clone());
                }
            }
            let scene = &session.document.scene;
            let options = ExpandOptions::default().with_field_provenance(true);
            if scene.variant.is_some() {
                let variant_asset = session
                    .asset_id
                    .or_else(|| {
                        self.sources
                            .iter()
                            .find(|&(_, &doc_id)| doc_id == scene.id)
                            .map(|(&asset, _)| asset)
                    })
                    .or_else(|| AssetId::try_from_uuid(scene.id.as_uuid()).ok())
                    .ok_or_else(|| {
                        (
                            EditorIpcErrorCode::Internal,
                            "invalid document UUID for variant resolution".to_owned(),
                        )
                    })?;
                owned_expanded = Some(
                    expand_prefab_variant_for_editor_with_options(
                        variant_asset,
                        scene,
                        session.registry.catalog(),
                        options,
                        |asset| {
                            library
                                .get(&asset)
                                .cloned()
                                .ok_or_else(|| format!("missing prefab {asset}"))
                        },
                    )
                    .map_err(|err| (EditorIpcErrorCode::Internal, err.to_string()))?,
                );
                owned_expanded.as_ref()
            } else if scene.entities.iter().any(|row| row.prefab.is_some()) {
                owned_expanded = Some(
                    expand_prefabs_for_editor_with_options(
                        scene,
                        session.registry.catalog(),
                        options,
                        |asset| {
                            library
                                .get(&asset)
                                .cloned()
                                .ok_or_else(|| format!("missing prefab {asset}"))
                        },
                    )
                    .map_err(|err| (EditorIpcErrorCode::Internal, err.to_string()))?,
                );
                owned_expanded.as_ref()
            } else {
                None
            }
        } else {
            session.expanded_scene()
        };

        let Some(expanded) = expanded else {
            return Ok(PrefabProvenanceReplyWire {
                document_id: query.document_id,
                prefab_chains: Vec::new(),
                entities: Vec::new(),
                total_entities: 0,
                next_cursor: None,
                truncated: false,
            });
        };

        let variant_root = session.document.scene.variant.as_ref().and_then(|_| {
            expanded
                .document
                .entities
                .iter()
                .find(|row| row.parent.is_none())
                .map(|row| row.id)
        });
        let all_ids: BTreeSet<EntityUuid> = expanded
            .provenance
            .keys()
            .chain(expanded.entity_chains.keys())
            .copied()
            .collect();
        let mut matching_ids: Vec<EntityUuid> = all_ids.into_iter().collect();
        if let Some(target_entity) = query.entity {
            matching_ids.retain(|&id| id == target_entity);
        }
        let total_entities = matching_ids.len() as u32;
        let start = (query.cursor as usize).min(matching_ids.len());

        let mut reply = PrefabProvenanceReplyWire {
            document_id: query.document_id,
            prefab_chains: Vec::new(),
            entities: Vec::new(),
            total_entities,
            next_cursor: None,
            truncated: false,
        };

        let map_kind = |kind: PrefabEdgeKind| match kind {
            PrefabEdgeKind::Variant => PrefabEdgeKindWire::Variant,
            PrefabEdgeKind::Mount => PrefabEdgeKindWire::Mount,
        };

        // Track an upper bound on serialized JSON bytes incrementally so pagination stays O(N)
        // instead of re-serializing the full reply on every entity. Only invoke exact
        // `encoded_json_bytes()` when the running bound reaches `max_bytes`.
        const CURSOR_AND_TRUNCATED_OVERHEAD: usize = 40;
        let mut running_bytes = reply
            .encoded_json_bytes()
            .saturating_add(CURSOR_AND_TRUNCATED_OVERHEAD);
        let mut next_index = start;
        for &entity_id in matching_ids[start..].iter().take(limit as usize) {
            let origin = expanded.provenance.get(&entity_id);
            let prefab_root = origin.map(|o| o.instance).or(variant_root);
            let prefab_asset = origin
                .and_then(|o| {
                    expanded
                        .mount_chain(o.instance, &o.child_path)
                        .first()
                        .map(|&(_, asset)| asset)
                })
                .or_else(|| {
                    expanded
                        .chain(entity_id)
                        .and_then(|edges| edges.first())
                        .map(|edge| edge.to)
                })
                .or_else(|| {
                    session
                        .document
                        .scene
                        .variant
                        .as_ref()
                        .map(|v| v.base_prefab)
                });
            let child_path = if let Some(origin) = origin {
                origin.child_path.clone()
            } else if Some(entity_id) == variant_root {
                Vec::new()
            } else {
                vec![entity_id]
            };

            let prev_chains_len = reply.prefab_chains.len();
            let mut added_chain_bytes = 0usize;
            let prefab_chain_id = expanded.chain(entity_id).map(|edges| {
                let wire_edges: Vec<PrefabGraphEdgeWire> = edges
                    .iter()
                    .map(|e| PrefabGraphEdgeWire {
                        from: e.from,
                        to: e.to,
                        kind: map_kind(e.kind),
                    })
                    .collect();
                if let Some(pos) = reply
                    .prefab_chains
                    .iter()
                    .position(|existing| existing == &wire_edges)
                {
                    pos as u32
                } else {
                    let encoded_len =
                        PrefabProvenanceReplyWire::encoded_chain_json_bytes(&wire_edges);
                    added_chain_bytes = if prev_chains_len == 0 {
                        encoded_len.saturating_add(20)
                    } else {
                        encoded_len.saturating_add(1)
                    };
                    let id = reply.prefab_chains.len() as u32;
                    reply.prefab_chains.push(wire_edges);
                    id
                }
            });

            let mut field_provenance = BTreeMap::new();
            if query.include_field_provenance
                && let Some(components) = expanded.entity_field_provenance(entity_id)
            {
                for (comp_id, prov) in components {
                    if let Some(filter) = &query.component
                        && comp_id.as_str() != filter.as_str()
                    {
                        continue;
                    }
                    let fields = prov
                        .fields
                        .iter()
                        .map(|(field_key, contribs)| {
                            (
                                field_key.clone(),
                                contribs
                                    .iter()
                                    .map(|c| FieldLayerContributionWire {
                                        asset: c.asset,
                                        kind: map_kind(c.kind),
                                        address: c.address.clone(),
                                        overridden: c.overridden,
                                    })
                                    .collect(),
                            )
                        })
                        .collect();
                    field_provenance.insert(
                        comp_id.as_str().to_owned(),
                        ComponentProvenanceWire { fields },
                    );
                }
            }

            let entry = EntityPrefabProvenanceWire {
                entity: entity_id,
                prefab_root,
                prefab_asset,
                child_path,
                prefab_chain_id,
                override_count: expanded.override_count(entity_id),
                field_provenance,
            };
            let entry_bytes = entry.encoded_json_bytes().saturating_add(1);
            reply.entities.push(entry);
            let remaining_after = next_index + 1 < matching_ids.len();
            reply.next_cursor = remaining_after.then_some((next_index + 1) as u32);
            reply.truncated = remaining_after;

            let candidate_bytes = running_bytes
                .saturating_add(added_chain_bytes)
                .saturating_add(entry_bytes);
            if candidate_bytes > max_bytes as usize {
                let exact = reply.encoded_json_bytes();
                if exact > max_bytes as usize {
                    reply.entities.pop();
                    reply.prefab_chains.truncate(prev_chains_len);
                    if reply.entities.is_empty() {
                        return Err((
                            EditorIpcErrorCode::PayloadTooLarge,
                            format!(
                                "Single provenance record exceeds max_bytes={max_bytes}; narrow by entity/component or increase max_bytes"
                            ),
                        ));
                    }
                    reply.next_cursor = Some(next_index as u32);
                    reply.truncated = true;
                    break;
                }
                running_bytes = exact.saturating_add(CURSOR_AND_TRUNCATED_OVERHEAD);
            } else {
                running_bytes = candidate_bytes;
            }
            next_index += 1;
        }
        Ok(reply)
    }
}

#[cfg(all(test, any(unix, windows)))]
#[path = "../../tests/unit/document/paired.rs"]
mod tests;
