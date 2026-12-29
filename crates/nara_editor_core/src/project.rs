use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fmt,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use nara_asset::{
    AssetDatabaseError, AssetMeta, AssetMetaError, AssetRecord, AssetScanError, AssetScanMode,
    AssetSourceKind, AssetSourcePath, HDR_IMAGE_IMPORTER, IMAGE_IMPORTER, MODEL_IMPORTER,
    PREFAB_IMPORTER, ProjectAssetDatabase, RAW_IMPORTER, SCENE_IMPORTER, SuffixClassification,
    classify_authoring_filename, model::is_model_extension, source::SourceDirectory,
};
use nara_core::{
    AssetId, DocumentId, ProjectWorkspaceLayout, UuidIdError,
    fs::{CanonicalPath, SafeDir},
    vfs::{DirAssetSource, VfsPath, reject_link_components_under, write_atomic},
};
use nara_manifest::{ManifestReadError, ProjectManifest, is_valid_plugin_id};
use nara_reflect::{ComponentSchema, ComponentSchemaCatalog};
use nara_scene::authoring::{
    SceneAssetRecord, SceneDocument, SceneDocumentError,
    prefab::{PrefabError, expand_prefabs_for_editor},
};
use ron::{extensions::Extensions, value::RawValue};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, MapAccess, Visitor},
};
use thiserror::Error;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::EditorSession;
use crate::{
    EditorDocument, EditorError,
    document::{DocumentLock, SceneDocumentLock, read_editor_source},
};

/// Only this phase can roll back an indexed scene's sidecar. The staging
/// handle stays open across the scene rename so its identity cannot be reused.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
struct SidecarPublished<'a>(nara_core::fs::StagedFile<'a>);

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl<'a> SidecarPublished<'a> {
    fn publish(parent: &'a SafeDir, name: &str, meta: &str) -> io::Result<Self> {
        use std::io::Write;
        let mut staged = parent.stage_file(false)?;
        staged.file().write_all(meta.as_bytes())?;
        staged.file().sync_all()?;
        staged.publish(name, false)?;
        Ok(Self(staged))
    }

    fn rollback(mut self, parent: &SafeDir, name: &str, meta: &str) -> io::Result<()> {
        use nara_core::fs::FileIdentity;
        let current = parent.open_file(name)?;
        if FileIdentity::of(&current)? == FileIdentity::of(self.0.file())?
            && read_small_file(current)? == meta
        {
            self.0.remove()?;
        }
        Ok(())
    }
}

const SMALL_FILE_LIMIT: u64 = 64 * 1024;

#[derive(Debug, Error)]
pub enum ProjectError {
    #[error(transparent)]
    Transaction(#[from] nara_asset::transaction::TxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("invalid nara.toml: {0}")]
    Manifest(#[from] ManifestReadError),
    #[error("invalid project schema labels: {0}")]
    BitmaskLabels(#[from] nara_manifest::BitmaskLabelError),
    #[error("invalid .nara/local/editor-state.ron: {0}")]
    Settings(#[from] ron::error::SpannedError),
    #[error("could not serialize .nara/local/editor-state.ron: {0}")]
    Serialize(#[from] ron::Error),
    #[error("invalid plugin ID {0:?}. Use a nonempty key without whitespace or control characters")]
    InvalidPluginId(String),
    #[error("{0} does not name an authored scene or prefab")]
    NotDocument(VfsPath),
    #[error("{0} does not name a project scene")]
    NotScene(VfsPath),
    #[error("invalid entry scene asset UUID: {0}")]
    EntryAsset(#[from] UuidIdError),
    #[error("entry scene asset {0} is missing or is not a scene")]
    InvalidEntryScene(AssetId),
    #[error("'{0}' is not a valid project asset directory")]
    AssetDirectory(String),
    #[error(transparent)]
    Assets(#[from] AssetScanError),
    #[error(transparent)]
    Sidecar(#[from] AssetMetaError),
    #[error(transparent)]
    AssetIndex(#[from] AssetDatabaseError),
    #[error("prefab asset {0} is missing or is not a prefab")]
    MissingPrefab(AssetId),
    #[error("prefab {0} has changed on disk; refresh Assets and try again")]
    PrefabChanged(AssetId),
    #[error("asset or sidecar '{}' changed on disk; refresh Assets before repairing it", .0.display())]
    AssetSidecarChanged(PathBuf),
    #[error("scene or prefab asset {0} is no longer present in the project")]
    MissingDocument(AssetId),
    #[error("more than one scene or prefab uses asset ID {0}")]
    AmbiguousDocument(AssetId),
    #[error("document {0} was replaced on disk; reopen it before saving")]
    DocumentChanged(DocumentId),
    #[error("A file already exists at {}. Choose a new filename.", .0.display())]
    DocumentExists(PathBuf),
    #[error("could not remove the new sidecar '{}' after saving failed ({save}): {source}", path.display())]
    NewDocumentCleanup {
        path: PathBuf,
        save: Box<EditorError>,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    PrefabDependent(Box<PrefabDependentError>),
    #[error(transparent)]
    AuthoredDocument(Box<AuthoredDocumentError>),
    #[error(transparent)]
    Scene(#[from] SceneDocumentError),
    #[error(transparent)]
    Document(#[from] EditorError),
}

/// A saved document that would become invalid after a prefab override is applied.
#[derive(Debug, Error)]
#[error("applying the override would leave '{}' invalid: {source}", path.display())]
pub struct PrefabDependentError {
    pub path: PathBuf,
    #[source]
    pub source: PrefabError,
}

/// An authored source that could not be read or validated.
#[derive(Debug, Error)]
#[error("could not check authored document '{}': {source}", path.display())]
pub struct AuthoredDocumentError {
    pub path: PathBuf,
    #[source]
    pub source: SceneDocumentError,
}

/// Product link queries supplied by the host's model importer. The editor core
/// owns the component semantics and needs no renderer or importer dependency.
pub trait ModelProducts: Send + Sync {
    fn select(
        &self,
        project: &EditorProject,
        source: AssetId,
        kind: crate::ColliderProduct,
    ) -> Result<nara_asset::AssetProductRef, String>;
    fn check(
        &self,
        project: &EditorProject,
        product: nara_asset::AssetProductRef,
        requirement: ModelRequirement,
    ) -> Result<(), String>;
}

#[derive(Clone, Copy, Debug)]
pub enum ModelRequirement {
    Collider(crate::ColliderProduct),
    Model { convex_hulls: bool, triangles: bool },
}

/// An opened project's tooling manifest, asset root, and saved editor entry scene.
#[derive(Clone)]
pub struct EditorProject {
    publish_gate: nara_core::fs::PublishGate,
    prefab_warning: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    pub tx_recovery: nara_asset::transaction::TxRecoveryReport,
    pub save_recovery: crate::SaveRecoveryReport,
    products: Option<std::sync::Arc<dyn ModelProducts>>,
    directory: PathBuf,
    assets: PathBuf,
    asset_prefix: AssetSourcePath,
    database: ProjectAssetDatabase,
    manifest: ProjectManifest,
    entry_scene: Option<VfsPath>,
    entry_asset: Option<AssetId>,
    plugins: BTreeMap<String, Box<RawValue>>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    #[serde(skip)]
    extensions: Extensions,
    #[serde(skip_serializing_if = "Option::is_none")]
    scene: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scene_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "plugin_settings",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    plugins: BTreeMap<String, Box<RawValue>>,
}

impl EditorProject {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self, ProjectError> {
        let directory = fs::canonicalize(directory)?;
        let tx_recovery = nara_asset::transaction::recover_pending_transactions(&directory)?;
        let manifest: ProjectManifest = nara_manifest::read_toml(
            SourceDirectory::open_root(&directory)?.open_file("nara.toml")?,
        )?;
        let asset_prefix = AssetSourcePath::new(manifest.paths.assets.as_str())
            .map_err(|_| ProjectError::AssetDirectory(manifest.paths.assets.clone()))?;
        let assets = nara_core::vfs::join_native_path(&directory, &manifest.paths.assets);
        let save_recovery = crate::recover_pending_save_journals(&directory, &assets)?;
        let settings = read_settings(&directory)?;
        let entry_asset: Option<AssetId> =
            settings.scene_id.as_deref().map(str::parse).transpose()?;
        let entry_scene = if entry_asset.is_none() {
            settings.scene.map(VfsPath::new).transpose()?
        } else {
            None
        };
        if let Some(path) = &entry_scene
            && AssetKind::of(path) != AssetKind::Scene
        {
            return Err(ProjectError::NotScene(path.clone()));
        }
        let database = ProjectAssetDatabase::scan_with_options(
            &directory,
            std::slice::from_ref(&asset_prefix),
            AssetScanMode::Discover,
            &(&manifest.paths).into(),
        )?;
        let mut project = Self {
            publish_gate: Default::default(),
            prefab_warning: Default::default(),
            tx_recovery,
            save_recovery,
            products: None,
            directory,
            assets,
            asset_prefix,
            database: ProjectAssetDatabase::default(),
            manifest,
            entry_scene,
            entry_asset,
            plugins: settings.plugins,
        };
        project.install_database(database)?;
        if let Some(id) = entry_asset
            && project.entry_scene.is_none()
        {
            return Err(ProjectError::InvalidEntryScene(id));
        }
        Ok(project)
    }

    pub fn set_model_products(&mut self, products: impl ModelProducts + 'static) {
        self.products = Some(std::sync::Arc::new(products));
    }

    pub fn collider_product(
        &self,
        source: AssetId,
        kind: crate::ColliderProduct,
    ) -> Result<nara_asset::AssetProductRef, String> {
        self.products
            .as_ref()
            .ok_or("No model importer is installed")?
            .select(self, source, kind)
    }

    pub fn product_diagnostics(
        &self,
        row: &nara_scene::authoring::SceneEntity,
    ) -> Vec<crate::CookDiagnostic> {
        use nara_reflect::Schema;
        use nara_scene::components::{Collider3dSource, ModelScene3dSource};
        let mut diagnostics = Vec::new();
        let mut check = |component: &str,
                         field: &str,
                         key: nara_asset::AssetProductRef,
                         requirement: ModelRequirement| {
            let error = match self.asset_importer(key.source_id()) {
                None => Some("missing product source or sidecar".to_owned()),
                Some(importer) if importer != nara_asset::MODEL_IMPORTER => {
                    Some(format!("wrong product kind ({importer})"))
                }
                _ if key.is_primary() != matches!(requirement, ModelRequirement::Model { .. }) => {
                    Some("wrong product kind (model vs collision subproduct)".to_owned())
                }
                _ => self
                    .products
                    .as_ref()
                    .and_then(|p| p.check(self, key, requirement).err()),
            };
            if let Some(error) = error {
                diagnostics.push(crate::CookDiagnostic {
                    entity: row.id,
                    name: row.name.clone(),
                    component: nara_reflect::ComponentTypeId::new(component),
                    message: format!("{field} · {error} ({key})"),
                });
            }
        };
        if let Ok(Some(c)) = row.typed::<Collider3dSource>()
            && let (Some(product), Some(kind)) =
                (c.mesh, crate::ColliderProduct::for_shape(&c.shape))
        {
            check(
                Collider3dSource::COMPONENT_ID,
                "mesh",
                product,
                ModelRequirement::Collider(kind),
            );
        }
        if let Ok(Some(m)) = row.typed::<ModelScene3dSource>() {
            check(
                ModelScene3dSource::COMPONENT_ID,
                "model",
                m.model,
                ModelRequirement::Model {
                    convex_hulls: m.uses_convex_hull_set(),
                    triangles: m.collider == "trimesh",
                },
            );
        }
        diagnostics
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn manifest(&self) -> &ProjectManifest {
        &self.manifest
    }

    pub fn entry_scene(&self) -> Option<&VfsPath> {
        self.entry_scene.as_ref()
    }

    /// Saved editor entry, or the delivery entry for a first launch without local settings.
    /// An explicit empty settings file preserves the user's choice to start untitled.
    pub fn startup_scene(&self) -> Option<VfsPath> {
        if self.entry_scene.is_some() || editor_state_exists(&self.directory) {
            return self.entry_scene.clone();
        }
        let entry = self.manifest.delivery.as_ref()?.scenes.first()?;
        let path = match entry {
            nara_manifest::DeliveryAsset::Id(id) => self.asset_hint(*id)?,
            nara_manifest::DeliveryAsset::Path(path) => VfsPath::new(path.as_str()).ok()?,
        };
        (AssetKind::of(&path) == AssetKind::Scene && self.asset_reference(&path).is_some())
            .then_some(path)
    }

    /// Returns a plugin's raw project-local editor settings from `.nara/local/editor-state.ron`.
    pub fn plugin_settings_ron(&self, id: &str) -> Option<&str> {
        self.plugins.get(id).map(|value| value.get_ron())
    }

    /// Saves a plugin's raw RON value, or removes the entry when `source` is `None`.
    pub fn set_plugin_settings_ron(
        &mut self,
        id: &str,
        source: Option<&str>,
    ) -> Result<(), ProjectError> {
        if !is_valid_plugin_id(id) {
            return Err(ProjectError::InvalidPluginId(id.to_owned()));
        }
        let mut settings = read_settings(&self.directory)?;
        if let Some(source) = source {
            let value = RawValue::from_ron(source)?;
            settings.plugins.insert(id.to_owned(), value.to_owned());
        } else {
            settings.plugins.remove(id);
        }
        self.write_settings(settings)
    }

    pub fn asset_source(&self) -> io::Result<DirAssetSource> {
        let source = DirAssetSource::new(&self.assets)?;
        within(source.root(), &self.directory)?;
        Ok(source)
    }

    /// Asset observation uses the configured project-relative root, including when it is empty.
    pub fn asset_directory(&self) -> &Path {
        &self.assets
    }

    pub fn asset_database(&self) -> &ProjectAssetDatabase {
        &self.database
    }

    /// Returns the importer declared by the asset's indexed sidecar.
    pub fn asset_importer(&self, id: AssetId) -> Option<&str> {
        Some(self.database.record_for_stable_id(id)?.meta()?.importer())
    }

    /// Explicitly upgrades a raw model sidecar, preserving its stable identity and settings.
    /// Returns `false` for assets that do not need this repair.
    pub fn repair_misregistered_model_sidecar(
        &mut self,
        id: AssetId,
    ) -> Result<bool, ProjectError> {
        let Some(record) = self.database.record_for_stable_id(id) else {
            return Ok(false);
        };
        let Some(meta) = record.meta().filter(|meta| meta.importer() == RAW_IMPORTER) else {
            return Ok(false);
        };
        if !record
            .path()
            .as_str()
            .rsplit_once('.')
            .is_some_and(|(_, extension)| is_model_extension(extension))
        {
            return Ok(false);
        }

        let repaired = meta.with_importer(MODEL_IMPORTER)?;
        let mut database = self.database.clone();
        database.remove_exact(record);
        database.insert(AssetRecord::from_meta(
            record.path().clone(),
            repaired.clone(),
        ))?;

        let mut asset = self.directory.clone();
        asset.extend(record.path().as_str().split('/'));
        let mut sidecar = self.directory.clone();
        sidecar.extend(record.path().meta_path().split('/'));
        if !is_exact_file(&asset) {
            return Err(ProjectError::AssetSidecarChanged(asset));
        }
        if !is_exact_file(&sidecar) {
            return Err(ProjectError::AssetSidecarChanged(sidecar));
        }
        let source = read_small(&sidecar).map_err(|error| match error.kind() {
            io::ErrorKind::InvalidData
            | io::ErrorKind::FileTooLarge
            | io::ErrorKind::NotFound
            | io::ErrorKind::InvalidInput => ProjectError::AssetSidecarChanged(sidecar.clone()),
            _ => error.into(),
        })?;
        if source != meta.as_ron() {
            return Err(ProjectError::AssetSidecarChanged(sidecar));
        }
        write_atomic(&sidecar, repaired.as_ron().as_bytes())?;
        self.database = database;
        Ok(true)
    }

    /// Duplicate a source on this project's asset mount. The browser refreshes after publication.
    pub fn duplicate_project_asset(
        &self,
        src_rel_path: &str,
        dst_rel_path: &str,
    ) -> Result<AssetId, crate::AssetFileError> {
        crate::asset_files::duplicate_project_asset(self.directory(), src_rel_path, dst_rel_path)
    }

    pub fn refresh_assets(&mut self) -> Result<(), ProjectError> {
        self.install_database(self.scan(AssetScanMode::Discover)?)
    }

    /// Rescans external changes without creating sidecars while another tool is moving files.
    pub fn rescan_assets(&mut self) -> Result<(), ProjectError> {
        self.install_database(self.scan(AssetScanMode::ReadOnly)?)
    }

    fn install_database(&mut self, database: ProjectAssetDatabase) -> Result<(), ProjectError> {
        (self.entry_scene, self.entry_asset) = self.resolve_entry(&database)?;
        self.database = database;
        Ok(())
    }

    fn resolve_entry(
        &self,
        database: &ProjectAssetDatabase,
    ) -> Result<(Option<VfsPath>, Option<AssetId>), ProjectError> {
        if let Some(id) = self.entry_asset {
            let path = database
                .record_for_stable_id(id)
                .map(|record| {
                    self.relative_asset_path(record.path())
                        .filter(|path| is_scene_record(path, record))
                        .ok_or(ProjectError::InvalidEntryScene(id))
                })
                .transpose()?;
            return Ok((path, Some(id)));
        }
        let id = match &self.entry_scene {
            Some(path) => self.entry_id_at(database, path)?,
            None => None,
        };
        Ok((self.entry_scene.clone(), id))
    }

    fn entry_id_at(
        &self,
        database: &ProjectAssetDatabase,
        path: &VfsPath,
    ) -> Result<Option<AssetId>, ProjectError> {
        let key = self.project_asset_path(path)?;
        let Some(record) = database.record_for_path(&key) else {
            return Ok(None);
        };
        if !is_scene_record(path, record) {
            return Err(ProjectError::NotScene(path.clone()));
        }
        Ok(Some(record.stable_id()))
    }

    /// Shared by all background copies of this project's current generation.
    pub fn publish_gate(&self) -> &nara_core::fs::PublishGate {
        &self.publish_gate
    }

    pub fn renew_publication(&mut self) {
        self.publish_gate.revoke();
        self.publish_gate.synchronize();
        self.publish_gate = Default::default();
    }

    fn scan(&self, mode: AssetScanMode) -> Result<ProjectAssetDatabase, ProjectError> {
        Ok(ProjectAssetDatabase::scan_guarded(
            &self.directory,
            std::slice::from_ref(&self.asset_prefix),
            mode,
            &(&self.manifest.paths).into(),
            &Default::default(),
            &self.publish_gate,
        )?)
    }

    pub fn assets(&self) -> AssetBrowserModel {
        AssetBrowserModel {
            entries: self
                .database
                .records()
                .filter_map(|record| {
                    let path = self.relative_asset_path(record.path())?;
                    Some(AssetEntry {
                        id: record.stable_id(),
                        kind: match record.source_kind() {
                            AssetSourceKind::Scene => AssetKind::Scene,
                            AssetSourceKind::Prefab => AssetKind::Prefab,
                            AssetSourceKind::Image => AssetKind::Image,
                            _ => AssetKind::File,
                        },
                        path,
                    })
                })
                .collect(),
        }
    }

    pub fn asset_reference(&self, path: &VfsPath) -> Option<SceneAssetRecord> {
        let record = self
            .database
            .record_for_path(&self.project_asset_path(path).ok()?)?;
        Some(SceneAssetRecord {
            id: record.stable_id(),
            hint: path.clone(),
        })
    }

    pub fn asset_hint(&self, id: AssetId) -> Option<VfsPath> {
        self.relative_asset_path(self.database.record_for_stable_id(id)?.path())
    }

    fn relative_asset_path(&self, path: &AssetSourcePath) -> Option<VfsPath> {
        let relative = path
            .as_str()
            .strip_prefix(self.asset_prefix.as_str())?
            .strip_prefix('/')?;
        VfsPath::new(relative).ok()
    }

    fn project_asset_path(&self, path: &VfsPath) -> io::Result<AssetSourcePath> {
        let relative = AssetSourcePath::new(path.as_str()).map_err(io::Error::other)?;
        Ok(self.asset_prefix.joined(&relative))
    }

    /// Opens a scene or prefab on the project's asset mount.
    pub fn open_document(&self, path: &VfsPath) -> Result<EditorDocument, ProjectError> {
        self.open_document_with(path, &[])
    }

    pub fn open_document_with(
        &self,
        path: &VfsPath,
        schemas: &[ComponentSchema],
    ) -> Result<EditorDocument, ProjectError> {
        if !matches!(AssetKind::of(path), AssetKind::Scene | AssetKind::Prefab) {
            return Err(ProjectError::NotDocument(path.clone()));
        }
        self.validate_bitmask_labels(schemas)?;
        Ok(EditorDocument::open_with(
            self.document_path(path)?,
            schemas,
        )?)
    }

    /// Reopens the exact sidecar identity, checking known component payloads strictly.
    pub fn reload_document(
        &self,
        id: AssetId,
        schemas: &[ComponentSchema],
    ) -> Result<EditorDocument, ProjectError> {
        self.validate_bitmask_labels(schemas)?;
        Ok(EditorDocument::open_for_reload(
            self.indexed_document_path(&self.database, id)?,
            schemas,
        )?)
    }

    fn document_path(&self, path: &VfsPath) -> Result<PathBuf, ProjectError> {
        let root = self.asset_source()?;
        let (parent, name) = path
            .as_str()
            .rsplit_once('/')
            .unwrap_or(("", path.as_str()));
        let parent = nara_core::fs::CanonicalPath::resolve_existing(
            &nara_core::vfs::join_native_path(root.root(), parent),
        )?;
        within(&parent, root.root())?;
        let physical = parent.join_portable(name);
        crate::document::check_document_file(&physical)?;
        Ok(physical)
    }

    /// Resolves a named document again before an overwrite. A move with its sidecar is accepted.
    /// The session checks the document's raw bytes when writing to the returned path.
    pub fn document_save_path(
        &mut self,
        asset: AssetId,
        document: DocumentId,
    ) -> Result<PathBuf, ProjectError> {
        let record = self
            .database
            .record_for_stable_id(asset)
            .ok_or(ProjectError::MissingDocument(asset))?;
        let kind = match record.source_kind() {
            AssetSourceKind::Scene => AssetKind::Scene,
            AssetSourceKind::Prefab => AssetKind::Prefab,
            _ => return Err(ProjectError::MissingDocument(asset)),
        };
        let previous = self
            .relative_asset_path(record.path())
            .ok_or(ProjectError::MissingDocument(asset))?;
        let source = self.asset_source()?;
        let (relative, path, meta) = match document_at(source.root(), &previous, asset, kind) {
            Some((path, meta)) => (previous.clone(), path, meta),
            None => self.find_moved_document(source.root(), asset, kind)?,
        };
        if SceneDocument::read(&path)?.id != document {
            return Err(ProjectError::DocumentChanged(document));
        }
        if relative != previous {
            let mut database = self.database.clone();
            database.remove_exact(record);
            let next = self.project_asset_path(&relative)?;
            self.remove_replaced_record(&mut database, &next, &path)?;
            database.insert(AssetRecord::from_meta(next, meta))?;
            self.install_database(database)?;
        }
        Ok(path)
    }

    fn find_moved_document(
        &self,
        asset_root: &Path,
        id: AssetId,
        kind: AssetKind,
    ) -> Result<(VfsPath, PathBuf, AssetMeta), ProjectError> {
        let source = DirAssetSource::new(&self.directory)?;
        let scan = ProjectAssetDatabase::scan_read_only_with_options(
            &source,
            std::slice::from_ref(&self.asset_prefix),
            &(&self.manifest.paths).into(),
        )?;
        if scan.errors.iter().any(|error| matches!(error,
            AssetScanError::Database(AssetDatabaseError::DuplicateStableId { stable_id, .. }) if *stable_id == id
        )) {
            return Err(ProjectError::AmbiguousDocument(id));
        }
        let relative = scan
            .database
            .record_for_stable_id(id)
            .and_then(|record| self.relative_asset_path(record.path()))
            .ok_or(ProjectError::MissingDocument(id))?;
        let (path, meta) = document_at(asset_root, &relative, id, kind)
            .ok_or(ProjectError::MissingDocument(id))?;
        Ok((relative, path, meta))
    }

    /// Writes a new scene and its stable asset ID without discovering other sources.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn save_new_scene(
        &mut self,
        session: &mut EditorSession,
        destination: &Path,
    ) -> Result<AssetId, ProjectError> {
        session.require_unmanaged()?;
        session.poll_gizmo_lease();
        let admitted = self.admit_scene_destination(destination)?;
        let journal = crate::document::journal::Journal::for_project(self)?;
        journal.require_clean()?;
        let mut staged = session.snapshot_for_background()?;
        staged.refresh_asset_hints(|id| self.asset_hint(id));
        let lock = DocumentLock::acquire(destination)?;
        let asset = self.publish_new_locked(&mut staged, &lock, &admitted)?;
        *session = staged;
        Ok(asset)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn admit_scene_destination(
        &self,
        destination: &Path,
    ) -> Result<VfsPath, ProjectError> {
        // Canonicalizing the parent erases in-root symlinks and junctions.
        self.relative_document_path(destination)?;
        let parent = destination
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let name = destination
            .file_name()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let canonical = fs::canonicalize(parent)?.join(name);
        let path = self.relative_document_path(&canonical)?;
        if AssetKind::of(&path) != AssetKind::Scene
            || path.as_str().split('/').any(|part| part.starts_with('.'))
        {
            return Err(ProjectError::NotScene(path));
        }
        Ok(path)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn publish_new_locked(
        &mut self,
        staged_session: &mut EditorSession,
        lock: &DocumentLock,
        admitted: &VfsPath,
    ) -> Result<AssetId, ProjectError> {
        let destination = lock.target();
        let filename = destination
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "use a portable scene filename")
            })?;
        let parent = destination.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "scene path has no parent")
        })?;
        let path = self.admit_scene_destination(destination)?;
        if &path != admitted {
            return Err(io::Error::other("scene destination changed during admission").into());
        }
        let folded_filename = filename.to_lowercase();
        let folded_sidecar = format!("{folded_filename}.meta");
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if name == folded_filename || name == folded_sidecar {
                return Err(ProjectError::DocumentExists(entry.path()));
            }
        }

        let mut database = self.database.clone();
        let key = self.project_asset_path(&path)?;
        let id = AssetId::try_from_uuid(nara_core::identity::try_uuid_v7()?)?;
        self.remove_replaced_record(&mut database, &key, destination)?;
        let meta = format!("AssetMeta(id: \"{id}\", importer: \"nara.scene\", settings: ())\n");
        database.insert(AssetRecord::from_meta(key, AssetMeta::from_ron(&meta)?))?;
        let entry = self.resolve_entry(&database)?;

        let staged_scene = staged_session.stage_new_admitted(destination)?;
        let name = format!("{filename}.meta");
        let directory = SafeDir::open_root(parent)?;
        let sidecar = SidecarPublished::publish(&directory, &name, &meta)?;
        if let Err(save) = staged_session.publish_new_locked(destination, staged_scene, lock) {
            if let Err(source) = sidecar.rollback(&directory, &name, &meta)
                && source.kind() != io::ErrorKind::NotFound
            {
                return Err(ProjectError::NewDocumentCleanup {
                    path: parent.join(name),
                    save: Box::new(save),
                    source,
                });
            }
            return Err(save.into());
        }
        self.database = database;
        (self.entry_scene, self.entry_asset) = entry;
        Ok(id)
    }

    fn remove_replaced_record(
        &self,
        database: &mut ProjectAssetDatabase,
        key: &AssetSourcePath,
        destination: &Path,
    ) -> io::Result<()> {
        let Some(previous) = database.record_for_path_ignoring_case(key).cloned() else {
            return Ok(());
        };
        if previous.path() != key {
            let old_path =
                nara_core::vfs::join_native_path(&self.directory, previous.path().as_str());
            match nara_core::fs::CanonicalPath::resolve_existing(&old_path) {
                Ok(actual) if !nara_core::vfs::same_path(&actual, destination) => return Ok(()),
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        database.remove_exact(&previous);
        Ok(())
    }

    pub fn relative_document_path(&self, path: &Path) -> io::Result<VfsPath> {
        let root = self.asset_source()?;
        // Check the submitted spelling before resolution can hide a link or traversal.
        if path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        reject_link_components_under(root.root(), path)?;
        let relative = CanonicalPath::resolve_existing(root.root())?
            .relative_path(&CanonicalPath::resolve(path)?)
            .ok_or(io::ErrorKind::PermissionDenied)?
            .iter()
            .map(|part| part.to_str().ok_or(io::ErrorKind::InvalidInput))
            .collect::<Result<Vec<_>, _>>()?
            .join("/");
        VfsPath::new(relative)
    }

    /// Parses only prefabs reachable from the active document.
    pub fn load_prefabs(
        &self,
        scene: &SceneDocument,
        schemas: &[ComponentSchema],
    ) -> Result<BTreeMap<AssetId, SceneDocument>, ProjectError> {
        self.validate_bitmask_labels(schemas)?;
        self.load_prefabs_using([scene], &BTreeMap::new(), |path| {
            read_editor_source(path, schemas)
        })
    }

    /// Parses changed prefab sources strictly against the same schema as the preview.
    pub fn reload_prefabs(
        &self,
        scene: &SceneDocument,
        schemas: &[ComponentSchema],
    ) -> Result<BTreeMap<AssetId, SceneDocument>, ProjectError> {
        self.reload_workspace_prefabs([scene], schemas, &BTreeMap::new())
    }

    /// Reads one dependency graph for a workspace cut, using its staged open prefab sources.
    pub fn reload_workspace_prefabs<'a>(
        &self,
        scenes: impl IntoIterator<Item = &'a SceneDocument>,
        schemas: &[ComponentSchema],
        open: &BTreeMap<AssetId, &SceneDocument>,
    ) -> Result<BTreeMap<AssetId, SceneDocument>, ProjectError> {
        self.validate_bitmask_labels(schemas)?;
        self.load_prefabs_using(scenes, open, |path| {
            DocumentLock::acquire(path)?.read_scene(path, schemas)
        })
    }

    fn validate_bitmask_labels(&self, schemas: &[ComponentSchema]) -> Result<(), ProjectError> {
        self.manifest
            .validate_bitmasks(schemas)
            .map_err(ProjectError::from)
    }

    fn load_prefabs_using<'a>(
        &self,
        scenes: impl IntoIterator<Item = &'a SceneDocument>,
        open: &BTreeMap<AssetId, &SceneDocument>,
        read: impl Fn(&Path) -> Result<SceneDocument, EditorError>,
    ) -> Result<BTreeMap<AssetId, SceneDocument>, ProjectError> {
        let mut pending = scenes
            .into_iter()
            .flat_map(crate::document::prefab_references)
            .collect::<Vec<_>>();
        let mut prefabs = BTreeMap::new();
        while let Some(id) = pending.pop() {
            if let std::collections::btree_map::Entry::Vacant(entry) = prefabs.entry(id) {
                let prefab = if let Some(&scene) = open.get(&id) {
                    scene.clone()
                } else {
                    let path = self.prefab_path(&self.database, id)?;
                    read(&path).map_err(|error| authored_document_error(&path, error))?
                };
                pending.extend(crate::document::prefab_references(&prefab));
                entry.insert(prefab);
            }
        }
        Ok(prefabs)
    }

    /// Checks for external changes before publishing an upstream edit.
    pub fn write_prefab(
        &self,
        id: AssetId,
        prefab: &SceneDocument,
        expected: &BTreeMap<AssetId, SceneDocument>,
        catalog: &ComponentSchemaCatalog,
    ) -> Result<(), ProjectError> {
        self.write_prefab_with_warning(id, prefab, expected, catalog)
            .map(drop)
    }

    /// Durability diagnostic from the last published prefab, including writes
    /// through the unit-returning API. Failed admission leaves it unchanged.
    pub fn last_prefab_save_warning(&self) -> Option<String> {
        self.prefab_warning
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns a warning when the replacement is visible but not yet durable.
    pub fn write_prefab_with_warning(
        &self,
        id: AssetId,
        prefab: &SceneDocument,
        expected: &BTreeMap<AssetId, SceneDocument>,
        catalog: &ComponentSchemaCatalog,
    ) -> Result<Option<String>, ProjectError> {
        let journal = crate::document::journal::Journal::for_project(self)?;
        journal.require_clean()?;
        let index = self.scan(AssetScanMode::ReadOnly)?;
        let schemas = catalog.components();
        let path = self.prefab_path(&index, id)?;
        if !expected.contains_key(&id) {
            return Err(ProjectError::PrefabChanged(id));
        }
        let lock = DocumentLock::acquire(&path)?;
        let baseline = EditorDocument::open_with(&path, schemas)
            .map_err(|error| authored_document_error(&path, error))?;
        let mut files = BTreeMap::new();
        let mut dependents = BTreeMap::<_, Vec<_>>::new();
        for record in index.records() {
            let is_prefab = match record.source_kind() {
                AssetSourceKind::Prefab => true,
                AssetSourceKind::Scene => false,
                _ => continue,
            };
            let asset = record.stable_id();
            let dependent_path = self.indexed_document_path(&index, asset)?;
            let source = if asset == id {
                baseline.scene().clone()
            } else {
                read_editor_source(&dependent_path, schemas)
                    .map_err(|error| authored_document_error(&dependent_path, error))?
            };
            for target in crate::document::prefab_references(&source) {
                dependents.entry(target).or_default().push(asset);
            }
            files.insert(asset, (dependent_path, is_prefab, source));
        }
        for (&asset, document) in expected {
            let (_, _, current) = files
                .get(&asset)
                .filter(|(_, is_prefab, _)| *is_prefab)
                .ok_or(ProjectError::MissingPrefab(asset))?;
            if current.to_ron_with(schemas)? != document.to_ron_with(schemas)? {
                return Err(ProjectError::PrefabChanged(asset));
            }
        }

        // The upstream edit is persisted before the current scene's next Save. Check the actual
        // on-disk dependents too, including the overrides they still carry.
        let mut pending = vec![id];
        let mut visited = BTreeSet::new();
        while let Some(asset) = pending.pop() {
            if !visited.insert(asset) {
                continue;
            }
            if let Some(children) = dependents.get(&asset) {
                pending.extend(children);
            }
            let (dependent_path, _, source) = files
                .get(&asset)
                .ok_or(ProjectError::MissingDocument(asset))?;
            let document = if asset == id { prefab } else { source };
            let expanded = expand_prefabs_for_editor(document, catalog, |target| {
                if target == id {
                    return Ok(prefab.clone());
                }
                files
                    .get(&target)
                    .filter(|(_, is_prefab, _)| *is_prefab)
                    .map(|(_, _, source)| source.clone())
                    .ok_or(ProjectError::MissingPrefab(target))
            })
            .map_err(|source| {
                ProjectError::PrefabDependent(Box::new(PrefabDependentError {
                    path: dependent_path.clone(),
                    source,
                }))
            })?;
            crate::document::validate_domains(&expanded.document, catalog)?;
        }
        let published = lock
            .replace_document(&path, &baseline, prefab, schemas)
            .map_err(|error| match error {
                EditorError::ExternalModification(_) => ProjectError::PrefabChanged(id),
                error => ProjectError::from(error),
            })?;
        let warning = published.warning(&path);
        self.prefab_warning
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&warning);
        Ok(warning)
    }

    fn prefab_path(
        &self,
        index: &ProjectAssetDatabase,
        id: AssetId,
    ) -> Result<PathBuf, ProjectError> {
        if index
            .record_for_stable_id(id)
            .is_none_or(|record| record.source_kind() != &AssetSourceKind::Prefab)
        {
            return Err(ProjectError::MissingPrefab(id));
        }
        self.indexed_document_path(index, id)
    }

    fn indexed_document_path(
        &self,
        index: &ProjectAssetDatabase,
        id: AssetId,
    ) -> Result<PathBuf, ProjectError> {
        let record = index
            .record_for_stable_id(id)
            .filter(|record| {
                matches!(
                    record.source_kind(),
                    AssetSourceKind::Scene | AssetSourceKind::Prefab
                )
            })
            .ok_or(ProjectError::MissingDocument(id))?;
        let path = self
            .relative_asset_path(record.path())
            .ok_or(ProjectError::MissingDocument(id))?;
        self.document_path(&path)
    }

    pub fn set_entry_scene(&mut self, scene: Option<VfsPath>) -> Result<(), ProjectError> {
        let asset = if let Some(path) = &scene {
            if AssetKind::of(path) != AssetKind::Scene {
                return Err(ProjectError::NotScene(path.clone()));
            }
            self.open_document(path)?;
            self.entry_id_at(&self.database, path)?
        } else {
            None
        };
        let mut settings = read_settings(&self.directory)?;
        settings.scene = scene.as_ref().map(ToString::to_string);
        settings.scene_id = asset.map(|asset| asset.to_string());
        self.write_settings(settings)?;
        self.entry_scene = scene;
        self.entry_asset = asset;
        Ok(())
    }

    fn write_settings(&mut self, settings: Settings) -> Result<(), ProjectError> {
        let config = ron::ser::PrettyConfig::default().extensions(settings.extensions);
        let mut text = ron::ser::to_string_pretty(&settings, config)?;
        text.push('\n');
        if text.len() as u64 > SMALL_FILE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!(
                    "{} exceeds 64 KiB",
                    ProjectWorkspaceLayout::EDITOR_STATE_REL
                ),
            )
            .into());
        }
        // A standalone raw value and the same value inside Settings use different recursion depths.
        let settings = parse_settings(&text)?;
        let local = SafeDir::open_root(&self.directory)?
            .ensure_durable_nested_dir(ProjectWorkspaceLayout::LOCAL_COMPONENTS)?;
        local.write_atomic(
            ProjectWorkspaceLayout::EDITOR_STATE_FILE,
            text.as_bytes(),
            false,
        )?;
        self.plugins = settings.plugins;
        Ok(())
    }
}

fn editor_state_exists(directory: &Path) -> bool {
    SafeDir::open_root(directory)
        .and_then(|root| root.open_nested_dir(ProjectWorkspaceLayout::LOCAL_COMPONENTS))
        .and_then(|local| local.file_entry(ProjectWorkspaceLayout::EDITOR_STATE_FILE))
        .is_ok()
}

fn read_settings(directory: &Path) -> Result<Settings, ProjectError> {
    let root = SafeDir::open_root(directory)?;
    let local = match root.open_nested_dir(ProjectWorkspaceLayout::LOCAL_COMPONENTS) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Settings::default()),
        Err(error) => return Err(error.into()),
    };
    let file = match local.open_file(ProjectWorkspaceLayout::EDITOR_STATE_FILE) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Settings::default()),
        Err(error) => return Err(error.into()),
    };
    let source = read_small_file(file)?;
    Ok(parse_settings(&source)?)
}

fn parse_settings(source: &str) -> Result<Settings, ron::error::SpannedError> {
    let mut deserializer = ron::Deserializer::from_str(source)?;
    let extensions = deserializer.extensions();
    let mut settings =
        Settings::deserialize(&mut deserializer).map_err(|error| deserializer.span_error(error))?;
    deserializer
        .end()
        .map_err(|error| deserializer.span_error(error))?;
    settings.extensions = extensions;
    Ok(settings)
}

fn plugin_settings<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Box<RawValue>>, D::Error> {
    struct PluginSettings;

    impl<'de> Visitor<'de> for PluginSettings {
        type Value = BTreeMap<String, Box<RawValue>>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map of plugin IDs to RON values")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut settings = BTreeMap::new();
            while let Some(id) = map.next_key::<String>()? {
                if !is_valid_plugin_id(&id) {
                    return Err(M::Error::custom(ProjectError::InvalidPluginId(id)));
                }
                match settings.entry(id) {
                    Entry::Vacant(entry) => entry.insert(map.next_value()?),
                    Entry::Occupied(entry) => {
                        return Err(M::Error::custom(format!(
                            "duplicate plugin ID {:?}",
                            entry.key()
                        )));
                    }
                };
            }
            Ok(settings)
        }
    }

    deserializer.deserialize_map(PluginSettings)
}

fn is_scene_record(path: &VfsPath, record: &AssetRecord) -> bool {
    AssetKind::of(path) == AssetKind::Scene && record.source_kind() == &AssetSourceKind::Scene
}

fn authored_document_error(path: &Path, error: EditorError) -> ProjectError {
    match error {
        EditorError::Scene(source) => {
            ProjectError::AuthoredDocument(Box::new(AuthoredDocumentError {
                path: path.to_owned(),
                source,
            }))
        }
        error => error.into(),
    }
}

fn document_at(
    root: &Path,
    path: &VfsPath,
    id: AssetId,
    kind: AssetKind,
) -> Option<(PathBuf, AssetMeta)> {
    if AssetKind::of(path) != kind {
        return None;
    }
    let mut document = root.to_path_buf();
    document.extend(path.as_str().split('/'));
    let sidecar = document.with_file_name(format!("{}.meta", document.file_name()?.to_str()?));
    if !is_exact_file(&sidecar) {
        return None;
    }
    let meta = AssetMeta::from_ron(read_small(&sidecar).ok()?).ok()?;
    let matches_kind = matches!(
        (kind, meta.source_kind()),
        (AssetKind::Scene, AssetSourceKind::Scene) | (AssetKind::Prefab, AssetSourceKind::Prefab)
    );
    (meta.id() == id && matches_kind && is_exact_file(&document)).then_some((document, meta))
}

fn is_exact_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && !nara_core::fs::is_link(&metadata))
        && nara_core::fs::CanonicalPath::resolve_existing(path)
            .is_ok_and(|resolved| nara_core::vfs::same_path(&resolved, path))
}

fn read_small(path: &Path) -> io::Result<String> {
    if !path.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    read_small_file(File::open(path)?)
}

fn read_small_file(file: File) -> io::Result<String> {
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut text = String::new();
    file.take(SMALL_FILE_LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > SMALL_FILE_LIMIT {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(text)
}

fn within(candidate: &Path, root: &Path) -> io::Result<()> {
    if !nara_core::fs::CanonicalPath::resolve_existing(root)?
        .contains(&nara_core::fs::CanonicalPath::resolve(candidate)?)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetKind {
    Scene,
    Prefab,
    Image,
    File,
}

impl AssetKind {
    pub fn of(path: &VfsPath) -> Self {
        match classify_authoring_filename(path.as_str()) {
            Some(SuffixClassification::Importer {
                importer: SCENE_IMPORTER,
                ..
            }) => Self::Scene,
            Some(SuffixClassification::Importer {
                importer: PREFAB_IMPORTER,
                ..
            }) => Self::Prefab,
            Some(SuffixClassification::Importer {
                importer: IMAGE_IMPORTER | HDR_IMAGE_IMPORTER,
                ..
            })
            | Some(SuffixClassification::UnsupportedDiscovery { suffix: "ktx2" }) => Self::Image,
            _ => Self::File,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AssetEntry {
    pub id: AssetId,
    pub path: VfsPath,
    pub kind: AssetKind,
}

#[derive(Debug, Clone, Default)]
pub struct AssetBrowserModel {
    entries: Vec<AssetEntry>,
}

impl AssetBrowserModel {
    pub fn entries(&self) -> &[AssetEntry] {
        &self.entries
    }
}

#[cfg(all(test, windows))]
#[test]
fn document_path_resolves_nested_assets_and_scenes_from_a_verbatim_root() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    assert!(root.to_string_lossy().starts_with(r"\\?\"));
    fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'Fixture'\nversion = '1.0.0'\n[paths]\nassets = 'content/assets'\n",
    )
    .unwrap();
    let zone = root
        .join("content")
        .join("assets")
        .join("levels")
        .join("zone1");
    fs::create_dir_all(&zone).unwrap();
    let path = zone.join("main.scene.ron");
    SceneDocument::new("f2ccaa32-1010-7000-8000-000000000001".parse().unwrap())
        .write(&path)
        .unwrap();
    let project = EditorProject::open(&root).unwrap();
    assert_eq!(
        project
            .document_path(&VfsPath::new("levels/zone1/main.scene.ron").unwrap())
            .unwrap(),
        path
    );
}
