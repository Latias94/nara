use super::*;
use nara_editor_core::{WorkspaceSaveError, WorkspaceSaveSummary};

pub(super) fn new_untitled(registry: EditorRegistry) -> Result<EditorSession> {
    let id = DocumentId::try_from_uuid(uuid::Uuid::new_v4())?;
    Ok(EditorSession::new_untitled(id, registry)?)
}

impl Workspace {
    pub fn untitled_tab(&self) -> Option<&DocumentTab> {
        self.tabs.iter().find(|tab| tab.opened_asset.is_none())
    }

    pub fn has_dirty_untitled(&self) -> bool {
        self.untitled_tab()
            .and_then(|tab| self.documents.session(tab.id).ok())
            .is_some_and(EditorSession::is_dirty)
    }

    pub fn prepare_close(&self, drafts: usize) -> Result<CloseRequirements> {
        Ok(self.documents.prepare_close(drafts)?)
    }

    pub fn save_all(&mut self, drafts: usize) -> Result<()> {
        anyhow::ensure!(
            drafts == 0,
            "Review, commit or discard {drafts} Inspector draft(s) before saving and closing"
        );
        let requirements = self.prepare_close(drafts)?;
        if let Some(id) = requirements.untitled_documents.first() {
            anyhow::bail!("Untitled document {id} has no path. Use Save Scene As before closing.");
        }
        let summary = self.save(drafts);
        if let Some(error) = summary.failures.into_iter().next() {
            return Err(error.into());
        }
        anyhow::ensure!(
            self.prepare_close(drafts)?.is_clean(),
            "Documents remain unsaved after Save All"
        );
        Ok(())
    }

    pub fn save(&mut self, drafts: usize) -> WorkspaceSaveSummary {
        self.save_selected(drafts, None)
    }

    // Resolve moved documents on a copy so the real save still observes path changes.
    // Check the entire selection before starting a paired save.
    fn check_save_leases(&self, active: Option<DocumentId>) -> Result<(), WorkspaceSaveError> {
        if !self
            .ipc
            .as_ref()
            .is_some_and(|ipc| ipc.has_active_write_leases())
        {
            return Ok(());
        }
        let mut project = self.project.clone();
        for tab in &self.tabs {
            if active.is_some_and(|id| id != tab.id) || !self.documents.session(tab.id)?.is_dirty()
            {
                continue;
            }
            let Some(asset) = tab.opened_asset else {
                continue;
            };
            self.check_document_write(tab.id)?;
            let destination = project
                .document_save_path(asset, tab.id)
                .map_err(|error| WorkspaceSaveError::Resolve(tab.id, Box::new(error)))?;
            let relative = destination
                .strip_prefix(project.directory())
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(|| std::io::Error::other("Invalid project save destination"))?;
            self.check_local_write(&relative.replace(std::path::MAIN_SEPARATOR, "/"))?;
        }
        Ok(())
    }

    pub(crate) fn save_selected(
        &mut self,
        drafts: usize,
        active: Option<DocumentId>,
    ) -> WorkspaceSaveSummary {
        if let Err(error) = self.check_save_leases(active) {
            let summary = WorkspaceSaveSummary {
                pending_drafts: drafts,
                failures: vec![error],
                ..Default::default()
            };
            self.report_save(&summary);
            return summary;
        }
        let selected = self.selected_asset_id();
        let summary = self.documents.save_selected(
            &mut self.project,
            |id| self.tabs.iter().find(|tab| tab.id == id)?.opened_asset,
            drafts,
            active,
        );
        if summary.asset_paths_changed {
            self.update_asset_browser(selected);
        }
        self.report_save(&summary);
        summary
    }

    fn report_save(&mut self, summary: &WorkspaceSaveSummary) {
        let count = summary.saved_documents.len();
        let mut messages = vec![match count {
            0 => "0 documents written".to_owned(),
            1 => "Saved to disk · 1 document".to_owned(),
            n => format!("Saved to disk · {n} documents"),
        }];
        if !summary.cook_diagnostics.is_empty() {
            messages.push(format!(
                "Saved with cook-blocking errors ({})",
                summary.cook_diagnostics.len()
            ));
            for (id, diagnostic) in &summary.cook_diagnostics {
                self.warn(format!(
                    "{id} · {} ({}) · {} {}",
                    diagnostic.name, diagnostic.entity, diagnostic.component, diagnostic.message
                ));
            }
        }
        if summary.pending_drafts != 0 {
            messages.push(format!(
                "{} unapplied Inspector draft{}. Apply, then Save again.",
                summary.pending_drafts,
                if summary.pending_drafts == 1 { "" } else { "s" }
            ));
        }
        if summary.dirty_untitled != 0 {
            messages.push(format!(
                "{} unsaved. Use File > Save Scene As.",
                summary.dirty_untitled
            ));
        }
        messages.extend(summary.warnings.iter().cloned());
        for failure in &summary.failures {
            messages.push(format!("Save failed · {failure}"));
        }
        if messages.len() == 1 {
            self.success(&messages[0]);
        } else {
            self.warn(messages.join(" · "));
        }
    }

    pub fn save_scene_as(&mut self, path: &VfsPath, drafts: usize) -> Result<()> {
        anyhow::ensure!(drafts == 0, "Resolve Inspector drafts before Save Scene As");
        if self.active_tab().opened_asset.is_none() {
            return self.save_untitled_as(path, drafts);
        }
        self.check_asset_write(path.as_str())?;
        let old = self.active_tab().id;
        anyhow::ensure!(
            self.live_document() != Some(old),
            "Finish live review before Save Scene As"
        );
        let new_id = DocumentId::try_from_uuid(uuid::Uuid::new_v4())?;
        let (asset, summary) =
            self.documents
                .save_scene_copy(&mut self.project, old, new_id, path)?;
        self.tabs[self.active_tab].id = new_id;
        self.reconcile_stage();
        self.bind_autosave(new_id);
        self.bind_saved_scene(self.active_tab, path, asset, summary);
        Ok(())
    }

    pub fn save_untitled_as(&mut self, path: &VfsPath, drafts: usize) -> Result<()> {
        self.check_asset_write(path.as_str())?;
        let index = self
            .tabs
            .iter()
            .position(|tab| tab.opened_asset.is_none())
            .context("There is no Untitled tab to save")?;
        let id = self.tabs[index].id;
        let (asset, summary) =
            self.documents
                .save_new_scene(&mut self.project, id, path, drafts)?;
        self.bind_saved_scene(index, path, asset, summary);
        self.bind_autosave(id);
        Ok(())
    }

    fn bind_saved_scene(
        &mut self,
        index: usize,
        path: &VfsPath,
        asset: AssetId,
        summary: WorkspaceSaveSummary,
    ) {
        let selected = self.selected_asset_id();
        let tab = &mut self.tabs[index];
        tab.opened_asset = Some(asset);
        tab.title = path
            .as_str()
            .rsplit('/')
            .next()
            .unwrap_or("Scene")
            .to_owned();
        self.update_asset_browser(selected);
        self.report_save(&summary);
        self.request_preview_assets();
    }

    pub fn discard_untitled(&mut self) -> Result<()> {
        let index = self
            .tabs
            .iter()
            .position(|tab| tab.opened_asset.is_none())
            .context("There is no Untitled tab to discard")?;
        let id = self.tabs[index].id;
        anyhow::ensure!(
            self.live_document() != Some(id) || self.live_deltas.is_empty(),
            "Resolve the live changes for Untitled before discarding it"
        );
        let replacement = (self.tabs.len() == 1)
            .then(|| new_untitled(self.session().registry().clone()))
            .transpose()?;
        self.documents.close_document(id)?;
        self.tabs.remove(index);
        if let Some(session) = replacement {
            self.tabs.push(DocumentTab {
                id: self.documents.open_scene(session)?,
                title: "Untitled".to_owned(),
                opened_asset: None,
            });
        }
        self.active_tab =
            (self.active_tab - usize::from(index < self.active_tab)).min(self.tabs.len() - 1);
        self.request_preview_assets();
        self.reconcile_stage();
        self.info("Discarded Untitled");
        Ok(())
    }

    pub fn has_dirty_documents(&self) -> bool {
        self.tabs.iter().any(|tab| {
            !self
                .documents
                .session(tab.id)
                .is_ok_and(|session| !session.is_dirty() && !session.gesture_active())
        })
    }
}
