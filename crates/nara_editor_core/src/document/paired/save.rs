use std::path::Path;

use super::*;
use crate::document::{
    disk::{StagedDocument, same_target_path},
    journal::Journal,
    prefabs, row_index,
};

type AssetHint<'a> = &'a dyn Fn(AssetId) -> Option<nara_core::vfs::VfsPath>;

mod plan;
mod recovery;
pub use plan::{CloseRequirements, SavePlan};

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

struct PreparedPublication {
    session: EditorSession,
    projections: Projections,
    destination: DocumentLock,
    // A journal owns the whole set for multi-document transactions.
    local_locks: Option<crate::document::lock::DocumentLockSet>,
}

impl DocumentWorkspace {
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
            self.retry_pending_durability(active, journal.deadline, &mut warnings)?;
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
            let deps = plan::dependencies(source, [&library, &library]);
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
                let expanded =
                    prefabs::expand_strict(source, session.asset_id, &library, &session.registry)?;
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
        let mut sessions = self.session_overlay(&replacements);
        if copy {
            sessions.remove(&original);
        }
        let mut checked = self.admit_publication(id, sessions)?;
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
