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
    DocumentRevision, EditorCommand, EditorError, EditorSession, PrefabFieldOverride, ScenePatch,
    SceneProjection, history::HistoryPair,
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

/// Workspace-local identity shared by the two history entries of one prefab apply.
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
struct ApplyTarget {
    scene: DocumentId,
    source: DocumentId,
    asset: AssetId,
    instance: EntityUuid,
    path: PrefabOverridePath,
    target_source: Vec<(AssetId, DocumentId, EntityUuid)>,
    expected: Arc<ComponentValue>,
}

/// A read-only confirmation preview. Passing it to `confirm_prefab_apply` revalidates every tab.
pub struct PrefabApplyPlan {
    workspace: DocumentRevision,
    target: ApplyTarget,
    edit: PrefabFieldOverride,
    revisions: BTreeMap<DocumentId, DocumentRevision>,
    source_after: SceneDocument,
    scene_after: SceneDocument,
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

    pub fn source_after(&self) -> &SceneDocument {
        &self.source_after
    }

    pub fn scene_after(&self) -> &SceneDocument {
        &self.scene_after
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
    pairs: BTreeMap<PairedTransactionId, ApplyTarget>,
    observer: Option<Box<dyn DocumentWorkspaceObserver>>,
    clipboard: super::EditorClipboard,
    #[cfg(any(unix, windows))]
    obligations: BTreeMap<(DocumentId, EntityUuid, PrefabOverridePath), ApplyTarget>,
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
        let document = self.check_new(&session)?;
        if self.sources.contains_key(&asset) {
            return Err(EditorError::PrefabAlreadyOpen(asset));
        }
        session.document.workspace_managed = true;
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
        if let Some(pair) = session.history.entries.iter().find_map(|entry| entry.pair) {
            return Err(EditorError::PairedHistoryBlocked {
                transaction: pair.transaction,
                blocking_doc: pair.partner,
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

    fn session_mut(&mut self, document: DocumentId) -> Result<&mut EditorSession, EditorError> {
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
        if !roots.is_empty() {
            self.notify(DocumentWorkspaceChange::Edited);
        }
        Ok(roots)
    }

    #[cfg(any(unix, windows))]
    pub fn enable_autosave(
        &mut self,
        document: DocumentId,
        root: &std::path::Path,
    ) -> Result<(), EditorError> {
        self.session_mut(document)?.enable_autosave(root)
    }

    #[cfg(any(unix, windows))]
    pub fn restore_autosave_recovery(
        &mut self,
        document: DocumentId,
        project: &crate::EditorProject,
    ) -> Result<bool, EditorError> {
        let changed = self.edit_local(document, |session| {
            session.restore_autosave_with(Some(project))
        })?;
        if changed {
            self.notify(DocumentWorkspaceChange::Edited);
        }
        Ok(changed)
    }

    #[cfg(any(unix, windows))]
    pub fn discard_autosave_recovery(&mut self, document: DocumentId) -> Result<(), EditorError> {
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
        let changed = self.edit_local_validated(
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
        )?;
        if changed {
            self.notify(DocumentWorkspaceChange::Edited);
        }
        Ok(changed)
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
            available: self.require_idle().is_ok()
                && entry.pair.is_none_or(|pair| {
                    self.partner_step(document, forward, pair).is_ok()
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
        let changed = self.step_history(document, false)?;
        if changed {
            self.notify(DocumentWorkspaceChange::Edited);
        }
        Ok(changed)
    }

    pub fn redo(&mut self, document: DocumentId) -> Result<bool, EditorError> {
        let changed = self.step_history(document, true)?;
        if changed {
            self.notify(DocumentWorkspaceChange::Edited);
        }
        Ok(changed)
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
            .any(|target| target.scene == document || target.source == document)
        {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        let projections = self.validate(&self.sources, &[], Some(document), true)?;
        #[cfg(any(unix, windows))]
        self.session(document)?.clear_clean_autosave()?;
        #[cfg(any(unix, windows))]
        self.pending_saves.remove(&document);
        self.sessions.remove(&document);
        self.notify(DocumentWorkspaceChange::Closed(document));
        self.sources.retain(|_, id| *id != document);
        self.publish([], projections);
        Ok(())
    }

    fn check_has_no_pair(&self, document: DocumentId) -> Result<(), EditorError> {
        if let Some(pair) = self
            .session(document)?
            .history
            .entries
            .iter()
            .find_map(|entry| entry.pair)
        {
            return Err(EditorError::PairedHistoryBlocked {
                transaction: pair.transaction,
                blocking_doc: pair.partner,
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

    pub fn prepare_prefab_apply(
        &self,
        scene: DocumentId,
        edit: &PrefabFieldOverride,
    ) -> Result<PrefabApplyPlan, EditorError> {
        let asset = edit.prefab_id();
        let source = *self
            .sources
            .get(&asset)
            .ok_or(EditorError::MissingPrefab(asset))?;
        let scene_session = self.session(scene)?;
        if self.sources.values().any(|source| *source == scene) {
            return Err(EditorError::StalePrefabOverride);
        }
        let source_session = self.session(source)?;
        self.require_idle()?;
        self.check_pair_insertion(&[source_session, scene_session])?;
        let prepared = scene_session.prepare_override(edit)?;
        let component = prepared.path.component();
        if source_session.registry.editable(component)?
            != scene_session.registry.editable(component)?
        {
            return Err(EditorError::ReadOnlyComponent(component.clone()));
        }
        let expanded = scene_session
            .expanded_scene()
            .ok_or(EditorError::StalePrefabOverride)?;
        let target_source = super::prefabs::override_source_path(
            expanded,
            &scene_session.prefabs,
            edit.instance,
            asset,
            &prepared.path,
        )?;
        let expected = super::prefabs::applied_value(expanded, edit.instance, &prepared.path)?;
        let plan = PrefabApplyPlan {
            workspace: self.identity,
            target: ApplyTarget {
                scene,
                source,
                asset,
                instance: edit.instance,
                path: prepared.path,
                target_source,
                expected: Arc::new(expected),
            },
            edit: edit.clone(),
            revisions: self.revisions(),
            source_after: prepared.upstream,
            scene_after: prepared.scene,
        };
        self.stage_apply(&plan, PairedTransactionId(DocumentRevision::fresh()))?;
        self.check_baselines()?;
        Ok(plan)
    }

    pub fn confirm_prefab_apply(
        &mut self,
        plan: PrefabApplyPlan,
    ) -> Result<PairedTransactionId, EditorError> {
        if plan.workspace != self.identity
            || plan.revisions != self.revisions()
            || self.sources.get(&plan.target.asset) != Some(&plan.target.source)
            || self.sources.values().any(|id| *id == plan.target.scene)
        {
            return Err(EditorError::StalePrefabApplyPlan);
        }
        let ApplyTarget { scene, source, .. } = plan.target;
        self.require_idle_for_edit()?;
        self.check_pair_insertion(&[self.session(source)?, self.session(scene)?])?;
        let prepared = self.session(scene)?.prepare_override(&plan.edit)?;
        if prepared.upstream != plan.source_after || prepared.scene != plan.scene_after {
            return Err(EditorError::StalePrefabApplyPlan);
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
    ) -> Result<([(DocumentId, EditorSession); 2], Projections), EditorError> {
        let ApplyTarget { source, scene, .. } = plan.target;
        let stage = |document, partner, after: &SceneDocument| {
            let mut session = self.sessions[&document].stage_edit();
            let patch = ScenePatch::between(&session.document.scene, after);
            session.history.push_paired(
                patch,
                HistoryPair {
                    transaction,
                    partner,
                },
            );
            session.document.scene.clone_from(after);
            session.advance_revision();
            (document, session)
        };
        let staged = [
            stage(source, scene, &plan.source_after),
            stage(scene, source, &plan.scene_after),
        ];
        let replacements = staged.each_ref().map(|(id, session)| (*id, session));
        let projections = self.validate(&self.sources, &replacements, None, true)?;
        #[cfg(any(unix, windows))]
        self.reject_save_cycles(&replacements, &plan.target)?;
        Ok((staged, projections))
    }

    fn revisions(&self) -> BTreeMap<DocumentId, DocumentRevision> {
        self.sessions
            .iter()
            .map(|(&id, session)| (id, session.revision()))
            .collect()
    }

    fn check_pair_insertion(&self, participants: &[&EditorSession]) -> Result<(), EditorError> {
        for session in participants {
            for pair in session.history.pairs_discarded_by_push() {
                let removed_together = participants.iter().any(|partner| {
                    partner.document.scene.id == pair.partner
                        && partner
                            .history
                            .pairs_discarded_by_push()
                            .any(|other| other.transaction == pair.transaction)
                });
                if removed_together {
                    continue;
                }
                if self.sessions.get(&pair.partner).is_some_and(|partner| {
                    partner.history.entries.iter().any(|entry| {
                        entry
                            .pair
                            .is_some_and(|entry| entry.transaction == pair.transaction)
                    })
                }) {
                    return Err(EditorError::PairedHistoryBlocked {
                        transaction: pair.transaction,
                        blocking_doc: pair.partner,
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
        self.require_idle_for_edit()?;
        let local = self.session(document)?;
        let is_source = self.sources.values().any(|id| *id == document);
        if !is_source && local.history.pairs_discarded_by_push().next().is_none() {
            return edit(self.session_mut(document)?);
        }
        let mut staged = local.stage_edit();
        if !edit(&mut staged)? {
            return Ok(false);
        }
        if local
            .history
            .entries
            .iter()
            .filter_map(|entry| entry.pair)
            .any(|pair| {
                !staged.history.entries.iter().any(|entry| {
                    entry
                        .pair
                        .is_some_and(|retained| retained.transaction == pair.transaction)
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
        Ok(true)
    }

    fn partner_step(
        &self,
        document: DocumentId,
        forward: bool,
        pair: HistoryPair,
    ) -> Result<(&EditorSession, usize), EditorError> {
        let blocked = |reason| EditorError::PairedHistoryBlocked {
            transaction: pair.transaction,
            blocking_doc: pair.partner,
            reason,
        };
        let partner = self
            .sessions
            .get(&pair.partner)
            .ok_or_else(|| blocked(PairedHistoryBlockReason::PartnerNotOpen))?;
        if partner.gesture_active() {
            return Err(blocked(PairedHistoryBlockReason::GestureActive));
        }
        let partner_index = partner
            .history_index(forward)
            .filter(|&index| {
                partner.history.entries[index].pair.is_some_and(|entry| {
                    entry.transaction == pair.transaction && entry.partner == document
                })
            })
            .ok_or_else(|| blocked(PairedHistoryBlockReason::CursorNotAtBoundary))?;
        Ok((partner, partner_index))
    }

    fn step_history(&mut self, document: DocumentId, forward: bool) -> Result<bool, EditorError> {
        self.poll_gizmo_lease()?;
        let local = self.session(document)?;
        local.require_idle()?;
        let Some(index) = local.history_index(forward) else {
            return Ok(false);
        };
        let Some(pair) = local.history.entries[index].pair else {
            return self.edit_local(document, |session| session.step_history(forward));
        };
        let (partner, partner_index) = self.partner_step(document, forward, pair)?;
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
        let staged = [stage(local, index), stage(partner, partner_index)];
        let replacements = staged.each_ref().map(|(id, session)| (*id, session));
        let projections = self.validate(&self.sources, &replacements, None, true)?;
        let target = &self.pairs[&pair.transaction];
        if forward {
            let (_, scene) = replacements
                .iter()
                .find(|(id, _)| *id == target.scene)
                .expect("paired scene staged");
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
            .filter_map(|entry| Some(entry.pair?.transaction))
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
}

#[cfg(all(test, any(unix, windows)))]
#[path = "../../tests/unit/document/paired.rs"]
mod tests;
