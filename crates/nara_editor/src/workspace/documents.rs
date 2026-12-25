use super::*;

impl Workspace {
    pub(super) fn reconcile_stage(&mut self) {
        let active = self.active_tab().id;
        if let Some(stage) = &mut self.prefab_stage {
            let index = stage
                .breadcrumbs()
                .iter()
                .position(|entry| entry.document == active);
            if let Some(index) = index.filter(|&i| i > 0)
                && stage
                    .breadcrumbs()
                    .iter()
                    .all(|entry| self.tabs.iter().any(|tab| tab.id == entry.document))
                && stage.jump_to(index).is_ok()
            {
                return;
            }
            self.prefab_stage = None;
        }
    }

    pub fn switch_tab(&mut self, tab_id: DocumentId) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == tab_id)
            && self.active_tab != index
        {
            self.active_tab = index;
            self.reconcile_stage();
            self.request_preview_assets();
            return true;
        }
        false
    }

    /// Opens the prefab referenced by the active entity in an isolated stage.
    pub fn open_prefab_stage_for_selection(&mut self) -> bool {
        let Some(entity) = self.session().selection().active() else {
            return false;
        };
        let Some(instance) = self
            .session()
            .document()
            .scene()
            .entities
            .iter()
            .find(|row| row.id == entity)
            .and_then(|row| row.prefab.as_ref())
            .cloned()
        else {
            return false;
        };
        self.open_prefab_stage_asset(instance.asset)
    }

    /// Opens a prefab source in a stage below the currently active scene or variant.
    pub fn open_prefab_stage_asset(&mut self, asset: AssetId) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        let Some(path) = self.project.asset_hint(asset) else {
            self.warn(format!("Prefab {asset} is missing from the asset index"));
            return false;
        };
        if AssetKind::of(&path) != AssetKind::Prefab {
            self.warn(format!("Asset {asset} is not a prefab"));
            return false;
        }
        if self.prefab_stage.is_none() {
            let root = self.active_tab();
            self.prefab_stage = Some(PrefabStageStack::new(root.id, root.title.clone()));
        }
        let index = match self.load_tab(&path) {
            Ok(index) => index,
            Err(error) => {
                self.warn(format!("Could not open prefab stage: {error:#}"));
                return false;
            }
        };
        let document = self.tabs[index].id;
        let label = self.tabs[index].title.clone();
        let variant = self
            .documents
            .session(document)
            .ok()
            .and_then(|session| session.document().scene().variant.as_ref())
            .cloned();
        let result = self
            .prefab_stage
            .as_mut()
            .expect("stage was initialized")
            .enter(document, label, asset, variant.as_ref());
        if let Err(error) = result {
            self.warn(error.to_string());
            return false;
        }
        self.active_tab = index;
        self.request_preview_assets();
        true
    }

    /// Opens the base source named by the active prefab variant.
    pub fn open_variant_base_stage(&mut self) -> bool {
        let Some(asset) = self
            .session()
            .document()
            .scene()
            .variant
            .as_ref()
            .map(|variant| variant.base_prefab)
        else {
            return false;
        };
        self.open_prefab_stage_asset(asset)
    }

    /// Returns from the active stage to its parent document.
    pub fn exit_prefab_stage(&mut self) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        let (parent, at_root) = {
            let Some(stage) = self.prefab_stage.as_mut() else {
                return false;
            };
            if !stage.exit() {
                (None, true)
            } else {
                (
                    stage.active().map(|entry| entry.document),
                    stage.breadcrumbs().len() <= 1,
                )
            }
        };
        if at_root {
            self.prefab_stage = None;
        }
        let Some(parent) = parent else {
            return false;
        };
        let changed = self.switch_tab(parent);
        self.request_preview_assets();
        changed
    }

    /// Jumps to any visible ancestor in the prefab-stage breadcrumb strip.
    pub fn jump_to_stage_breadcrumb(&mut self, index: usize) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        let (document, at_root) = {
            let Some(stage) = self.prefab_stage.as_mut() else {
                return false;
            };
            if stage.jump_to(index).is_err() {
                return false;
            }
            (
                stage.active().map(|entry| entry.document),
                stage.breadcrumbs().len() <= 1,
            )
        };
        if at_root {
            self.prefab_stage = None;
        }
        let Some(document) = document else {
            return false;
        };
        let changed = self.switch_tab(document);
        self.request_preview_assets();
        changed
    }

    #[must_use]
    pub fn prefab_stage_breadcrumbs(&self) -> &[PrefabStageBreadcrumb] {
        self.prefab_stage
            .as_ref()
            .map_or(&[], PrefabStageStack::breadcrumbs)
    }

    #[must_use]
    pub fn active_prefab_variant_summary(&self) -> Option<PrefabVariantSummary> {
        self.prefab_stage
            .as_ref()
            .and_then(PrefabStageStack::active)
            .and_then(|entry| entry.variant)
    }

    pub fn open_asset(&mut self, path: &VfsPath) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        self.selected_asset = Some(path.clone());
        if !matches!(AssetKind::of(path), AssetKind::Scene | AssetKind::Prefab) {
            return true;
        }
        match self.load_tab(path) {
            Ok(index) => {
                self.switch_tab(self.tabs[index].id);
                true
            }
            Err(error) => {
                self.warn(format!("{error:#}"));
                false
            }
        }
    }

    fn load_tab(&mut self, path: &VfsPath) -> Result<usize> {
        if self.project.asset_reference(path).is_none() {
            self.project.refresh_assets()?;
            self.assets = self.project.assets();
        }
        let asset = self
            .project
            .asset_reference(path)
            .context("Missing asset identity")?
            .id;
        if let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.opened_asset == Some(asset))
        {
            return Ok(index);
        }
        let registry = self.session().registry().clone();
        let schemas = registry.catalog().components();
        let document = self.project.open_document_with(path, schemas)?;
        let prefabs = self.project.load_prefabs(document.scene(), schemas)?;
        let mut session = EditorSession::new(document, registry);
        session.set_prefabs(prefabs)?;
        let id = if AssetKind::of(path) == AssetKind::Prefab {
            self.documents.open_prefab(asset, session)?
        } else {
            self.documents.open_scene(session)?
        };
        let title = path
            .as_str()
            .rsplit('/')
            .next()
            .unwrap_or("Scene")
            .to_owned();
        self.tabs.push(DocumentTab {
            id,
            title,
            opened_asset: Some(asset),
        });
        self.bind_autosave(id);
        Ok(self.tabs.len() - 1)
    }

    pub fn apply_to_prefab(&mut self, edit: &PrefabFieldOverride) -> bool {
        let result = (|| -> Result<()> {
            let scene = self.active_tab().id;
            let path = self
                .project
                .asset_hint(edit.prefab_id())
                .context("Missing prefab source")?;
            self.check_document_write(scene)?;
            self.check_asset_write(path.as_str())?;
            self.load_tab(&path)?;
            let plan = self.documents.prepare_prefab_apply(scene, edit)?;
            self.documents.confirm_prefab_apply(plan)?;
            Ok(())
        })();
        if let Err(error) = result {
            self.warn(format!("{error:#}"));
            return false;
        }
        self.info(
            "Applied override. Save All writes the prefab and scene together in dependency order.",
        );
        self.request_preview_assets();
        true
    }
}
