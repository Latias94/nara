mod autosave;
pub mod hot_reload;
pub mod jobs;
mod live;
mod save;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc::TryRecvError,
};

use anyhow::{Context as _, Result};
use nara_core::{AssetId, DiagnosticSeverity, DocumentId, EntityUuid, Vec2, vfs::VfsPath};
use nara_editor_core::{
    AssetBrowserModel, AssetKind, CloseRequirements, ConsoleModel, DocumentStamp,
    DocumentWorkspace, EditorCommand, EditorProject, EditorRegistry, EditorSession, HierarchyModel,
    PrefabFieldOverride, PrefabStageBreadcrumb, PrefabStageStack, PrefabVariantSummary,
    outliner::{OutlinerLens, OutlinerSnapshot},
    play::{PlayControl, PlayState},
};
use nara_project::{EditorPlayMode, workflow::ProjectTrust};
use nara_reflect::{
    ComponentFieldPath, ComponentSchemaCatalog, ComponentTypeId, ComponentValue, Schema,
};
use nara_scene::{
    authoring::{
        SceneAssetRecord, SceneComponent, SceneEntity, SpriteSource, builtin_component_schemas,
    },
    spatial::{Transform2d, Visibility},
};
#[cfg(test)]
use std::fs;

use self::{
    hot_reload::{
        HotReload, HotReloadMessage, PreparedReload, ReloadGuard, ReloadRequest, ReloadTab,
    },
    jobs::{Job, Message, WakeCallback},
};
use crate::viewport::PreviewAssets;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobStatus {
    Idle,
    Schema,
    Building,
    Starting,
    Running,
    RunningExternal,
    Paused,
    Stopping,
}

impl JobStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Schema => "Refreshing Schema",
            Self::Building => "Building",
            Self::Starting => "Starting",
            Self::Running => "Running",
            Self::RunningExternal => "Running (External)",
            Self::Paused => "Paused",
            Self::Stopping => "Stopping",
        }
    }

    pub fn is_playing(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::RunningExternal | Self::Paused
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Schema,
    Play,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingPlayControl {
    Queued(PlayControl),
    Delivered,
}

struct JobOrigin {
    directory: PathBuf,
    kind: JobKind,
}

struct ProjectJob {
    origin: Rc<JobOrigin>,
    worker: Job,
}

struct DeferredSchema {
    origin: Rc<JobOrigin>,
    catalog: ComponentSchemaCatalog,
}

/// Live-observed runtime field override captured during Play for `Baseline -> Live` UI diffing.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveFieldDelta {
    pub entity: EntityUuid,
    pub component: ComponentTypeId,
    pub path: ComponentFieldPath,
    pub baseline: ComponentValue,
    pub live: ComponentValue,
    sample: nara_editor_core::play::LiveFieldSample,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssetRevision(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewStamp {
    pub document: DocumentStamp,
    pub assets: AssetRevision,
}

pub struct DocumentTab {
    pub id: DocumentId,
    pub title: String,
    pub opened_asset: Option<AssetId>,
}

pub struct Workspace {
    pub project: EditorProject,
    pub tabs: Vec<DocumentTab>,
    pub active_tab: usize,
    pub documents: DocumentWorkspace,
    pub hierarchy: HierarchyModel,
    pub assets: AssetBrowserModel,
    pub console: ConsoleModel,
    pub selected_asset: Option<VfsPath>,
    pub status: JobStatus,
    pub steps: u64,
    pub trust: ProjectTrust,
    pub asset_scan_revision: u64,
    pub(crate) thumbnail_revision: u64,
    preview_assets_revision: AssetRevision,
    pub outliner_lens: OutlinerLensKind,
    pub(crate) live_revision: u64,
    pub live_deltas: BTreeMap<(EntityUuid, ComponentTypeId, ComponentFieldPath), LiveFieldDelta>,
    pub post_play_review_open: bool,
    pub post_play_summary: String,
    prefab_stage: Option<PrefabStageStack>,
    live: live::LiveInspector,
    ipc: Option<nara_editor_core::editor_ipc::EditorControlInbox>,
    pending: Option<PendingPlayControl>,
    job: Option<ProjectJob>,
    deferred_schema: Option<DeferredSchema>,
    hot_reload: Option<HotReload>,
    wake: Option<WakeCallback>,
    pending_reload_flags: u8,
    retry_reload_after: Option<std::time::Instant>,
    autosave_at: Option<std::time::Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutlinerLensKind {
    Spatial,
    Prefab,
    Remote,
}

fn validate_asset_path(relative: &str) -> Result<()> {
    VfsPath::new(relative)?;
    anyhow::ensure!(
        relative.split('/').all(|part| !part.starts_with('.')),
        "Asset path contains an invalid segment"
    );
    Ok(())
}

fn safe_asset_directory(project: &EditorProject, folder: &str) -> Result<nara_core::fs::SafeDir> {
    if !folder.is_empty() {
        validate_asset_path(folder)?;
    }
    let mut directory = nara_core::fs::SafeDir::open_root(project.asset_directory())?;
    for segment in folder.split('/').filter(|part| !part.is_empty()) {
        directory = directory.ensure_authored_dir(segment)?;
    }
    Ok(directory)
}

impl Workspace {
    pub fn open(
        project_dir: &Path,
        trust: ProjectTrust,
        wake: Option<WakeCallback>,
    ) -> Result<Self> {
        let mut project = EditorProject::open(project_dir)
            .with_context(|| format!("Could not open project at {}", project_dir.display()))?;
        project.set_model_products(crate::viewport::assets::CollisionModels::default());
        let mut console = ConsoleModel::default();
        let cached = match nara_project::workflow::read_schema_cache(project.directory()) {
            Ok(Some(catalog)) => catalog,
            Ok(None) => ComponentSchemaCatalog::default(),
            Err(error) => {
                eprintln!("Cached Schema skipped: {error}");
                console.line(DiagnosticSeverity::Warning, "Cached Schema skipped");
                ComponentSchemaCatalog::default()
            }
        };
        let registry = EditorRegistry::new(builtin_component_schemas()?, cached)?;

        let assets = project.assets();
        let entry_path = project.startup_scene();
        let (session, opened_asset, title) = if let Some(path) = entry_path.as_ref() {
            let schemas = registry.catalog().components();
            let document = project.open_document_with(path, schemas)?;
            let prefabs = project.load_prefabs(document.scene(), schemas)?;
            let mut session = EditorSession::new(document, registry);
            session.set_prefabs(prefabs)?;
            let asset_id = project.asset_reference(path).map(|a| a.id);
            let title = path
                .as_str()
                .rsplit('/')
                .next()
                .unwrap_or("Scene")
                .to_owned();
            (session, asset_id, title)
        } else {
            (save::new_untitled(registry)?, None, "Untitled".to_owned())
        };

        let initially_empty = project.asset_database().records().next().is_none();
        let hot_reload = HotReload::start(
            project.directory().to_path_buf(),
            project.asset_directory().to_path_buf(),
            wake.clone(),
        )?;
        console.line(
            DiagnosticSeverity::Info,
            format!("Opened {}", project.manifest().project.name),
        );

        let mut documents = DocumentWorkspace::new();
        let id = documents.open_scene(session)?;
        let mut workspace = Self {
            project,
            documents,
            tabs: vec![DocumentTab {
                id,
                title,
                opened_asset,
            }],
            active_tab: 0,
            hierarchy: HierarchyModel::default(),
            assets,
            console,
            selected_asset: None,
            status: JobStatus::Idle,
            steps: 0,
            trust,
            asset_scan_revision: 1,
            thumbnail_revision: 1,
            preview_assets_revision: AssetRevision(1),
            outliner_lens: OutlinerLensKind::Spatial,
            live_revision: 0,
            live_deltas: BTreeMap::new(),
            post_play_review_open: false,
            post_play_summary: String::new(),
            prefab_stage: None,
            ipc: None,
            live: live::LiveInspector::default(),
            pending: None,
            job: None,
            deferred_schema: None,
            hot_reload: Some(hot_reload),
            wake,
            pending_reload_flags: hot_reload::PREVIEW
                | if initially_empty {
                    hot_reload::EXTERNAL
                } else {
                    0
                },
            retry_reload_after: None,
            autosave_at: None,
        };
        if opened_asset.is_some() {
            workspace.bind_autosave(id);
        }
        Ok(workspace)
    }

    pub(crate) fn wake_callback(&self) -> Option<WakeCallback> {
        self.wake.clone()
    }

    pub fn set_wake(&mut self, wake: WakeCallback) {
        if let Some(hr) = &self.hot_reload {
            hr.set_wake(std::sync::Arc::clone(&wake));
        }
        self.wake = Some(wake);
        self.bind_control();
    }

    pub fn active_tab(&self) -> &DocumentTab {
        &self.tabs[self.active_tab]
    }

    pub fn session(&self) -> &EditorSession {
        self.documents
            .session(self.active_tab().id)
            .expect("tab must have an open document")
    }

    pub fn preview_revision(&self) -> PreviewStamp {
        PreviewStamp {
            document: self.session().stamp(),
            assets: self.preview_assets_revision,
        }
    }

    pub fn preview_assets(&self) -> &PreviewAssets {
        static EMPTY: std::sync::LazyLock<PreviewAssets> =
            std::sync::LazyLock::new(PreviewAssets::default);
        self.hot_reload
            .as_ref()
            .map_or(&*EMPTY, HotReload::preview_assets)
    }

    pub fn switch_tab(&mut self, tab_id: DocumentId) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == tab_id)
            && self.active_tab != index
        {
            self.active_tab = index;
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

    pub(crate) fn is_night_relay(&self) -> bool {
        let rules = ComponentTypeId::new("night-relay.RunRules");
        self.session().registry().schema(&rules).is_some()
            || self
                .session()
                .document()
                .scene()
                .entities
                .iter()
                .any(|e| e.components.contains_key(&rules))
    }

    pub fn project_name(&self) -> String {
        self.project.manifest().project.name.clone()
    }

    pub(crate) fn scene_path_label(&self) -> String {
        self.session()
            .document()
            .path()
            .and_then(|path| path.strip_prefix(self.project.directory()).ok())
            .map_or_else(|| "Untitled".to_owned(), nara_core::vfs::to_slash_path)
    }

    pub fn delivery_summary(&self) -> String {
        if self.has_dirty_untitled() {
            return "Unsaved Untitled · File > Save Scene As".to_owned();
        }
        if self.session().external_reload_conflict().is_some() {
            return format!(
                "{} changed on disk · Local edits kept",
                self.active_tab().title
            );
        }
        self.status.label().to_owned()
    }

    pub fn outliner_snapshot(&self) -> OutlinerSnapshot {
        let missing = BTreeSet::new();
        OutlinerSnapshot::from_session(self.session(), &missing)
    }

    pub fn outliner_lens(&self, query: &str) -> OutlinerLens {
        match self.outliner_lens {
            OutlinerLensKind::Spatial => OutlinerLens::SpatialTree {
                text: query.to_owned(),
                folds: self.hierarchy.clone(),
            },
            OutlinerLensKind::Remote => OutlinerLens::SpatialTree {
                text: query.to_owned(),
                folds: HierarchyModel::default(),
            },
            OutlinerLensKind::Prefab => OutlinerLens::PrefabSource { asset: None },
        }
    }

    pub fn warn(&mut self, message: impl Into<String>) {
        self.console.line(DiagnosticSeverity::Warning, message);
    }

    pub fn info(&mut self, message: impl Into<String>) {
        self.console.line(DiagnosticSeverity::Info, message);
    }

    pub fn apply(&mut self, command: EditorCommand) -> bool {
        self.mutate(|documents, id| documents.apply(id, command))
    }

    pub fn undo(&mut self) -> bool {
        self.mutate(DocumentWorkspace::undo)
    }
    pub fn redo(&mut self) -> bool {
        self.mutate(DocumentWorkspace::redo)
    }

    fn mutate(
        &mut self,
        operation: impl FnOnce(
            &mut DocumentWorkspace,
            DocumentId,
        ) -> Result<bool, nara_editor_core::EditorError>,
    ) -> bool {
        let id = self.active_tab().id;
        match operation(&mut self.documents, id) {
            Ok(true) => {
                self.request_preview_assets();
                true
            }
            Ok(false) => false,
            Err(error) => {
                self.warn(error.to_string());
                false
            }
        }
    }

    pub fn select(&mut self, entities: impl IntoIterator<Item = EntityUuid>) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        let target: Vec<_> = entities.into_iter().collect();
        if self.session().selection().entities() == target.as_slice()
            && self.session().selection().anchor() == target.last().copied()
        {
            return false;
        }
        let id = self.active_tab().id;
        let Ok(selection) = self.documents.selection_mut(id) else {
            return false;
        };
        selection.replace(target);
        true
    }

    pub fn toggle_select(&mut self, entity: EntityUuid) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        let Ok(selection) = self.documents.selection_mut(self.active_tab().id) else {
            return false;
        };
        selection.select(entity, nara_editor_core::SelectionMode::Toggle, &[]);
        true
    }

    pub fn place_3d(
        &mut self,
        path: &VfsPath,
        preview: nara_editor_core::viewport3d::PlacementPreview3D,
    ) -> Result<()> {
        use nara_scene::authoring::{PrefabInstance, SceneDocument};
        let asset = self
            .project
            .asset_reference(path)
            .context("Asset is not indexed")?;
        let entity =
            EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).context("Invalid entity ID")?;
        let document = self.active_tab().id;
        if self.project.asset_importer(asset.id) == Some(nara_asset::PREFAB_IMPORTER)
            && !self.session().prefab_sources().contains_key(&asset.id)
        {
            let mut probe = SceneDocument::new(document);
            let mut row = SceneEntity::new(entity, "Placement");
            row.prefab = Some(PrefabInstance::new(asset.id));
            probe.entities.push(row);
            let prefabs = self.project.reload_workspace_prefabs(
                [&probe],
                self.session().registry().catalog().components(),
                &self.documents.open_sources().collect(),
            )?;
            self.documents.reload_sources(document, None, prefabs)?;
        }
        let command = nara_editor_core::viewport3d::project_asset_drop_command_3d(
            &self.project,
            self.session(),
            entity,
            asset.id,
            preview,
        )?;
        anyhow::ensure!(self.apply(command), "Could not place asset");
        self.select([entity]);
        Ok(())
    }

    pub fn create_3d(&mut self, position: nara_core::Vec3) -> Option<EntityUuid> {
        self.create_3d_with_parent(position, None)
    }

    pub fn create_3d_with_parent(
        &mut self,
        position: nara_core::Vec3,
        parent: Option<EntityUuid>,
    ) -> Option<EntityUuid> {
        let id = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).ok()?;
        let mut row = SceneEntity::new(id, "New 3D Entity");
        row.parent = parent;
        if let Err(error) = row.set(&nara_scene::spatial::Transform3d::from_translation(
            position,
        )) {
            self.warn(error.to_string());
            return None;
        }
        self.apply(EditorCommand::Create(row)).then(|| {
            self.select([id]);
            id
        })
    }

    pub fn create(
        &mut self,
        center: Vec2,
        image: Option<VfsPath>,
        parent: Option<EntityUuid>,
    ) -> Option<EntityUuid> {
        let image = if let Some(path) = image {
            let Some(asset) = self.project.asset_reference(&path) else {
                self.warn(format!("Image '{path}' is missing from the asset index"));
                return None;
            };
            Some(asset)
        } else {
            None
        };
        self.create_entity(center, image, parent)
    }

    pub fn create_image(&mut self, center: Vec2, id: AssetId) -> Option<EntityUuid> {
        let Some(hint) = self.project.asset_hint(id) else {
            self.warn(format!("Image {id} is missing from the asset index"));
            return None;
        };
        self.create_entity(center, Some(SceneAssetRecord { id, hint }), None)
    }

    fn create_entity(
        &mut self,
        center: Vec2,
        image: Option<SceneAssetRecord>,
        parent: Option<EntityUuid>,
    ) -> Option<EntityUuid> {
        if let Some(asset) = &image
            && !crate::viewport::assets::supports_image(asset.hint.as_str())
        {
            self.warn("Placement requires a PNG image. KTX2 preview is unavailable.");
            return None;
        }
        let result = (|| -> Result<_> {
            let id = EntityUuid::try_from_uuid(uuid::Uuid::new_v4())?;
            let name = image.as_ref().map_or("New Entity", |asset| {
                asset.hint.as_str().rsplit('/').next().unwrap_or("Sprite")
            });
            let mut entity = SceneEntity::new(id, name);
            entity.parent = parent;
            entity.set(&Transform2d::from_translation(center))?;
            let mut commands = Vec::new();
            if let Some(asset) = image {
                entity.set(&SpriteSource {
                    size: Vec2::splat(32.0),
                    image: Some(asset.id),
                    ..Default::default()
                })?;
                commands.push(EditorCommand::DeclareAsset(asset));
            }
            commands.push(EditorCommand::Create(entity));
            Ok((id, EditorCommand::Batch(commands)))
        })();
        match result {
            Ok((id, command)) => {
                if self.apply(command) {
                    self.select([id]);
                    Some(id)
                } else {
                    None
                }
            }
            Err(error) => {
                self.warn(error.to_string());
                None
            }
        }
    }

    pub fn delete_selection(&mut self) -> bool {
        let entities = self.session().selection().entities().to_vec();
        if entities.is_empty() {
            return false;
        }
        self.apply(EditorCommand::Delete(entities))
    }

    pub fn create_child(
        &mut self,
        position_2d: Vec2,
        position_3d: nara_core::Vec3,
        is_3d: bool,
    ) -> Option<EntityUuid> {
        let parent = self.session().selection().active();
        if is_3d {
            self.create_3d_with_parent(position_3d, parent)
        } else {
            self.create(position_2d, None, parent)
        }
    }

    pub fn duplicate_selection(&mut self) -> bool {
        let selected = self.session().selection().entities();
        if selected.is_empty() {
            return false;
        }
        let mut remap = Vec::new();
        for entity in selected {
            let Ok(id) = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()) else {
                return false;
            };
            remap.push((*entity, id));
        }
        let command = match EditorCommand::duplicate(self.session().document().scene(), &remap) {
            Ok(command) => command,
            Err(error) => {
                self.warn(error.to_string());
                return false;
            }
        };
        if !self.apply(command) {
            return false;
        }
        self.select(remap.into_iter().map(|(_, id)| id));
        true
    }

    pub fn reparent_entity(&mut self, child: EntityUuid, parent: Option<EntityUuid>) -> bool {
        if !self.apply(EditorCommand::Reparent {
            entities: vec![child],
            parent,
        }) {
            return false;
        }
        if let Some(id) = parent
            && self.hierarchy.is_collapsed(id)
        {
            self.hierarchy.toggle(id);
        }
        true
    }

    pub fn unparent_selection(&mut self) -> bool {
        let entities = self.session().selection().entities().to_vec();
        !entities.is_empty()
            && self.apply(EditorCommand::Reparent {
                entities,
                parent: None,
            })
    }

    pub fn parent_to_previous_sibling(&mut self) -> bool {
        let Some(entity) = self.session().selection().active() else {
            return false;
        };
        let scene = self.session().document().scene();
        let Some(row) = scene.entities.iter().find(|row| row.id == entity) else {
            return false;
        };
        let mut siblings: Vec<_> = scene
            .entities
            .iter()
            .filter(|candidate| {
                candidate.parent == row.parent
                    && (candidate.id == entity
                        || !self
                            .session()
                            .selection()
                            .entities()
                            .contains(&candidate.id))
            })
            .collect();
        siblings.sort_unstable_by_key(|candidate| candidate.id);
        let Some(index) = siblings.iter().position(|candidate| candidate.id == entity) else {
            return false;
        };
        let Some(parent) = index
            .checked_sub(1)
            .and_then(|index| siblings.get(index))
            .map(|row| row.id)
        else {
            return false;
        };
        self.apply(EditorCommand::Reparent {
            entities: self.session().selection().entities().to_vec(),
            parent: Some(parent),
        })
    }

    pub fn create_asset_folder(&mut self, folder: &str) -> Result<()> {
        validate_asset_path(folder)?;
        safe_asset_directory(&self.project, folder)?.sync_entries()?;
        self.asset_scan_revision += 1;
        self.refresh_assets();
        Ok(())
    }

    pub fn create_asset_document(&mut self, folder: &str, name: &str, prefab: bool) -> Result<()> {
        use std::io::Write as _;

        validate_asset_path(name)?;
        anyhow::ensure!(!name.contains('/'), "Asset name must be a single filename");
        let suffix = if prefab { ".prefab.ron" } else { ".scene.ron" };
        let filename = format!("{name}{suffix}");
        let mut directory = safe_asset_directory(&self.project, folder)?;
        let sidecar = format!("{filename}.meta");
        anyhow::ensure!(
            !directory.read_dir()?.iter().any(|entry| {
                let existing = entry.name.to_string_lossy();
                existing.eq_ignore_ascii_case(&filename) || existing.eq_ignore_ascii_case(&sidecar)
            }),
            "Asset already exists: {filename}"
        );
        let id = DocumentId::try_from_uuid(uuid::Uuid::new_v4())?;
        let source = nara_scene::authoring::SceneDocument::new(id)
            .to_ron_for_path(Path::new(&filename), &[])?;
        let mut staged = directory.stage_file(true)?;
        staged.file().write_all(source.as_bytes())?;
        staged.file().sync_all()?;
        staged.publish(&filename, false)?;
        directory.sync_entries()?;
        let selected = self.selected_asset_id();
        self.project.refresh_assets()?;
        self.update_asset_browser(selected);
        self.refresh_assets();
        Ok(())
    }

    /// Safely imports externally dropped OS files into `folder` under the project's `assets/` root.
    pub fn import_external_files(&mut self, folder: &str, paths: &[PathBuf]) -> Vec<VfsPath> {
        use std::io::Write as _;

        const MAX_DROP_BYTES: usize = 128 * 1024 * 1024;

        let mut directory = match safe_asset_directory(&self.project, folder) {
            Ok(dir) => dir,
            Err(error) => {
                self.warn(format!("Could not open target asset folder: {error:#}"));
                return Vec::new();
            }
        };
        let mut imported = Vec::new();
        for source in paths {
            let Some(name_os) = source.file_name() else {
                self.warn("Skipped dropped file with no filename");
                continue;
            };
            let Some(filename) = name_os.to_str() else {
                self.warn("Skipped dropped file with non-UTF-8 filename");
                continue;
            };
            let relative = if folder.is_empty() {
                filename.to_owned()
            } else {
                format!("{folder}/{filename}")
            };
            if filename.contains('/')
                || filename.contains('\\')
                || validate_asset_path(&relative).is_err()
            {
                self.warn(format!("Rejected unsafe dropped filename: {filename}"));
                continue;
            }
            if nara_asset::classify_authoring_filename(filename).is_none() {
                self.warn(format!("Skipped unsupported asset file type: {filename}"));
                continue;
            }
            let existing = match directory.read_dir() {
                Ok(entries) => entries,
                Err(error) => {
                    self.warn(format!("Could not inspect asset folder: {error:#}"));
                    break;
                }
            };
            let sidecar = format!("{filename}.meta");
            if existing.iter().any(|entry| {
                let existing_name = entry.name.to_string_lossy();
                existing_name.eq_ignore_ascii_case(filename)
                    || existing_name.eq_ignore_ascii_case(&sidecar)
            }) {
                self.warn(format!(
                    "Skipped conflicting asset already in folder: {filename}"
                ));
                continue;
            }
            let mut reader = match nara_core::vfs::open_regular(source) {
                Ok(file) => file,
                Err(error) => {
                    self.warn(format!(
                        "Skipped unreadable dropped file {filename}: {error}"
                    ));
                    continue;
                }
            };
            let bytes = match nara_core::vfs::read_bounded(&mut reader, MAX_DROP_BYTES) {
                Ok(bytes) => bytes,
                Err(error) => {
                    self.warn(format!("Failed to read dropped file {filename}: {error}"));
                    continue;
                }
            };
            let write_result = (|| -> Result<()> {
                let mut staged = directory.stage_file(true)?;
                staged.file().write_all(&bytes)?;
                staged.file().sync_all()?;
                staged.publish(filename, false)?;
                Ok(())
            })();
            match write_result {
                Ok(()) => {
                    if let Ok(vfs_path) = VfsPath::new(&relative) {
                        imported.push(vfs_path);
                    }
                    self.console.line(
                        DiagnosticSeverity::Info,
                        format!("Imported dropped asset: {relative}"),
                    );
                }
                Err(error) => {
                    self.warn(format!("Failed to import {filename}: {error:#}"));
                }
            }
        }
        if !imported.is_empty() {
            let _ = directory.sync_entries();
            let _ = self.project.refresh_assets();
            self.selected_asset = imported.first().cloned();
            let selected = self.selected_asset_id();
            self.update_asset_browser(selected);
            self.asset_scan_revision += 1;
            self.refresh_assets();
        }
        imported
    }

    pub fn set_visibility(&mut self, visibility: Visibility) -> bool {
        let id = ComponentTypeId::new(Visibility::COMPONENT_ID);
        let value = Visibility::type_schema().and_then(|schema| {
            Ok(SceneComponent::known(
                schema.version(),
                visibility.encode_component()?,
            ))
        });
        match value {
            Ok(value) => self.apply(EditorCommand::SetComponent {
                entities: self.session().selection().entities().to_vec(),
                component: id,
                value,
            }),
            Err(error) => {
                self.warn(error.to_string());
                false
            }
        }
    }

    /// Opens a scene or prefab in its own tab (preserving other open tabs' documents & Undo history).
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
                self.active_tab = index;
                self.request_preview_assets();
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
        if AssetKind::of(path) == AssetKind::Scene {
            self.bind_autosave(id);
        }
        Ok(self.tabs.len() - 1)
    }

    pub fn apply_to_prefab(&mut self, edit: &PrefabFieldOverride) -> bool {
        let result = (|| -> Result<()> {
            let scene = self.active_tab().id;
            let path = self
                .project
                .asset_hint(edit.prefab_id())
                .context("Missing prefab source")?;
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

    pub fn success(&mut self, message: &str) {
        self.console.push(nara_core::Diagnostic {
            severity: DiagnosticSeverity::Info,
            code: Some("editor.success".into()),
            message: message.into(),
            location: None,
        });
    }

    pub fn trust_project(&mut self) {
        self.trust = ProjectTrust::Trusted;
        self.info("Rust builds and Play enabled for this session");
    }

    pub fn asset_files_changed(&mut self, selected: Option<VfsPath>) {
        match self.project.rescan_assets() {
            Ok(()) => {
                self.selected_asset = selected;
                self.update_asset_browser(self.selected_asset_id());
            }
            Err(error) => self.warn(format!("Could not refresh Assets: {error}")),
        }
        self.refresh_assets();
        self.request_preview_assets();
    }

    pub fn refresh_assets(&mut self) {
        self.pending_reload_flags |= hot_reload::DISCOVER;
        self.retry_reload_after = None;
        if self.hot_reload.is_none() {
            self.restart_loader();
        }
    }

    pub fn request_preview_assets(&mut self) {
        self.pending_reload_flags |= hot_reload::PREVIEW;
    }

    pub fn refresh_schema(&mut self) {
        let wake = self.wake.clone();
        self.start_job(JobKind::Schema, move |project, trust| {
            Job::refresh(project.to_path_buf(), trust, wake)
        });
    }

    pub fn play(&mut self) {
        if self.session().gesture_active()
            || self.status != JobStatus::Idle
            || self.trust != ProjectTrust::Trusted
        {
            return;
        }
        if !self.live_deltas.is_empty() {
            self.post_play_review_open = true;
            return;
        }
        self.live_revision = self.live_revision.wrapping_add(1);
        self.live = live::LiveInspector::default();
        let scene = self.session().document().scene().clone();
        let prefabs = self.session().prefab_sources().clone();
        let schemas = self.session().registry().catalog().clone();
        let wake = self.wake.clone();
        self.steps = 0;
        self.live_deltas.clear();
        self.post_play_review_open = false;
        self.start_job(JobKind::Play, move |project, trust| {
            Job::play(project.to_path_buf(), scene, prefabs, schemas, trust, wake)
        });
    }

    fn start_job(
        &mut self,
        kind: JobKind,
        start: impl FnOnce(&Path, ProjectTrust) -> std::io::Result<Job>,
    ) {
        if self.status != JobStatus::Idle {
            return;
        }
        if self.trust != ProjectTrust::Trusted {
            self.warn("Trust this project before building or running its Rust code");
            return;
        }
        let directory = self.project.directory();
        match start(directory, self.trust) {
            Ok(worker) => {
                let origin = Rc::new(JobOrigin {
                    directory: directory.to_path_buf(),
                    kind,
                });
                self.job = Some(ProjectJob { origin, worker });
                self.status = match kind {
                    JobKind::Schema => JobStatus::Schema,
                    JobKind::Play => JobStatus::Building,
                };
                self.pending = None;
            }
            Err(error) => self.warn(error.to_string()),
        }
    }

    pub fn control_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn control(&mut self, control: PlayControl) {
        if self.control_pending() || !matches!(self.status, JobStatus::Running | JobStatus::Paused)
        {
            return;
        }
        if let Some(job) = &self.job {
            match job.worker.control(control) {
                Ok(()) => self.pending = Some(PendingPlayControl::Queued(control)),
                Err(error) => self.warn(format!("Could not send Play control: {error}")),
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(job) = &self.job {
            if job.origin.kind == JobKind::Schema {
                self.deferred_schema = None;
            }
            job.worker.stop();
            self.status = JobStatus::Stopping;
            self.pending = None;
        } else if self.deferred_schema.take().is_some() && self.status == JobStatus::Schema {
            self.status = JobStatus::Idle;
        }
    }

    pub fn dismiss_post_play(&mut self) {
        self.live_revision = self.live_revision.wrapping_add(1);
        self.live = live::LiveInspector::default();
        self.live_deltas.clear();
        self.post_play_review_open = false;
        self.post_play_summary.clear();
    }

    /// Drains background Schema/Play and AssetWatcher messages without blocking the UI loop.
    pub fn poll_background(&mut self, inspector_has_drafts: bool) -> bool {
        let mut changed = self.poll_job();
        changed |= self.poll_control();
        changed |= self.poll_hot_reload(inspector_has_drafts);
        changed |= self.tick_autosave(std::time::Instant::now());
        if !self.session().gesture_active() && self.deferred_schema.is_some() {
            self.publish_deferred_schema();
            changed = true;
        }
        changed
    }

    fn poll_job(&mut self) -> bool {
        let Some(job) = &self.job else { return false };
        let origin = Rc::clone(&job.origin);
        let (messages, logs) = job.worker.drain();
        let changed = !messages.is_empty() || !logs.lines.is_empty() || logs.omitted != 0;
        for message in messages {
            self.receive_job_message(message, &origin);
        }
        for line in logs.lines {
            self.console.push(line);
        }
        if logs.omitted != 0 {
            self.warn(format!("... {} log lines omitted ...", logs.omitted));
        }
        changed
    }

    fn receive_job_message(&mut self, message: Message, origin: &Rc<JobOrigin>) {
        match message {
            Message::Started(play) => self.live.play = Some(play),
            Message::Review(review) => self.review_live(*review),
            Message::Sample(sample) => self.live.sample = Some(*sample),
            Message::Schema(catalog) if self.status != JobStatus::Stopping => {
                self.deferred_schema = Some(DeferredSchema {
                    origin: Rc::clone(origin),
                    catalog,
                });
                self.publish_deferred_schema();
            }
            Message::Schema(_) => {}
            Message::Play {
                state,
                mode,
                pending,
                steps,
            } => {
                if self.status != JobStatus::Stopping {
                    self.status = match state {
                        PlayState::Starting => JobStatus::Starting,
                        PlayState::Running if mode == EditorPlayMode::External => {
                            JobStatus::RunningExternal
                        }
                        PlayState::Running => JobStatus::Running,
                        PlayState::Paused => JobStatus::Paused,
                        PlayState::Exited(_) => self.status,
                    };
                }
                self.steps = steps;
                if self.pending == Some(PendingPlayControl::Delivered) && pending.is_none() {
                    self.pending = None;
                }
            }
            Message::PlayControlResult { control, result }
                if self.pending == Some(PendingPlayControl::Queued(control)) =>
            {
                match result {
                    Ok(()) => self.pending = Some(PendingPlayControl::Delivered),
                    Err(error) => {
                        self.pending = None;
                        self.warn(error);
                    }
                }
            }
            Message::PlayControlResult { .. } => {}
            Message::Finished(result) => self.finish_job(result),
        }
    }

    fn publish_deferred_schema(&mut self) {
        if self.session().gesture_active() {
            return;
        }
        let Some(schema) = self.deferred_schema.take() else {
            return;
        };
        if self.status == JobStatus::Schema && self.job.is_none() {
            self.status = JobStatus::Idle;
        }
        if schema.origin.directory != self.project.directory()
            || self
                .job
                .as_ref()
                .is_some_and(|job| !Rc::ptr_eq(&schema.origin, &job.origin))
        {
            return;
        }
        let result = (|| -> Result<Vec<_>> {
            let registry = EditorRegistry::new(builtin_component_schemas()?, schema.catalog)?;
            Ok(self.documents.set_registry_all(registry)?)
        })();
        match result {
            Ok(diagnostics) => {
                self.success("Schema refreshed");
                self.request_preview_assets();
                for error in diagnostics {
                    self.warn(error.to_string());
                }
            }
            Err(error) => self.warn(error.to_string()),
        }
    }

    fn finish_job(&mut self, result: Result<(), String>) {
        let was_play = self
            .job
            .as_ref()
            .is_some_and(|job| job.origin.kind == JobKind::Play);
        let unexpected_exit = was_play && result.is_err() && self.status != JobStatus::Stopping;
        if let Err(error) = result {
            if self
                .deferred_schema
                .as_ref()
                .is_some_and(|schema| schema.origin.kind == JobKind::Schema)
            {
                self.deferred_schema = None;
            }
            self.console.line(DiagnosticSeverity::Error, error);
        } else if self.status == JobStatus::Stopping {
            self.info("Stopped the project process");
        }
        self.live.play = None;
        self.job = None;
        self.status = if self.deferred_schema.is_some() {
            JobStatus::Schema
        } else {
            JobStatus::Idle
        };
        self.pending = None;
        self.publish_deferred_schema();
        if was_play && !self.live_deltas.is_empty() {
            self.post_play_review_open = true;
            self.post_play_summary = if unexpected_exit {
                format!(
                    "Play ended unexpectedly with {} uncaptured live change(s). Keep them into authoring Undo or discard?",
                    self.live_deltas.len()
                )
            } else {
                format!(
                    "Play stopped with {} uncaptured live change(s). Keep them into authoring Undo or discard?",
                    self.live_deltas.len()
                )
            };
        }
    }

    fn poll_hot_reload(&mut self, inspector_has_drafts: bool) -> bool {
        let mut changed = false;
        let mut messages = Vec::new();
        if let Some(hot_reload) = &self.hot_reload {
            loop {
                match hot_reload.messages.try_recv() {
                    Ok(msg) => messages.push(msg),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        messages.push(HotReloadMessage::WorkerExited);
                        break;
                    }
                }
            }
        }
        let mut worker_exited = false;
        for message in messages {
            match message {
                HotReloadMessage::ChangesDetected(flags) => {
                    self.pending_reload_flags |= flags;
                    self.retry_reload_after = None;
                }
                HotReloadMessage::Warning(warning) => {
                    self.warn(warning);
                    changed = true;
                }
                HotReloadMessage::WorkerExited => {
                    worker_exited = true;
                }
                HotReloadMessage::Prepared(flags, result) => {
                    let result = result.map(|boxed| *boxed);
                    if let Some(hot_reload) = &mut self.hot_reload {
                        hot_reload.finish_in_flight();
                    }
                    changed |= self.apply_prepared_reload(flags, result, inspector_has_drafts);
                }
            }
        }
        if worker_exited {
            self.restart_loader();
            changed = true;
        }
        let blocked = self.session().gesture_active() || inspector_has_drafts;
        if self.pending_reload_flags != 0
            && !blocked
            && self
                .retry_reload_after
                .is_none_or(|time| std::time::Instant::now() >= time)
            && let Some(assets) = self
                .hot_reload
                .as_ref()
                .filter(|hr| !hr.is_in_flight())
                .map(HotReload::preview_assets_arc)
            && let Ok(request) = self.reload_request(self.pending_reload_flags, assets)
        {
            let flags = std::mem::take(&mut self.pending_reload_flags);
            if let Some(hot_reload) = &mut self.hot_reload
                && !hot_reload.submit_prepare(request)
            {
                self.pending_reload_flags |= flags;
                self.restart_loader();
                changed = true;
            }
        }
        changed
    }

    fn restart_loader(&mut self) {
        self.pending_reload_flags |= hot_reload::EXTERNAL;
        self.retry_reload_after = None;
        let assets = self.hot_reload.take().map(|mut old| {
            self.pending_reload_flags |= old.finish_in_flight();
            self.warn("Asset worker exited unexpectedly. Restarting hot reload.");
            old.preview_assets_arc()
        });
        match HotReload::start(
            self.project.directory().to_owned(),
            self.project.asset_directory().to_owned(),
            self.wake.clone(),
        ) {
            Ok(mut worker) => {
                if let Some(assets) = assets {
                    worker.set_assets((*assets).clone());
                }
                worker.autosave_at(self.autosave_at);
                self.hot_reload = Some(worker);
            }
            Err(error) => self.warn(format!("Could not restart hot reload: {error}")),
        }
    }

    fn reload_request(
        &self,
        flags: u8,
        assets: std::sync::Arc<PreviewAssets>,
    ) -> Result<ReloadRequest> {
        let guard = self.reload_guard();
        let external = flags & (hot_reload::EXTERNAL | hot_reload::DISCOVER) != 0;
        let sessions = guard
            .tabs
            .iter()
            .map(|tab| tab.stamp.id)
            .filter(|id| external || *id == guard.active)
            .map(|id| Ok((id, self.documents.session(id)?.snapshot_for_background()?)))
            .collect::<Result<_>>()?;
        Ok(ReloadRequest {
            guard,
            project: self.project.clone(),
            sessions,
            assets,
            flags,
            sources: self
                .documents
                .open_sources()
                .map(|(asset, scene)| (asset, scene.id))
                .collect(),
        })
    }

    fn reload_guard(&self) -> ReloadGuard {
        ReloadGuard {
            active: self.active_tab().id,
            index: self.asset_scan_revision,
            tabs: self
                .tabs
                .iter()
                .map(|tab| {
                    let session = self
                        .documents
                        .session(tab.id)
                        .expect("tab must have an open document");
                    ReloadTab {
                        stamp: session.stamp(),
                        asset: tab.opened_asset,
                        dirty: session.is_dirty(),
                        path: session.document().path().map(PathBuf::from),
                    }
                })
                .collect(),
        }
    }

    fn retry_reload(&mut self, flags: u8, error: String) -> bool {
        // Retain the strongest outstanding intent without spinning on a permanently invalid file.
        self.pending_reload_flags |= flags;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        self.retry_reload_after = Some(deadline);
        if let Some(hr) = &self.hot_reload {
            hr.retry_at(deadline);
        }
        let message = format!("Asset reload kept the current preview: {error}");
        let report = self
            .hot_reload
            .as_mut()
            .is_some_and(|hr| hr.record_error(message.clone()));
        if report {
            self.warn(message);
        }
        report
    }

    fn apply_prepared_reload(
        &mut self,
        flags: u8,
        prepared: Result<PreparedReload, String>,
        inspector_has_drafts: bool,
    ) -> bool {
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return self.retry_reload(flags, error),
        };
        if self.reload_guard() != prepared.guard
            || self.session().gesture_active()
            || inspector_has_drafts
        {
            self.pending_reload_flags |= flags;
            return false;
        }
        let index_changed = prepared.project.asset_database() != self.project.asset_database();
        let assets_changed = !self.preview_assets().same_content(&prepared.assets);
        let sources_changed = flags & (hot_reload::EXTERNAL | hot_reload::DISCOVER) != 0;
        if sources_changed {
            if let Err(error) = self
                .documents
                .reload_open_sources(prepared.disks, prepared.prefabs)
            {
                return self.retry_reload(flags, error.to_string());
            }
            // A glTF buffer can change independently of its model and the scene preview.
            self.thumbnail_revision = self.thumbnail_revision.wrapping_add(1);
        }
        self.retry_reload_after = None;
        if index_changed {
            let selected = self.selected_asset_id();
            self.project = prepared.project;
            self.update_asset_browser(selected);
        }
        if let Some(hot_reload) = &mut self.hot_reload {
            hot_reload.set_assets(prepared.assets);
        }
        if assets_changed {
            self.preview_assets_revision.0 = self.preview_assets_revision.0.wrapping_add(1);
        }
        index_changed || assets_changed || sources_changed
    }

    fn selected_asset_id(&self) -> Option<AssetId> {
        self.selected_asset
            .as_ref()
            .and_then(|path| self.project.asset_reference(path))
            .map(|asset| asset.id)
    }

    fn update_asset_browser(&mut self, selected: Option<AssetId>) {
        self.assets = self.project.assets();
        self.selected_asset = selected.and_then(|id| self.project.asset_hint(id));
        self.asset_scan_revision = self.asset_scan_revision.wrapping_add(1);
    }

    pub fn shutdown(&mut self) {
        self.clear_autosaves(false);
        self.stop();
        self.ipc = None;
        self.deferred_schema = None;
        drop(self.job.take());
        drop(self.hot_reload.take());
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        self.shutdown();
    }
}
#[cfg(test)]
pub(crate) fn copy_vault_project() -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reference-game-3d");
    let project = tempfile::tempdir().unwrap();
    std::fs::copy(root.join("nara.toml"), project.path().join("nara.toml")).unwrap();
    let assets = project.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    for file in std::fs::read_dir(root.join("assets")).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_file() {
            std::fs::copy(file.path(), assets.join(file.file_name())).unwrap();
        }
    }
    project
}

#[cfg(test)]
pub(crate) fn fixture() -> (tempfile::TempDir, Workspace) {
    let copy = crate::verify::copy_relay_project(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reference-game"),
    )
    .unwrap();
    let workspace = Workspace::open(copy.path(), ProjectTrust::Untrusted, None).unwrap();
    (copy, workspace)
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::stage_post_play_review;
