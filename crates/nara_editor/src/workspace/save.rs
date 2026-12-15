use super::*;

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
            anyhow::bail!(
                "Untitled document {id} has no path. Use Save Untitled As before closing."
            );
        }
        self.write_documents(requirements.prefab_save_order)?;
        anyhow::ensure!(
            self.prepare_close(drafts)?.is_clean(),
            "Documents remain unsaved after Save All"
        );
        self.success("All documents saved");
        Ok(())
    }

    pub fn save(&mut self) -> bool {
        let result = self
            .documents
            .prepare_save_path_backed()
            .map_err(anyhow::Error::from)
            .and_then(|plan| self.write_documents(plan.order));
        match result {
            Ok(()) if self.has_dirty_untitled() => {
                self.info("Saved named documents. Use File > Save Untitled As to save Untitled.");
                true
            }
            Ok(()) => {
                self.success("All documents saved");
                true
            }
            Err(error) => {
                self.warn(format!("{error:#}"));
                false
            }
        }
    }

    fn write_documents(&mut self, order: Vec<DocumentId>) -> Result<()> {
        let selected = self.selected_asset_id();
        let mut paths = Vec::new();
        for id in order {
            let tab = self
                .tabs
                .iter()
                .find(|tab| tab.id == id)
                .context("Missing document tab")?;
            let asset = tab
                .opened_asset
                .with_context(|| format!("{} ({id}) has no asset identity", tab.title))?;
            let previous = self.project.asset_hint(asset);
            let path = self
                .project
                .document_save_path(asset, id)
                .with_context(|| format!("Cannot save {} ({id})", tab.title))?;
            if self.project.asset_hint(asset) != previous {
                self.update_asset_browser(selected);
            }
            paths.push((id, path));
        }
        for (id, path) in paths {
            self.documents
                .save_with_hints(id, &path, |asset| self.project.asset_hint(asset))
                .with_context(|| format!("Cannot save {} ({id})", path.display()))?;
        }
        Ok(())
    }

    pub fn save_untitled_as(&mut self, path: &VfsPath) -> Result<()> {
        let index = self
            .tabs
            .iter()
            .position(|tab| tab.opened_asset.is_none())
            .context("There is no Untitled tab to save")?;
        let id = self.tabs[index].id;
        let selected = self.selected_asset_id();
        let asset = self.documents.save_new_scene(&mut self.project, id, path)?;
        let tab = &mut self.tabs[index];
        tab.opened_asset = Some(asset);
        tab.title = path
            .as_str()
            .rsplit('/')
            .next()
            .unwrap_or("Scene")
            .to_owned();
        self.update_asset_browser(selected);
        self.success(&format!("Saved {path}"));
        self.request_preview_assets();
        Ok(())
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
