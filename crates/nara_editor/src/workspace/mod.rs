mod assets;
mod autosave;
mod documents;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
pub(crate) use fixtures::migrate_fixture_assets;
pub mod hot_reload;
pub mod jobs;
mod live;
mod play;
mod reload;
mod save;
mod scene_ops;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc::TryRecvError,
};

use anyhow::{Context as _, Result};
use nara_core::{AssetId, DiagnosticSeverity, DocumentId, EntityUuid, Vec2, vfs::VfsPath};
use nara_editor_core::{
    AssetBrowserModel, AssetKind, CloseRequirements, ConsoleModel, DocumentStamp, EditorCommand,
    EditorError, EditorJobScheduler, EditorProject, EditorRegistry, EditorSession, HierarchyModel,
    JobLane, PrefabFieldOverride, PrefabStageBreadcrumb, PrefabStageStack, PrefabVariantSummary,
    ProjectToolStatusSnapshot, SelectionState,
    outliner::{OutlinerLens, OutlinerSnapshot},
};
use nara_editor_ipc::spatial_ai::ProposalWorkspace;
use nara_editor_play::play::{PlayControl, PlayState};
use nara_project::{EditorPlayMode, workflow::ProjectTrust};
use nara_reflect::{
    ComponentFieldPath, ComponentSchemaCatalog, ComponentTypeId, ComponentValue, Schema,
};
use nara_scene::{
    authoring::{
        SceneAssetRecord, SceneComponent, SceneEntity, SpriteSource, builtin_component_schemas,
    },
    spatial::{Transform, Visibility},
};
#[cfg(test)]
use std::fs;

use self::{
    hot_reload::{
        HotReload, HotReloadMessage, PreparedReload, ReloadGuard, ReloadRequest, ReloadTab,
    },
    jobs::{Job, Message, WakeCallback},
};
use nara_editor_viewport_wgpu::{
    AssetRevision, PreviewAssets, PreviewStamp, assets::CollisionModels,
};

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
    pub(crate) sample: nara_editor_play::play::LiveFieldSample,
    bytes: usize,
    keep_conflict: Option<DocumentStamp>,
}

pub struct DocumentTab {
    pub id: DocumentId,
    pub title: String,
    pub opened_asset: Option<AssetId>,
}

impl DocumentTab {
    pub(crate) fn is_prefab(&self) -> bool {
        matches!(
            nara_asset::classify_authoring_filename(&self.title),
            Some(nara_asset::SuffixClassification::Importer {
                importer: nara_asset::PREFAB_IMPORTER,
                ..
            })
        )
    }
}

enum Background {
    Process,
    ToolCache(ProjectToolStatusSnapshot),
    Autosave(Result<bool, String>),
    Import(Box<assets::ImportResult>),
}

type Scheduler = EditorJobScheduler<Background>;
type Submitter = nara_editor_core::JobSubmitter<Background>;

pub struct Workspace {
    scheduler: Scheduler,
    imports: std::collections::BTreeMap<u64, (String, std::sync::Arc<[PathBuf]>)>,
    retired: bool,
    retirements: jobs::RetirementTracker,
    prior_endpoint: Option<std::sync::mpsc::Receiver<()>>,
    pub project: EditorProject,
    pub tabs: Vec<DocumentTab>,
    pub active_tab: usize,
    pub documents: ProposalWorkspace,
    pub extensions: nara_editor_core::ExtensionHost,
    pub tool_status: ProjectToolStatusSnapshot,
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
    ipc: Option<nara_editor_ipc::editor_ipc::EditorControlInbox>,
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

impl Workspace {
    pub fn open(
        project_dir: &Path,
        trust: ProjectTrust,
        wake: Option<WakeCallback>,
    ) -> Result<Self> {
        Self::open_tracked(project_dir, trust, wake, Default::default())
    }

    pub(crate) fn open_tracked(
        project_dir: &Path,
        trust: ProjectTrust,
        wake: Option<WakeCallback>,
        retirements: jobs::RetirementTracker,
    ) -> Result<Self> {
        retirements.before_open(project_dir)?;
        let mut project = EditorProject::open(project_dir)
            .with_context(|| format!("Could not open project at {}", project_dir.display()))?;
        project.set_model_products(CollisionModels::default());
        let mut console = ConsoleModel::default();
        match &project.save_recovery {
            nara_editor_core::SaveRecoveryReport::Clean => {}
            nara_editor_core::SaveRecoveryReport::RolledBack(paths) => console.line(
                DiagnosticSeverity::Warning,
                format!("Recovered interrupted save of {} documents", paths.len()),
            ),
            nara_editor_core::SaveRecoveryReport::Committed(paths) => console.line(
                DiagnosticSeverity::Info,
                format!("Confirmed completed save of {} documents", paths.len()),
            ),
        };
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
            retirements.clone(),
            project.directory().to_path_buf(),
            project.asset_directory().to_path_buf(),
            wake.clone(),
        )?;
        console.line(
            DiagnosticSeverity::Info,
            format!("Opened {}", project.manifest().project.name),
        );

        let mut documents = ProposalWorkspace::new();
        let tool_status = ProjectToolStatusSnapshot::read_cache(
            project.directory(),
            &project.manifest().project.name,
            trust,
        );
        let id = documents.open_scene(session)?;
        let scheduler = Scheduler::new()?;
        scheduler.set_wake(wake.clone());
        let mut workspace = Self {
            scheduler,
            imports: Default::default(),
            retired: false,
            retirements,
            prior_endpoint: None,
            project,
            documents,
            extensions: Default::default(),
            tool_status,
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
            preview_assets_revision: AssetRevision::new(1),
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
        if workspace.tool_status.cached_tools.total > 0
            || workspace.tool_status.diagnostic.is_some()
        {
            workspace.report_tool_cache();
        }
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
        self.scheduler.set_wake(Some(wake.clone()));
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
        self.inspect_cached_tools();
    }

    pub fn inspect_cached_tools(&self) {
        let root = self.project.directory().to_owned();
        let name = self.project.manifest().project.name.clone();
        let trust = self.trust;
        self.scheduler.submitter().submit_coalesced(
            JobLane::IoBounded,
            "tool-cache",
            "Inspect cached descriptors",
            move |_| {
                Background::ToolCache(ProjectToolStatusSnapshot::read_cache(&root, &name, trust))
            },
        );
    }

    fn report_tool_cache(&mut self) {
        let summary = &self.tool_status.cached_tools;
        if let Some(reason) = &self.tool_status.diagnostic {
            self.warn(format!("Skipped .nara/tool_describe.json: {reason}"));
        } else if summary.total == 0 {
            self.info("No cached project tools");
        } else {
            let mode = if summary.untrusted_cache {
                "untrusted, cache only"
            } else {
                "cache only"
            };
            self.info(format!("Cached project tools: {} ({mode})", summary.total));
        }
    }

    pub fn job_progress(&self) -> nara_editor_core::JobProgressSnapshot {
        self.scheduler.progress_snapshot()
    }

    /// The successor may reuse the same discovery path once the old transport exits.
    pub(crate) fn replace_previous(&mut self, mut old: Workspace) {
        self.prior_endpoint = old.prior_endpoint.take();
        let endpoint = old.ipc.take();
        old.shutdown();
        if let Some(endpoint) = endpoint {
            let (finished, rx) = std::sync::mpsc::channel();
            self.prior_endpoint = Some(rx);
            let wake = self.wake.clone();
            self.retirements.reap(move || {
                drop(endpoint);
                let _ = finished.send(());
                if let Some(wake) = wake {
                    wake();
                }
            });
        }
    }

    pub fn shutdown(&mut self) {
        if std::mem::replace(&mut self.retired, true) {
            return;
        }
        let gate = self.project.publish_gate().clone();
        gate.revoke();
        let finish = self.scheduler.retire();
        self.stop();
        self.deferred_schema = None;
        drop(self.job.take());
        self.imports.clear();
        if let Some(reload) = self.hot_reload.take() {
            reload.retire();
        }
        self.retirements
            .retire_project(self.project.directory().to_owned(), gate, finish);
        self.clear_autosaves(false);
        self.ipc = None;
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
    migrate_fixture_assets(project.path()).unwrap();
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
pub(crate) fn rotation_value(angle: f32) -> ComponentValue {
    use nara_reflect::SchemaValue;
    nara_core::Quat::from_rotation_z(angle).encode().unwrap()
}
#[cfg(test)]
pub(crate) use tests::stage_post_play_review;
