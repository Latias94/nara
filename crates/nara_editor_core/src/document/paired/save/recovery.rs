use super::*;
use crate::document::{disk::DiskReload, journal::SaveRecoveryReport};

impl DocumentWorkspace {
    // Keep the journal and document locks until every affected baseline is readable.
    // Local edits made since an interrupted save must remain dirty.
    pub(super) fn recover_project_save(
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
                let published = matches!(report, SaveRecoveryReport::Committed(_));
                let mut staged = BTreeMap::new();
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
                        // A local recovery changes the baseline only. Validate it together
                        // with external reloads before touching any live tab or autosave.
                        let mut next = session.stage_edit();
                        if published {
                            committed.push(id);
                        }
                        if published || next.document.baseline_hash != disk.baseline_hash {
                            next.save_warning = None;
                            next.durability_pending = false;
                            next.saved_revision = (next.document.scene == disk.scene)
                                .then(|| next.history.revision());
                        }
                        DiskReload::Adopt(Box::new(disk)).publish(&mut next.document);
                        next.document.reload_conflict = None;
                        staged.insert(id, next);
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
                        staged.insert(id, next);
                    }
                }
                self.publish_reloads(staged)
                    .map_err(std::io::Error::other)?;
                for id in &committed {
                    let session = self.sessions.get_mut(id).expect("open document");
                    if !session.is_dirty() {
                        session.finish_saved_autosave();
                    }
                }
                Ok(())
            })?;
        warnings.extend(warning);
        self.pending_saves.clear();
        Ok(committed)
    }

    pub(super) fn retry_pending_durability(
        &mut self,
        active: Option<DocumentId>,
        deadline: std::time::Instant,
        warnings: &mut Vec<String>,
    ) -> Result<(), WorkspaceSaveError> {
        // A clean tab can still owe a directory sync. A retry verifies
        // its published identity under lock without rewriting the scene.
        for (&id, session) in &mut self.sessions {
            if session.durability_pending
                && !session.is_dirty()
                && active.is_none_or(|tab| tab == id)
            {
                session
                    .retry_durability(deadline)
                    .map_err(|error| WorkspaceSaveError::Write(id, Box::new(error)))?;
                warnings.extend(session.last_save_warning().map(str::to_owned));
            }
        }
        Ok(())
    }
}
