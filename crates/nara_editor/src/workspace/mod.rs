pub mod hot_reload;
pub mod jobs;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc::TryRecvError,
};

use anyhow::{Context as _, Result};
use nara_core::{AssetId, DiagnosticSeverity, DocumentId, EntityUuid, Vec2, vfs::VfsPath};
use nara_editor_core::{
    AssetBrowserModel, AssetKind, ConsoleModel, EditorCommand, EditorDocument, EditorProject,
    EditorRegistry, EditorSession, HierarchyModel, PrefabApplyWorkspace, PrefabFieldOverride,
    outliner::{OutlinerLens, OutlinerSnapshot},
    play::{PlayControl, PlayState},
};
use nara_project::{EditorPlayMode, workflow::ProjectTrust};
use nara_reflect::{
    ComponentFieldPath, ComponentSchemaCatalog, ComponentTypeId, ComponentValue, Schema,
};
use nara_scene::{
    authoring::{
        SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity, SpriteSource,
        builtin_component_schemas,
    },
    spatial::{Transform2d, Visibility},
};

use self::{
    hot_reload::{HotReload, HotReloadMessage, PreparedReload, ReloadGuard, ReloadRequest},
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
}

pub struct DocumentTab {
    pub id: u64,
    pub title: String,
    pub session: EditorSession,
    pub opened_asset: Option<AssetId>,
    pub revision: u64,
}

pub struct Workspace {
    pub project: EditorProject,
    pub tabs: Vec<DocumentTab>,
    pub active_tab: usize,
    next_tab_id: u64,
    pub hierarchy: HierarchyModel,
    pub assets: AssetBrowserModel,
    pub console: ConsoleModel,
    pub selected_asset: Option<VfsPath>,
    pub status: JobStatus,
    pub steps: u64,
    pub trust: ProjectTrust,
    pub asset_scan_revision: u64,
    pub preview_assets_revision: u64,
    pub outliner_lens: OutlinerLensKind,
    pub live_deltas: BTreeMap<(EntityUuid, ComponentTypeId, ComponentFieldPath), LiveFieldDelta>,
    pub post_play_review_open: bool,
    pub post_play_summary: String,
    pending: Option<PendingPlayControl>,
    job: Option<ProjectJob>,
    deferred_schema: Option<DeferredSchema>,
    hot_reload: Option<HotReload>,
    wake: Option<WakeCallback>,
    pending_reload_flags: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutlinerLensKind {
    Spatial,
    Prefab,
}

impl Workspace {
    pub fn open(
        project_dir: &Path,
        trust: ProjectTrust,
        wake: Option<WakeCallback>,
    ) -> Result<Self> {
        let project = EditorProject::open(project_dir)
            .with_context(|| format!("Could not open project at {}", project_dir.display()))?;
        let mut console = ConsoleModel::default();
        let cached = match nara_project::workflow::read_schema_cache(project.directory()) {
            Ok(Some(catalog)) => catalog,
            Ok(None) => ComponentSchemaCatalog::default(),
            Err(error) => {
                console.line(
                    DiagnosticSeverity::Warning,
                    format!("Cached Schema skipped: {error}"),
                );
                ComponentSchemaCatalog::default()
            }
        };
        let registry = EditorRegistry::new(builtin_component_schemas()?, cached)?;

        let assets = project.assets();
        let entry_path = project.entry_scene().cloned();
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
            let id = DocumentId::try_from_uuid(uuid::Uuid::new_v4())?;
            let document = EditorDocument::new(SceneDocument::new(id))?;
            let session = EditorSession::new(document, registry);
            (session, None, "Untitled".to_owned())
        };

        let initially_empty = project.asset_database().records().next().is_none();
        let hot_reload = HotReload::start(
            project.directory().to_path_buf(),
            project.asset_directory().to_path_buf(),
            initially_empty,
            wake.clone(),
        );
        console.line(
            DiagnosticSeverity::Info,
            format!("Opened project '{}'", project.directory().display()),
        );

        Ok(Self {
            project,
            tabs: vec![DocumentTab {
                id: 1,
                title,
                session,
                opened_asset,
                revision: 1,
            }],
            active_tab: 0,
            next_tab_id: 2,
            hierarchy: HierarchyModel::default(),
            assets,
            console,
            selected_asset: None,
            status: JobStatus::Idle,
            steps: 0,
            trust,
            asset_scan_revision: 1,
            preview_assets_revision: 1,
            outliner_lens: OutlinerLensKind::Spatial,
            live_deltas: BTreeMap::new(),
            post_play_review_open: false,
            post_play_summary: String::new(),
            pending: None,
            job: None,
            deferred_schema: None,
            hot_reload: Some(hot_reload),
            wake,
            pending_reload_flags: 0,
        })
    }

    pub fn set_wake(&mut self, wake: WakeCallback) {
        if let Some(hr) = &self.hot_reload {
            hr.set_wake(std::sync::Arc::clone(&wake));
        }
        self.wake = Some(wake);
    }

    pub fn active_tab(&self) -> &DocumentTab {
        &self.tabs[self.active_tab]
    }

    pub fn active_tab_mut(&mut self) -> &mut DocumentTab {
        &mut self.tabs[self.active_tab]
    }

    pub fn session(&self) -> &EditorSession {
        &self.tabs[self.active_tab].session
    }

    pub fn session_mut(&mut self) -> &mut EditorSession {
        &mut self.tabs[self.active_tab].session
    }

    pub fn revision(&self) -> u64 {
        self.tabs[self.active_tab].revision
    }

    pub fn preview_revision(&self) -> (u64, u64) {
        (self.revision(), self.preview_assets_revision)
    }

    pub fn preview_assets(&self) -> &PreviewAssets {
        static EMPTY: std::sync::LazyLock<PreviewAssets> =
            std::sync::LazyLock::new(PreviewAssets::default);
        self.hot_reload
            .as_ref()
            .map_or(&*EMPTY, HotReload::preview_assets)
    }

    pub fn switch_tab(&mut self, tab_id: u64) -> bool {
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

    pub fn project_name(&self) -> String {
        self.project
            .directory()
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Nara Project")
            .to_owned()
    }

    pub fn delivery_summary(&self) -> String {
        let doc = self.session().document();
        let asset_count = self.project.asset_database().records().count();
        let entity_count = self.session().preview_scene().entities.len();
        let path_label = doc
            .path()
            .and_then(|p| p.strip_prefix(self.project.directory()).ok())
            .map_or_else(|| "untitled".to_owned(), |p| p.display().to_string());
        format!("{path_label} · {entity_count} entities · {asset_count} assets")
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
        self.mutate(|session| session.apply(command))
    }

    pub fn undo(&mut self) -> bool {
        self.mutate(EditorSession::undo)
    }

    pub fn redo(&mut self) -> bool {
        self.mutate(EditorSession::redo)
    }

    fn mutate(
        &mut self,
        operation: impl FnOnce(&mut EditorSession) -> Result<bool, nara_editor_core::EditorError>,
    ) -> bool {
        match operation(self.session_mut()) {
            Ok(true) => {
                let tab = self.active_tab_mut();
                tab.revision = tab.revision.wrapping_add(1);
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
        if self.session().selection().entities() == target.as_slice() {
            return false;
        }
        self.session_mut().selection_mut().replace(target);
        true
    }

    pub fn toggle_select(&mut self, entity: EntityUuid) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        let mut selected = self.session().selection().entities().to_vec();
        if let Some(pos) = selected.iter().position(|id| *id == entity) {
            selected.remove(pos);
        } else {
            selected.push(entity);
        }
        self.session_mut().selection_mut().replace(selected);
        true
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
        let target_id = self.project.asset_reference(path).map(|asset| asset.id);
        if let Some(id) = target_id
            && let Some(existing) = self
                .tabs
                .iter()
                .position(|tab| tab.opened_asset == Some(id))
        {
            self.active_tab = existing;
            self.request_preview_assets();
            return true;
        }
        let result = (|| -> Result<()> {
            if self.project.asset_reference(path).is_none() {
                self.project.refresh_assets()?;
                self.assets = self.project.assets();
            }
            let registry = self.session().registry().clone();
            let schemas = registry.catalog().components();
            let document = self.project.open_document_with(path, schemas)?;
            let prefabs = self.project.load_prefabs(document.scene(), schemas)?;
            let mut session = EditorSession::new(document, registry);
            session.set_prefabs(prefabs)?;
            let asset_id = self.project.asset_reference(path).map(|asset| asset.id);
            let title = path
                .as_str()
                .rsplit('/')
                .next()
                .unwrap_or("Scene")
                .to_owned();
            let id = self.next_tab_id;
            self.next_tab_id += 1;
            self.tabs.push(DocumentTab {
                id,
                title,
                session,
                opened_asset: asset_id,
                revision: 1,
            });
            self.active_tab = self.tabs.len() - 1;
            Ok(())
        })();
        if let Err(error) = result {
            self.warn(error.to_string());
            return false;
        }
        self.request_preview_assets();
        true
    }

    pub fn apply_to_prefab(&mut self, edit: &PrefabFieldOverride) -> bool {
        let result = (|| -> Result<bool> {
            let registry = self.session().registry().clone();
            let catalog = registry.catalog().clone();
            let expected = self.session().prefab_sources().clone();
            let prefab_id = edit.prefab_id();
            let source_doc = expected
                .get(&prefab_id)
                .cloned()
                .context("Upstream prefab source is not loaded")?;

            let mut paired = PrefabApplyWorkspace::new();
            let scene_copy = self.session().snapshot_for_background()?;
            let scene_id = paired.open_scene(scene_copy)?;
            let source_session = EditorSession::new(EditorDocument::new(source_doc)?, registry);
            let source_doc_id = paired.open_prefab(prefab_id, source_session)?;
            let plan = paired.prepare_prefab_apply(scene_id, edit)?;
            let updated_source = plan.source_after().clone();
            let _ = paired.confirm_prefab_apply(plan)?;

            self.project
                .write_prefab(prefab_id, &updated_source, &expected, &catalog)?;
            let updated_scene = paired.session(scene_id)?.snapshot_for_background()?;
            let _ = source_doc_id;
            let tab = self.active_tab_mut();
            tab.session = updated_scene;
            tab.revision = tab.revision.wrapping_add(1);
            Ok(true)
        })();
        match result {
            Ok(true) => {
                self.info("Prefab saved. Save the scene to keep the cleared override.");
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

    pub fn save(&mut self) -> bool {
        if self.session().gesture_active() {
            self.warn("Finish the current gesture before saving");
            return false;
        }
        if self.session().document().path().is_none() {
            self.warn("Use Save As inside the project asset directory for an untitled scene");
            return false;
        }
        let result = (|| -> Result<()> {
            let asset = self
                .active_tab()
                .opened_asset
                .context("Reopen this scene from Assets to restore its file identity")?;
            let previous_path = self.project.asset_hint(asset);
            let selected = self.selected_asset_id();
            let path = self
                .project
                .document_save_path(asset, self.session().document().scene().id)?;
            if self.project.asset_hint(asset) != previous_path {
                self.update_asset_browser(selected);
            }
            let mut saved = self.session().snapshot_for_background()?;
            saved.refresh_asset_hints(|id| self.project.asset_hint(id));
            saved.save_as(path)?;
            self.active_tab_mut().session = saved;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.info("Scene saved");
                true
            }
            Err(error) => {
                self.warn(format!("{error:#}"));
                false
            }
        }
    }

    pub fn has_dirty_documents(&self) -> bool {
        self.tabs.iter().any(|tab| {
            let doc = tab.session.document();
            tab.session.is_dirty()
                && (doc.path().is_some()
                    || !doc.scene().entities.is_empty()
                    || tab.session.can_undo())
        })
    }

    pub fn trust_project(&mut self) {
        self.trust = ProjectTrust::Trusted;
        self.info("Rust builds and Play enabled for this session");
    }

    pub fn refresh_assets(&mut self) {
        if let Some(hot_reload) = &self.hot_reload {
            hot_reload.request_discovery();
            return;
        }
        let selected = self.selected_asset_id();
        if let Err(error) = self.project.refresh_assets() {
            self.warn(error.to_string());
            return;
        }
        self.update_asset_browser(selected);
        let schemas = self.session().registry().catalog().components();
        match self
            .project
            .load_prefabs(self.session().document().scene(), schemas)
        {
            Ok(prefabs) => {
                if let Err(error) = self.session_mut().set_prefabs(prefabs) {
                    self.warn(error.to_string());
                } else {
                    let tab = self.active_tab_mut();
                    tab.revision = tab.revision.wrapping_add(1);
                }
            }
            Err(error) => self.warn(error.to_string()),
        }
    }

    pub fn request_preview_assets(&self) {
        if let Some(hot_reload) = &self.hot_reload {
            hot_reload.request_preview();
        }
    }

    pub fn refresh_schema(&mut self) {
        let wake = self.wake.clone();
        self.start_job(JobKind::Schema, move |project, trust| {
            Job::refresh(project.to_path_buf(), trust, wake)
        });
    }

    pub fn play(&mut self) {
        if self.session().gesture_active() {
            return;
        }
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

    pub fn keep_live_field(
        &mut self,
        entity: EntityUuid,
        component: ComponentTypeId,
        path: ComponentFieldPath,
    ) -> bool {
        let key = (entity, component, path);
        let Some(delta) = self.live_deltas.get(&key).cloned() else {
            return false;
        };
        let applied = self.apply(EditorCommand::SetField {
            entities: vec![delta.entity],
            component: delta.component,
            path: delta.path,
            value: delta.live,
        });
        if applied {
            self.live_deltas.remove(&key);
            if self.live_deltas.is_empty() {
                self.post_play_review_open = false;
            }
            self.info("Captured live Play value into authoring Undo history");
        }
        applied
    }

    pub fn keep_live_all(&mut self) -> bool {
        if self.live_deltas.is_empty() {
            return false;
        }
        let commands: Vec<EditorCommand> = self
            .live_deltas
            .values()
            .map(|delta| EditorCommand::SetField {
                entities: vec![delta.entity],
                component: delta.component.clone(),
                path: delta.path.clone(),
                value: delta.live.clone(),
            })
            .collect();
        let count = commands.len();
        if self.apply(EditorCommand::Batch(commands)) {
            self.live_deltas.clear();
            self.post_play_review_open = false;
            self.info(format!(
                "Captured {count} live Play change(s) into one authoring Undo step"
            ));
            true
        } else {
            false
        }
    }

    pub fn dismiss_post_play(&mut self) {
        self.live_deltas.clear();
        self.post_play_review_open = false;
        self.post_play_summary.clear();
    }

    /// Drains background Schema/Play and AssetWatcher messages without blocking the UI loop.
    pub fn poll_background(&mut self, inspector_has_drafts: bool) -> bool {
        let mut changed = self.poll_job();
        changed |= self.poll_hot_reload(inspector_has_drafts);
        if !self.session().gesture_active() && self.deferred_schema.is_some() {
            self.publish_deferred_schema();
            changed = true;
        }
        changed
    }

    fn poll_job(&mut self) -> bool {
        let mut changed = false;
        for _ in 0..256 {
            let Some(job) = &self.job else { break };
            let origin = Rc::clone(&job.origin);
            let message = match job.worker.messages.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.finish_job(Err("The project worker exited unexpectedly".into()));
                    changed = true;
                    break;
                }
            };
            changed = true;
            self.receive_job_message(message, &origin);
        }
        changed
    }

    fn receive_job_message(&mut self, message: Message, origin: &Rc<JobOrigin>) {
        match message {
            Message::Log(diagnostic) => self.console.push(diagnostic),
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
            let mut all_diagnostics = Vec::new();
            for tab in &mut self.tabs {
                let diagnostics = tab.session.set_registry(registry.clone())?;
                tab.revision = tab.revision.wrapping_add(1);
                all_diagnostics.extend(diagnostics);
            }
            Ok(all_diagnostics)
        })();
        match result {
            Ok(diagnostics) => {
                self.info("Schema refreshed");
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
            while let Ok(msg) = hot_reload.messages.try_recv() {
                messages.push(msg);
            }
        }
        for message in messages {
            match message {
                HotReloadMessage::ChangesDetected(flags) => {
                    self.pending_reload_flags |= flags;
                }
                HotReloadMessage::Warning(warning) => {
                    self.warn(warning);
                    changed = true;
                }
                HotReloadMessage::Prepared(result) => {
                    let result = result.map(|boxed| *boxed);
                    if let Some(hot_reload) = &mut self.hot_reload {
                        hot_reload.finish_in_flight();
                    }
                    changed |= self.apply_prepared_reload(result, inspector_has_drafts);
                }
            }
        }
        let blocked = self.session().gesture_active() || inspector_has_drafts;
        if self.pending_reload_flags != 0
            && !blocked
            && let Some(assets) = self
                .hot_reload
                .as_ref()
                .filter(|hr| !hr.is_in_flight())
                .map(HotReload::preview_assets_arc)
            && let Ok(session) = self.session().snapshot_for_background()
        {
            let flags = std::mem::take(&mut self.pending_reload_flags);
            let request = ReloadRequest {
                guard: self.reload_guard(),
                project: self.project.clone(),
                session,
                assets,
                flags,
            };
            if let Some(hot_reload) = &mut self.hot_reload {
                hot_reload.submit_prepare(request);
            }
        }
        changed
    }

    fn reload_guard(&self) -> ReloadGuard {
        let tab = self.active_tab();
        ReloadGuard {
            scene: tab.revision,
            index: self.asset_scan_revision,
            active_asset: tab.opened_asset,
            dirty: tab.session.is_dirty(),
            path: tab.session.document().path().map(PathBuf::from),
        }
    }

    fn apply_prepared_reload(
        &mut self,
        prepared: Result<PreparedReload, String>,
        inspector_has_drafts: bool,
    ) -> bool {
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                let message = format!("Asset reload kept the current preview: {error}");
                let should_warn = self
                    .hot_reload
                    .as_mut()
                    .is_some_and(|hr| hr.record_error(message.clone()));
                if should_warn {
                    self.warn(message);
                }
                return should_warn;
            }
        };
        if self.reload_guard() != prepared.guard
            || self.session().gesture_active()
            || inspector_has_drafts
        {
            self.pending_reload_flags |= 1;
            return false;
        }
        let index_changed = prepared.project.asset_database() != self.project.asset_database();
        let assets_changed = !self.preview_assets().same_content(&prepared.assets);
        let path_changed = prepared.session.document().path() != self.session().document().path();
        if index_changed {
            let selected = self.selected_asset_id();
            self.project = prepared.project;
            self.update_asset_browser(selected);
        }
        if prepared.scene_changed || path_changed {
            prepared.session.keep_selection_from(self.session());
            self.active_tab_mut().session = prepared.session;
        }
        if let Some(hot_reload) = &mut self.hot_reload {
            hot_reload.set_assets(prepared.assets);
        }
        if prepared.scene_changed {
            let tab = self.active_tab_mut();
            tab.revision = tab.revision.wrapping_add(1);
        }
        if assets_changed {
            self.preview_assets_revision = self.preview_assets_revision.wrapping_add(1);
        }
        index_changed || assets_changed || prepared.scene_changed || path_changed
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
        self.stop();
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
