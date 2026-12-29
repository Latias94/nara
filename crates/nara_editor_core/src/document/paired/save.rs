use std::path::Path;

use nara_scene::authoring::prefab::ExpandedScene;

use super::*;
use crate::document::{
    disk::{DiskReload, StagedDocument, same_target_path},
    journal::{Journal, SaveRecoveryReport},
    prefabs, row_index,
};

type AssetHint<'a> = &'a dyn Fn(AssetId) -> Option<nara_core::vfs::VfsPath>;
type Sessions<'a> = BTreeMap<DocumentId, &'a EditorSession>;
type Obligations = BTreeMap<(DocumentId, EntityUuid, PrefabOverridePath), PairedTransaction>;

#[derive(Debug, PartialEq, Eq)]
pub struct SavePlan {
    pub order: Vec<DocumentId>,
}

/// Disk writes, pending work and semantic failures are independent outcomes.
#[derive(Debug, Default)]
pub struct WorkspaceSaveSummary {
    pub saved_documents: Vec<DocumentId>,
    pub asset_paths_changed: bool,
    pub dirty_untitled: usize,
    pub pending_drafts: usize,
    pub cook_diagnostics: Vec<(DocumentId, crate::CookDiagnostic)>,
    pub warnings: Vec<String>,
    pub failures: Vec<WorkspaceSaveError>,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceSaveError {
    #[error("Paired save recovery failed: {0}")]
    Journal(#[from] std::io::Error),
    #[error("Could not plan document writes · {0}")]
    Plan(#[from] EditorError),
    #[error("Cannot resolve document {0} · {1}")]
    Resolve(DocumentId, #[source] Box<crate::ProjectError>),
    #[error("Cannot save document {0} · {1}")]
    Write(DocumentId, #[source] Box<EditorError>),
    #[error("Cannot validate saved document {0} · {1}")]
    Validate(DocumentId, #[source] Box<EditorError>),
}

#[derive(Debug, PartialEq, Eq)]
pub struct CloseRequirements {
    pub dirty_documents: Vec<DocumentId>,
    pub untitled_documents: Vec<DocumentId>,
    pub pending_drafts: usize,
    pub prefab_save_order: Vec<DocumentId>,
}

impl CloseRequirements {
    pub fn is_clean(&self) -> bool {
        self.pending_drafts == 0
            && self.dirty_documents.is_empty()
            && self.untitled_documents.is_empty()
            && self.prefab_save_order.is_empty()
    }
}

struct PreparedPublication {
    session: EditorSession,
    projections: Projections,
    destination: DocumentLock,
    // A journal owns the whole set for multi-document transactions.
    local_locks: Option<crate::document::lock::DocumentLockSet>,
}

impl DocumentWorkspace {
    // Keep the journal and document locks until every affected baseline is readable.
    // Local edits made since an interrupted save must remain dirty.
    fn recover_project_save(
        &mut self,
        journal: &Journal,
        project: &crate::EditorProject,
        warnings: &mut Vec<String>,
    ) -> std::io::Result<Vec<DocumentId>> {
        let mut committed = Vec::new();
        let (_, warning) =
            journal.recover(project.asset_directory(), |report, transaction_id| {
                let paths = match report {
                    SaveRecoveryReport::Clean => return Ok(()),
                    SaveRecoveryReport::Committed(paths)
                    | SaveRecoveryReport::RolledBack(paths) => paths,
                };
                let mut updates = Vec::new();
                let mut staged = BTreeMap::new();
                let mut saved_changes = BTreeSet::new();
                for path in paths {
                    let Some((&id, session)) = self.sessions.iter().find(|(_, s)| {
                        s.document.path().is_some_and(|p| same_target_path(p, path))
                    }) else {
                        continue;
                    };
                    let disk = crate::document::disk::open_document(
                        path,
                        session.registry.catalog().components(),
                    )
                    .map_err(std::io::Error::other)?;
                    if disk.scene.id != id {
                        return Err(std::io::Error::other(EditorError::ReloadedDocumentId));
                    }
                    if transaction_id.is_some_and(|tx| self.pending_saves.get(&id) == Some(&tx)) {
                        updates.push((id, disk));
                        continue;
                    }
                    // Recovery already holds the document locks. Stage external changes
                    // together, keeping the original baseline on conflicting dirty tabs.
                    let (reload, conflict) = match session.plan_disk_reload(disk, false) {
                        Ok(reload) => (reload, None),
                        Err(EditorError::ExternalModification(path)) => {
                            (DiskReload::Unchanged, Some(path))
                        }
                        Err(error) => return Err(std::io::Error::other(error)),
                    };
                    if let Some(next) = session
                        .stage_reload(reload, conflict)
                        .map_err(std::io::Error::other)?
                    {
                        if next.document.saved_scene != session.document.saved_scene {
                            saved_changes.insert(id);
                        }
                        staged.insert(id, next);
                    }
                }
                self.publish_reloads(staged, &saved_changes)
                    .map_err(std::io::Error::other)?;
                for (id, disk) in updates {
                    let session = self.sessions.get_mut(&id).expect("open document");
                    if matches!(report, SaveRecoveryReport::Committed(_)) {
                        session.save_warning = None;
                        session.durability_pending = false;
                        committed.push(id);
                        session.refresh_asset_hints(|asset| project.asset_hint(asset));
                        session.saved_revision = (session.document.scene == disk.scene)
                            .then(|| session.history.revision());
                    } else if session.document.baseline_hash != disk.baseline_hash {
                        // A previous directory barrier failed after this tab had
                        // adopted the new baseline. Recovery restored older bytes.
                        session.save_warning = None;
                        session.durability_pending = false;
                        session.saved_revision = (session.document.scene == disk.scene)
                            .then(|| session.history.revision());
                    }
                    DiskReload::Adopt(Box::new(disk)).publish(&mut session.document);
                    session.document.reload_conflict = None;
                    if !session.is_dirty() && matches!(report, SaveRecoveryReport::Committed(_)) {
                        session.finish_saved_autosave();
                    }
                }
                self.prune_obligations();
                Ok(())
            })?;
        warnings.extend(warning);
        self.pending_saves.clear();
        Ok(committed)
    }

    /// Resolve all named destinations before writing in dependency order. Stop on
    /// the first failure so a dependent cannot be saved ahead of its prerequisite.
    pub fn save_path_backed(
        &mut self,
        project: &mut crate::EditorProject,
        asset_for: impl Fn(DocumentId) -> Option<AssetId>,
        pending_drafts: usize,
    ) -> WorkspaceSaveSummary {
        self.save_selected(project, asset_for, pending_drafts, None)
    }

    /// Save a single tab (subject to prefab prerequisites) or all named tabs.
    pub fn save_selected(
        &mut self,
        project: &mut crate::EditorProject,
        asset_for: impl Fn(DocumentId) -> Option<AssetId>,
        pending_drafts: usize,
        active: Option<DocumentId>,
    ) -> WorkspaceSaveSummary {
        let mut saved = Vec::new();
        let mut moved = false;
        let mut warnings = Vec::new();
        let result = (|| -> Result<(), WorkspaceSaveError> {
            self.require_idle_for_edit()?;
            let mut journal = Journal::for_project(project)?;
            saved = self.recover_project_save(&journal, project, &mut warnings)?;
            // A clean tab can still owe a directory sync. A retry verifies
            // its published identity under lock without rewriting the scene.
            for (&id, session) in &mut self.sessions {
                if session.durability_pending
                    && !session.is_dirty()
                    && active.is_none_or(|tab| tab == id)
                {
                    session
                        .retry_durability(journal.deadline)
                        .map_err(|error| WorkspaceSaveError::Write(id, Box::new(error)))?;
                    warnings.extend(session.last_save_warning().map(str::to_owned));
                }
            }
            let mut paths = Vec::new();
            let order = if let Some(id) = active {
                let session = self.session(id)?;
                if session.is_dirty() && session.document.path().is_some() {
                    vec![id]
                } else {
                    Vec::new()
                }
            } else {
                self.prepare_save_path_backed()?.order
            };
            for id in order {
                let asset = asset_for(id)
                    .ok_or_else(|| WorkspaceSaveError::Write(id, Box::new(EditorError::NoPath)))?;
                let previous = project.asset_hint(asset);
                let path = project
                    .document_save_path(asset, id)
                    .map_err(|e| WorkspaceSaveError::Resolve(id, Box::new(e)))?;
                moved |= project.asset_hint(asset) != previous;
                paths.push((id, path));
            }
            let count = paths.len();
            let transaction = if count > 1 {
                // Admission can change after each write. Lock every open baseline
                // once in canonical order, including moved source paths.
                journal.locks = Some(crate::document::disk::lock_documents(
                    paths
                        .iter()
                        .map(|(_, p)| p.as_path())
                        .chain(self.sessions.values().filter_map(|s| s.document.path())),
                    journal.deadline,
                )?);
                journal.prepare(project, self, &paths)?;
                let sessions = self
                    .sessions
                    .iter()
                    .map(|(&id, session)| (id, session.stage_edit()))
                    .collect();
                Some((sessions, self.obligations.clone()))
            } else {
                None
            };
            let mut written = Vec::new();
            let mut phases = Vec::new();
            for (id, path) in paths {
                let staged = journal.take_staged(id);
                match self.save_staged_with_hints(
                    id,
                    &path,
                    Some(&|asset| project.asset_hint(asset)),
                    staged,
                    journal.deadline,
                    journal.locks.as_ref(),
                ) {
                    Ok(Some(phase)) => phases.push((id, phase)),
                    Ok(None) => {}
                    Err(error) => {
                        if let Some((sessions, obligations)) = transaction {
                            self.sessions = sessions;
                            self.obligations = obligations;
                            let recovered =
                                self.recover_project_save(&journal, project, &mut warnings)?;
                            if !recovered.is_empty() {
                                saved.extend(recovered);
                                return Ok(());
                            }
                            self.note_history_conflict(&error);
                        }
                        return Err(WorkspaceSaveError::Write(id, Box::new(error)));
                    }
                }
                written.push(id);
            }
            if transaction.is_some() {
                journal.commit(self, phases, count, &mut warnings)?;
            }
            saved.retain(|id| !written.contains(id));
            saved.extend(written);
            Ok(())
        })();
        let mut summary = self.save_summary(project, saved, pending_drafts);
        summary.warnings.extend(warnings);
        summary.asset_paths_changed = moved;
        summary.failures.extend(result.err());
        summary
    }

    /// Inspect the final saved prefab graph, even if a later write in the plan failed.
    fn save_summary(
        &self,
        project: &crate::EditorProject,
        saved_documents: Vec<DocumentId>,
        pending_drafts: usize,
    ) -> WorkspaceSaveSummary {
        let mut summary = WorkspaceSaveSummary {
            saved_documents,
            pending_drafts,
            dirty_untitled: self
                .sessions
                .values()
                .filter(|s| s.is_dirty() && s.document.path().is_none())
                .count(),
            ..Default::default()
        };
        let changed: BTreeSet<_> = self
            .sources
            .iter()
            .filter_map(|(asset, id)| summary.saved_documents.contains(id).then_some(*asset))
            .collect();
        let open: BTreeMap<_, _> = self
            .sources
            .iter()
            .filter_map(|(&asset, id)| {
                Some((asset, self.sessions[id].document.saved_scene.as_deref()?))
            })
            .collect();
        for (&id, session) in &self.sessions {
            let saved = session.document.saved_scene.as_deref();
            let source = saved.unwrap_or(&session.document.scene);
            let written = summary.saved_documents.contains(&id);
            if written && let Some(warning) = session.last_save_warning() {
                summary.warnings.push(warning.to_owned());
            }
            if !written && changed.is_empty() && pending_drafts == 0 {
                continue;
            }
            let mut library = session.prefabs.clone();
            for (&asset, &doc) in &open {
                library.insert(asset, doc.clone());
            }
            let deps = dependencies(source, [&library, &library]);
            if pending_drafts > 0 && deps.iter().any(|a| !open.contains_key(a)) {
                let disk = project.reload_workspace_prefabs(
                    [source],
                    session.registry.catalog().components(),
                    &open,
                );
                if !disk.is_ok_and(|fresh| {
                    fresh
                        .iter()
                        .all(|(asset, doc)| library.get(asset) == Some(doc))
                }) {
                    summary.warnings.push(format!(
                        "{id} · Unopened prefab dependencies changed on disk or could not be read. \
                         Drafts deferred reload. Cook diagnostics may be stale."
                    ));
                }
            }
            if !written && deps.is_disjoint(&changed) {
                continue;
            }
            let result = (|| -> Result<(), EditorError> {
                let expanded = prefabs::expand(source, &library, &session.registry)?;
                let document = expanded.as_ref().map_or(source, |scene| &scene.document);
                let ids: BTreeSet<_> = document.entities.iter().map(|r| r.id).collect();
                summary.cook_diagnostics.extend(
                    document
                        .entities
                        .iter()
                        .flat_map(|row| {
                            crate::CookDiagnostic::for_entity(row, &session.registry, |target| {
                                ids.contains(target)
                            })
                            .into_iter()
                            .chain(project.product_diagnostics(row))
                        })
                        .map(|d| (id, d)),
                );
                Ok(())
            })();
            if let Err(error) = result {
                summary
                    .failures
                    .push(WorkspaceSaveError::Validate(id, Box::new(error)));
            }
        }
        summary
    }

    pub fn prepare_save_all(&self) -> Result<SavePlan, EditorError> {
        self.plan_save_all(|_| true)
    }

    /// Plans disk-backed writes in dependency order while leaving untitled scenes for Save As.
    pub fn prepare_save_path_backed(&self) -> Result<SavePlan, EditorError> {
        self.plan_save_all(|session| session.document.path().is_some())
    }

    fn plan_save_all(
        &self,
        include: impl Fn(&EditorSession) -> bool,
    ) -> Result<SavePlan, EditorError> {
        self.with_planning_state(|state| state.plan(include))
    }

    // Inspect the same cut a mutable save/close would see after cancellation.
    // SaveState overlays open prefab sources on each consumer's library.
    fn with_planning_state<T>(
        &self,
        plan: impl FnOnce(&SaveState<'_>) -> Result<T, EditorError>,
    ) -> Result<T, EditorError> {
        let mut restored = Vec::new();
        for (&id, session) in &self.sessions {
            if let Some(owner) = session.abandoned_gesture() {
                let mut baseline = session.stage_edit();
                baseline.cancel_gesture(&owner);
                restored.push((id, baseline));
            } else {
                session.require_idle()?;
            }
        }
        let mut state = self.save_state();
        state
            .sessions
            .extend(restored.iter().map(|(id, session)| (*id, session)));
        plan(&state)
    }

    pub fn prepare_close(&self, pending_drafts: usize) -> Result<CloseRequirements, EditorError> {
        self.with_planning_state(|state| {
            let mut requirements = CloseRequirements {
                pending_drafts,
                dirty_documents: Vec::new(),
                untitled_documents: Vec::new(),
                prefab_save_order: state.plan(|_| true)?.order,
            };
            for (&id, session) in &state.sessions {
                if session.is_dirty() {
                    requirements.dirty_documents.push(id);
                    if session.document.path().is_none() {
                        requirements.untitled_documents.push(id);
                    }
                }
            }
            Ok(requirements)
        })
    }

    pub fn save_with_hints(
        &mut self,
        id: DocumentId,
        path: &Path,
        hint: impl Fn(AssetId) -> Option<nara_core::vfs::VfsPath>,
    ) -> Result<(), EditorError> {
        self.save_path(id, path, Some(&hint))
    }

    fn save_path(
        &mut self,
        id: DocumentId,
        path: &Path,
        hint: Option<AssetHint<'_>>,
    ) -> Result<(), EditorError> {
        self.require_idle_for_edit()?;
        let journal = Journal::guard_path(path)?;
        self.save_staged_with_hints(
            id,
            path,
            hint,
            None,
            journal
                .as_ref()
                .map_or_else(DocumentLock::deadline, |j| j.deadline),
            None,
        )
        .map(drop)
    }

    fn save_staged_with_hints(
        &mut self,
        id: DocumentId,
        path: &Path,
        hint: Option<AssetHint<'_>>,
        staged: Option<StagedDocument>,
        deadline: std::time::Instant,
        transaction_locks: Option<&crate::document::lock::DocumentLockSet>,
    ) -> Result<Option<crate::document::disk::Renamed>, EditorError> {
        self.require_idle_for_edit()?;
        let mut next = self.session(id)?.stage_edit();
        if let Some(hint) = hint {
            next.refresh_asset_hints(hint);
        }
        let changed = next.revision() != self.session(id)?.revision();
        let mut prepared = self.prepare_publication(id, next, path, deadline, transaction_locks)?;
        let publication = prepared
            .session
            .save_as_admitted(path, staged, &prepared.destination)
            .inspect_err(|error| self.note_history_conflict(error))?;
        if changed {
            self.publish([(id, prepared.session)], prepared.projections);
        } else {
            self.sessions.insert(id, prepared.session);
        }
        self.prune_obligations();
        Ok(publication)
    }

    // Admission and publication use the same effective sessions and the same
    // ordered lock set. A copy has no unchanged mounts, but the original disk
    // baseline still participates in the compare-and-swap preflight.
    fn prepare_publication(
        &mut self,
        original: DocumentId,
        mut next: EditorSession,
        path: &Path,
        deadline: std::time::Instant,
        transaction_locks: Option<&crate::document::lock::DocumentLockSet>,
    ) -> Result<PreparedPublication, EditorError> {
        let id = next.document.scene.id;
        let copy = id != original;
        let moved = self
            .session(original)?
            .document
            .path()
            .is_some_and(|current| !same_target_path(current, path));
        if (copy || moved)
            && (self.sources.values().any(|&source| source == original)
                || self
                    .pairs
                    .values()
                    .chain(self.obligations.values())
                    .any(|target| target.participants.contains(&original)))
        {
            return Err(EditorError::PairedSavePathChanged(original));
        }
        if copy {
            next.document.saved_scene = None;
        }
        let replacements = [(id, &next)];
        let mut sessions = self.save_sessions(&replacements);
        if copy {
            sessions.remove(&original);
        }
        let state = SaveState {
            sessions,
            sources: &self.sources,
            obligations: &self.obligations,
        };
        let mut checked = state.admit(id)?;
        checked.remove(&id);
        if moved || copy {
            checked.insert(original);
        }
        // An in-place save does not introduce a new history. Replaying it
        // here can incorrectly block saving a source ahead of its consumers.
        let histories = copy
            || next.document.path().is_none()
            || next.revision() != self.session(original)?.revision();
        let projections = self.validate(
            &self.sources,
            &replacements,
            copy.then_some(original),
            histories,
        )?;
        let local = if transaction_locks.is_none() {
            let baselines = checked
                .iter()
                .filter_map(|id| self.sessions.get(id)?.document.path());
            Some(crate::document::disk::lock_documents(
                baselines.chain([path]),
                deadline,
            )?)
        } else {
            None
        };
        let locks = transaction_locks
            .or(local.as_ref())
            .ok_or(EditorError::NoPath)?;
        for baseline in checked {
            self.session(baseline)?
                .document
                .check_locked_baseline(locks)
                .inspect_err(|error| self.note_history_conflict(error))?;
        }
        Ok(PreparedPublication {
            session: next,
            projections,
            destination: locks.get(path).ok_or(EditorError::NoPath)?.clone(),
            local_locks: local,
        })
    }

    fn save_sessions<'a>(
        &'a self,
        replacements: &[(DocumentId, &'a EditorSession)],
    ) -> Sessions<'a> {
        let mut sessions: Sessions<'_> = self
            .sessions
            .iter()
            .map(|(&id, session)| (id, session))
            .collect();
        sessions.extend(replacements.iter().copied());
        sessions
    }

    pub(super) fn record_obligation(&mut self, target: &PairedTransaction) {
        self.obligations
            .insert(obligation_key(target), target.clone());
    }

    pub(super) fn prune_obligations(&mut self) {
        let state = self.save_state();
        let settled: Vec<_> = self
            .obligations
            .iter()
            .filter_map(|(key, target)| {
                let scene = state.sessions.get(&target.scene)?;
                let (working, saved) = state.libraries(scene);
                let mut restored = working.clone();
                // Every upstream participant (target source + modified intermediates) must have a
                // saved baseline matching the effective intended value before settling.
                let upstream_assets: Vec<(AssetId, DocumentId)> =
                    std::iter::once((target.asset, target.source))
                        .chain(target.intermediate_docs.iter().copied())
                        .collect();
                for &(asset, doc_id) in &upstream_assets {
                    let saved_doc = state
                        .sessions
                        .get(&doc_id)?
                        .document
                        .saved_scene
                        .as_deref()?;
                    restored.insert(asset, saved_doc.clone());
                }
                let intended = field_value(scene, &scene.document.scene, &working, target).ok()?;
                if field_value(scene, &scene.document.scene, &restored, target).ok()? != intended {
                    return None;
                }
                if let Some(saved_scene) = &scene.document.saved_scene {
                    let mut candidate = saved.clone();
                    for &(asset, _) in &upstream_assets {
                        substitute(&mut candidate, &working, asset);
                    }
                    let before = field_value(scene, saved_scene, &saved, target).ok()?;
                    let after = field_value(scene, saved_scene, &candidate, target).ok()?;
                    if before != after && after != intended {
                        return None;
                    }
                }
                Some(key.clone())
            })
            .collect();
        for key in settled {
            self.obligations.remove(&key);
        }
    }

    pub(super) fn validate_saved_reloads(
        &self,
        replacements: &[(DocumentId, &EditorSession)],
        changed: &BTreeSet<DocumentId>,
    ) -> Result<(), EditorError> {
        if changed.is_empty() {
            return Ok(());
        }
        let state = SaveState {
            sessions: self.save_sessions(replacements),
            sources: &self.sources,
            obligations: &self.obligations,
        };
        let changed_sources: BTreeSet<_> = self
            .sources
            .iter()
            .filter_map(|(&asset, id)| changed.contains(id).then_some(asset))
            .collect();
        for (&id, &session) in &state.sessions {
            let Some(scene) = &session.document.saved_scene else {
                continue;
            };
            let (_, library) = state.libraries(session);
            if changed.contains(&id)
                || (!changed_sources.is_empty()
                    && !dependencies(scene, [&library, &library]).is_disjoint(&changed_sources))
            {
                project(session, scene, &library).map_err(|error| document_error(id, error))?;
            }
        }
        Ok(())
    }

    pub(super) fn reject_save_cycles(
        &self,
        replacements: &[(DocumentId, &EditorSession)],
        target: &PairedTransaction,
    ) -> Result<(), EditorError> {
        let mut obligations = self.obligations.clone();
        obligations.insert(obligation_key(target), target.clone());
        let state = SaveState {
            sessions: self.save_sessions(replacements),
            sources: &self.sources,
            obligations: &obligations,
        };
        for &participant in target.participants.iter() {
            state.check_cycle(participant)?;
        }
        Ok(())
    }

    /// Prerequisites include ordinary consumers, not only participants in paired Undo.
    pub fn save_prerequisites(&self, document: DocumentId) -> Result<Vec<DocumentId>, EditorError> {
        self.session(document)?;
        self.with_planning_state(|state| Ok(state.prerequisites(document)?.into_iter().collect()))
    }

    fn save_state(&self) -> SaveState<'_> {
        SaveState {
            sessions: self.save_sessions(&[]),
            sources: &self.sources,
            obligations: &self.obligations,
        }
    }

    pub fn save(&mut self, document: DocumentId) -> Result<(), EditorError> {
        self.require_idle_for_edit()?;
        let path = self
            .session(document)?
            .document
            .path()
            .ok_or(EditorError::NoPath)?
            .to_owned();
        self.save_as(document, path)
    }

    /// Creates an indexed scene for an untitled tab, retaining its identity and Undo history.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn save_new_scene(
        &mut self,
        project: &mut crate::EditorProject,
        document: DocumentId,
        path: &nara_core::vfs::VfsPath,
        pending_drafts: usize,
    ) -> Result<(AssetId, WorkspaceSaveSummary), crate::ProjectError> {
        self.publish_indexed_scene(project, document, None, path, pending_drafts)
    }

    /// Rebind a named scene to a fresh identity, keeping the original independently openable.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn save_scene_copy(
        &mut self,
        project: &mut crate::EditorProject,
        document: DocumentId,
        new_id: DocumentId,
        path: &nara_core::vfs::VfsPath,
    ) -> Result<(AssetId, WorkspaceSaveSummary), crate::ProjectError> {
        self.publish_indexed_scene(project, document, Some(new_id), path, 0)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn publish_indexed_scene(
        &mut self,
        project: &mut crate::EditorProject,
        original: DocumentId,
        copy: Option<DocumentId>,
        path: &nara_core::vfs::VfsPath,
        pending_drafts: usize,
    ) -> Result<(AssetId, WorkspaceSaveSummary), crate::ProjectError> {
        self.require_idle_for_edit()?;
        let destination =
            nara_core::vfs::join_native_path(project.asset_directory(), path.as_str());
        let admitted = project.admit_scene_destination(&destination)?;
        let journal = Journal::for_project(project)?;
        let mut warnings = Vec::new();
        self.recover_project_save(&journal, project, &mut warnings)?;
        let mut staged = self.session(original)?.stage_edit();
        if let Some(new_id) = copy {
            self.check_has_no_pair(original)?;
            staged.document.scene.id = new_id;
            self.check_new(&staged)?;
        } else if staged.document.path().is_some()
            || self.sources.values().any(|&id| id == original)
        {
            return Err(EditorError::WorkspaceManagedDocument.into());
        }
        let id = staged.document.scene.id;
        staged.refresh_asset_hints(|asset| project.asset_hint(asset));
        let mut prepared =
            self.prepare_publication(original, staged, &destination, journal.deadline, None)?;
        let asset =
            project.publish_new_locked(&mut prepared.session, &prepared.destination, &admitted)?;
        // Diagnostics may load other prefabs. End the ordered write plan first.
        drop(prepared.destination);
        drop(prepared.local_locks);
        if original != id {
            self.sessions.remove(&original);
            self.notify(DocumentWorkspaceChange::Closed(original));
        }
        self.publish([(id, prepared.session)], prepared.projections);
        if original != id {
            self.notify_opened(id);
        }
        self.prune_obligations();
        let mut summary = self.save_summary(project, vec![id], pending_drafts);
        summary.warnings.extend(warnings);
        Ok((asset, summary))
    }

    /// Establishes a new path or saves an existing document in place.
    pub fn save_as(
        &mut self,
        document: DocumentId,
        path: impl AsRef<Path>,
    ) -> Result<(), EditorError> {
        self.save_path(document, path.as_ref(), None)
    }
}

fn obligation_key(target: &PairedTransaction) -> (DocumentId, EntityUuid, PrefabOverridePath) {
    (target.scene, target.instance, target.path.clone())
}

struct SaveState<'a> {
    sessions: Sessions<'a>,
    sources: &'a BTreeMap<AssetId, DocumentId>,
    obligations: &'a Obligations,
}

impl SaveState<'_> {
    fn plan(&self, include: impl Fn(&EditorSession) -> bool) -> Result<SavePlan, EditorError> {
        let mut order = Vec::new();
        let mut checked = BTreeSet::new();
        for (&id, session) in &self.sessions {
            if session.is_dirty() && include(session) {
                self.visit(id, &mut Vec::new(), &mut checked, &mut order)?;
            }
        }
        Ok(SavePlan { order })
    }

    fn admit(&self, document: DocumentId) -> Result<BTreeSet<DocumentId>, EditorError> {
        let (prerequisites, checked) = self.analyze(document)?;
        if !prerequisites.is_empty() {
            self.check_cycle(document)?;
            return Err(EditorError::SavePrerequisites {
                document,
                prerequisites: prerequisites.into_iter().collect(),
            });
        }
        Ok(checked)
    }

    fn libraries(&self, session: &EditorSession) -> (Library, Library) {
        let mut working = session.prefabs.clone();
        let mut saved = session.prefabs.clone();
        for (&asset, id) in self.sources {
            let doc = &self.sessions[id].document;
            working.insert(asset, doc.scene.clone());
            if let Some(scene) = &doc.saved_scene {
                saved.insert(asset, (**scene).clone());
            } else {
                saved.remove(&asset);
            }
        }
        (working, saved)
    }

    fn prerequisites(&self, document: DocumentId) -> Result<BTreeSet<DocumentId>, EditorError> {
        self.analyze(document)
            .map(|(prerequisites, _)| prerequisites)
    }

    fn analyze(
        &self,
        document: DocumentId,
    ) -> Result<(BTreeSet<DocumentId>, BTreeSet<DocumentId>), EditorError> {
        let session = self.sessions[&document];
        let (working, saved) = self.libraries(session);
        let scene = &session.document.scene;
        let assets = dependencies(scene, [&working, &saved]);
        let mut checked = BTreeSet::from([document]);
        // Unified CAS preflight: include every open participant of any active transaction
        // obligation involving `document`.
        for target in self
            .obligations
            .values()
            .filter(|target| target.participants.contains(&document))
        {
            checked.extend(target.participants.iter().copied());
        }
        let changed: Vec<_> = assets
            .iter()
            .filter_map(|asset| {
                let &id = self.sources.get(asset)?;
                checked.insert(id);
                (working.get(asset) != saved.get(asset)).then_some((*asset, id))
            })
            .collect();
        let mut required = BTreeSet::new();
        if !self.consumer_matches(document, scene, &working, &saved)? {
            let mut candidate = working.clone();
            for &(asset, id) in &changed {
                substitute(&mut candidate, &saved, asset);
                if !self.consumer_matches(document, scene, &working, &candidate)? {
                    required.insert(id);
                    substitute(&mut candidate, &working, asset);
                }
            }
        }
        // For multi-level transactions where `document` is an intermediate variant/mount whose
        // shadowed override was cleared, saving `document` ahead of ANY deeper unsaved
        // intermediate participant or `target.source` would expose stale values on disk.
        for target in self.obligations.values() {
            let Some(idx) = target
                .intermediate_docs
                .iter()
                .position(|&(_, doc_id)| doc_id == document)
            else {
                continue;
            };
            let deeper_upstreams = target.intermediate_docs[idx + 1..]
                .iter()
                .copied()
                .chain(std::iter::once((target.asset, target.source)));
            for (upstream_asset, upstream_doc) in deeper_upstreams {
                if upstream_doc == document {
                    continue;
                }
                if let Some(upstream_tab) = self.sessions.get(&upstream_doc)
                    && upstream_tab.document.saved_scene.as_deref()
                        != Some(&upstream_tab.document.scene)
                {
                    checked.insert(upstream_doc);
                    let mut candidate = working.clone();
                    substitute(&mut candidate, &saved, upstream_asset);
                    if project(session, scene, &working).ok()
                        != project(session, scene, &candidate).ok()
                    {
                        required.insert(upstream_doc);
                    }
                }
            }
        }
        if let Some((&asset, _)) = self.sources.iter().find(|&(_, id)| *id == document) {
            for (&consumer, tab) in &self.sessions {
                let Some(saved_scene) = tab.document.saved_scene.as_deref() else {
                    continue;
                };
                if consumer == document {
                    continue;
                }
                let (working, saved) = self.libraries(tab);
                let dependencies = dependencies(saved_scene, [&saved, &working]);
                if !dependencies.contains(&asset) {
                    continue;
                }
                checked.insert(consumer);
                checked.extend(
                    dependencies
                        .iter()
                        .filter_map(|asset| self.sources.get(asset)),
                );
                let before = project(tab, saved_scene, &saved);
                let mut candidate = saved.clone();
                substitute(&mut candidate, &working, asset);
                let after = project(tab, saved_scene, &candidate);
                let after = match after {
                    Ok(after) => after,
                    Err(error) => {
                        if project(tab, saved_scene, &working).is_ok() {
                            required.extend(self.repair_dependencies(
                                tab,
                                saved_scene,
                                &working,
                                &candidate,
                                &dependencies,
                            ));
                        } else if tab.document.scene != *saved_scene {
                            required.insert(consumer);
                        } else {
                            return Err(document_error(consumer, error));
                        }
                        continue;
                    }
                };
                for target in self.obligations.values().filter(|target| {
                    target.scene == consumer
                        && (target.source == document
                            || target
                                .intermediate_docs
                                .iter()
                                .any(|&(_, doc_id)| doc_id == document))
                }) {
                    let before = before
                        .as_ref()
                        .ok()
                        .and_then(|scene| value(tab, saved_scene, scene, target));
                    let after = value(tab, saved_scene, &after, target);
                    if before == after {
                        continue;
                    }
                    let wanted = field_value(tab, &tab.document.scene, &working, target)?;
                    if wanted.is_some() && after != wanted {
                        let pending = field_value(tab, &tab.document.scene, &saved, target);
                        if pending.as_ref().is_ok_and(|value| *value == wanted)
                            || tab.document.scene != *saved_scene
                        {
                            required.insert(consumer);
                        }
                    }
                }
            }
        }
        required.remove(&document);
        Ok((required, checked))
    }

    fn repair_dependencies(
        &self,
        tab: &EditorSession,
        scene: &SceneDocument,
        working: &Library,
        candidate: &Library,
        dependencies: &BTreeSet<AssetId>,
    ) -> BTreeSet<DocumentId> {
        let mut repair = working.clone();
        let mut required = BTreeSet::new();
        for asset in dependencies {
            let Some(id) = self.sources.get(asset) else {
                continue;
            };
            if working.get(asset) != candidate.get(asset) {
                substitute(&mut repair, candidate, *asset);
                if project(tab, scene, &repair).is_err() {
                    required.insert(*id);
                    substitute(&mut repair, working, *asset);
                }
            }
        }
        required
    }

    fn consumer_matches(
        &self,
        document: DocumentId,
        scene: &SceneDocument,
        working: &Library,
        candidate: &Library,
    ) -> Result<bool, EditorError> {
        let tab = self.sessions[&document];
        let expected =
            project(tab, scene, working).map_err(|error| document_error(document, error))?;
        let Ok(projected) = project(tab, scene, candidate) else {
            return Ok(false);
        };
        for target in self
            .obligations
            .values()
            .filter(|target| target.scene == document)
        {
            if value(tab, scene, &projected, target) != value(tab, scene, &expected, target) {
                return Ok(false);
            }
        }
        let old = tab.document.saved_scene.as_deref();
        let Some(expected) = expected else {
            return Ok(true);
        };
        let Some(projected) = projected else {
            return Ok(false);
        };
        if scene.variant.is_some() {
            let unchanged_base = old
                .and_then(|old| old.variant.as_ref())
                .zip(scene.variant.as_ref())
                .is_some_and(|(old, new)| old.base_prefab == new.base_prefab);
            if !unchanged_base && projected.document.entities != expected.document.entities {
                return Ok(false);
            }
        }
        for origin in expected
            .provenance
            .values()
            .chain(projected.provenance.values())
        {
            let unchanged_mount = old
                .and_then(|old| row_index(old, origin.instance).map(|index| &old.entities[index]))
                .and_then(|row| row.prefab.as_ref())
                .zip(
                    row_index(scene, origin.instance)
                        .and_then(|index| scene.entities[index].prefab.as_ref()),
                )
                .is_some_and(|(old, new)| old.asset == new.asset);
            if !unchanged_mount
                && projected.resolve_target(origin.instance, &origin.child_path)
                    != expected.resolve_target(origin.instance, &origin.child_path)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn check_cycle(&self, start: DocumentId) -> Result<(), EditorError> {
        self.visit(
            start,
            &mut Vec::new(),
            &mut BTreeSet::new(),
            &mut Vec::new(),
        )
    }

    fn visit(
        &self,
        document: DocumentId,
        path: &mut Vec<DocumentId>,
        checked: &mut BTreeSet<DocumentId>,
        order: &mut Vec<DocumentId>,
    ) -> Result<(), EditorError> {
        if let Some(index) = path.iter().position(|id| *id == document) {
            return Err(EditorError::SaveDependencyCycle(path[index..].to_vec()));
        }
        if checked.insert(document) {
            path.push(document);
            for dependency in self.prerequisites(document)? {
                self.visit(dependency, path, checked, order)?;
            }
            path.pop();
            order.push(document);
        }
        Ok(())
    }
}

fn document_error(document: DocumentId, source: EditorError) -> EditorError {
    EditorError::PrefabApplyDocument {
        document,
        source: Box::new(source),
    }
}

fn substitute(target: &mut Library, source: &Library, asset: AssetId) {
    if let Some(scene) = source.get(&asset) {
        target.insert(asset, scene.clone());
    } else {
        target.remove(&asset);
    }
}

fn dependencies(scene: &SceneDocument, libraries: [&Library; 2]) -> BTreeSet<AssetId> {
    let mut result = BTreeSet::new();
    let mut pending: Vec<_> = prefabs::prefab_references(scene).collect();
    while let Some(asset) = pending.pop() {
        if result.insert(asset) {
            for library in libraries {
                if let Some(source) = library.get(&asset) {
                    pending.extend(prefabs::prefab_references(source));
                }
            }
        }
    }
    result
}

fn project(
    tab: &EditorSession,
    scene: &SceneDocument,
    library: &Library,
) -> Result<Option<std::sync::Arc<ExpandedScene>>, EditorError> {
    prefabs::expand(scene, library, &tab.registry)
}

fn value(
    tab: &EditorSession,
    authored: &SceneDocument,
    projected: &Option<std::sync::Arc<ExpandedScene>>,
    target: &PairedTransaction,
) -> Option<ComponentValue> {
    if let Some(variant) = &authored.variant {
        if variant.base_prefab != target.consumer_asset {
            return None;
        }
    } else {
        let mount = authored.entities[row_index(authored, target.instance)?]
            .prefab
            .as_ref()?;
        if mount.asset != target.consumer_asset {
            return None;
        }
    }
    prefabs::applied_value_with_catalog(
        authored,
        projected.as_deref()?,
        target.instance,
        &target.path,
        tab.registry.catalog(),
    )
    .ok()
}

fn field_value(
    tab: &EditorSession,
    scene: &SceneDocument,
    library: &Library,
    target: &PairedTransaction,
) -> Result<Option<ComponentValue>, EditorError> {
    Ok(value(tab, scene, &project(tab, scene, library)?, target))
}
