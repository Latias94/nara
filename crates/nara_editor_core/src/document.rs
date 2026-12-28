#[cfg(any(unix, windows))]
use std::path::{Path, PathBuf};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nara_core::{AssetId, DocumentId, EntityUuid, vfs::VfsPath};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathError, ComponentSchema,
    ComponentTypeId, ComponentValue,
};
use nara_scene::authoring::{
    AuthoringSpatialSnapshot, SceneAssetRecord, SceneComponent, SceneDocument, SceneDocumentError,
    SceneEntity, SceneSchemaRebind,
    prefab::{ExpandedScene, PrefabError, PrefabOverrideError},
};
use thiserror::Error;

use crate::{EditorRegistry, InspectorPatch, SelectionState};

#[cfg(any(unix, windows))]
mod autosave;
mod changes;
mod clipboard;
#[cfg(any(unix, windows))]
mod disk;
#[cfg(any(unix, windows))]
pub(crate) mod journal;
#[cfg(any(unix, windows))]
pub(crate) mod lock;
#[cfg(any(unix, windows))]
pub use autosave::{AutosaveRecovery, AutosaveSnapshot, detect_autosave_recovery};
pub use changes::SceneChangeSet;
pub use clipboard::EditorClipboard;
#[cfg(any(unix, windows))]
pub use journal::{SaveRecoveryReport, recover_pending_save_journals};
mod duplicate;
mod edits;
mod gesture;
mod gizmo_lease;
pub use gizmo_lease::{GizmoLease, GizmoLeaseInfo};
mod history;
mod paired;
mod prefab_stage;
mod prefabs;
mod presets;
mod reparent;
pub use presets::EntityPreset;
pub(crate) use reparent::validate_domains;

#[cfg(any(unix, windows))]
use disk::ReadLockedDocument;
#[cfg(any(unix, windows))]
pub(crate) use disk::SceneDocumentLock;
pub use edits::contains_compact_assets;
use edits::{RowSlot, row_index, row_mut};
use gesture::ActiveGesture;
use history::{CommandHistory, ScenePatch};
#[cfg(any(unix, windows))]
pub use lock::DocumentLock;
#[cfg(any(unix, windows))]
pub use paired::{CloseRequirements, SavePlan, WorkspaceSaveError, WorkspaceSaveSummary};
pub use paired::{
    DocumentWorkspace, DocumentWorkspaceChange, DocumentWorkspaceEdit, DocumentWorkspaceObserver,
    PairedHistoryBlockReason, PairedTransactionId, PrefabApplyPlan, UndoActionStatus,
};
pub use prefab_stage::{
    MAX_PREFAB_STAGE_DEPTH, PrefabStageBreadcrumb, PrefabStageError, PrefabStageStack,
    PrefabVariantSummary,
};
pub use prefabs::{PrefabFieldOverride, PrefabLayerTarget, check_editable_field};
pub(crate) use prefabs::{prefab_references, variant_relative_path};

static NEXT_DOCUMENT_REVISION: AtomicU64 = AtomicU64::new(1);

/// An incarnation of the authored document and its validated projection, including after Undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DocumentRevision(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DocumentStamp {
    pub id: DocumentId,
    pub revision: DocumentRevision,
}

impl DocumentRevision {
    fn fresh() -> Self {
        Self(NEXT_DOCUMENT_REVISION.fetch_add(1, Ordering::Relaxed))
    }
}

/// Typed changes to an authored scene or prefab. A batch is admitted as a single edit.
#[derive(Debug, Clone)]
pub enum EditorCommand {
    DeclareAsset(SceneAssetRecord),
    Create(SceneEntity),
    Delete(Vec<EntityUuid>),
    Rename {
        entity: EntityUuid,
        name: String,
    },
    Reparent {
        entities: Vec<EntityUuid>,
        parent: Option<EntityUuid>,
    },
    SetField {
        entities: Vec<EntityUuid>,
        component: ComponentTypeId,
        path: ComponentFieldPath,
        value: ComponentValue,
    },
    PatchField {
        entities: Vec<EntityUuid>,
        component: ComponentTypeId,
        path: ComponentFieldPath,
        patch: InspectorPatch,
    },
    SetComponent {
        entities: Vec<EntityUuid>,
        component: ComponentTypeId,
        value: SceneComponent,
    },
    RemoveComponent {
        entities: Vec<EntityUuid>,
        component: ComponentTypeId,
    },
    RevertPrefabOverride(PrefabFieldOverride),
    RevertPrefabOverrideToLayer {
        edit: PrefabFieldOverride,
        target: PrefabLayerTarget,
    },
    Batch(Vec<Self>),
}

#[derive(Debug, Error)]
pub enum EditorError {
    #[error(transparent)]
    TileRules(#[from] nara_asset::tilemap::TileSetAssetError),
    #[error("Tile {0} has no terrain. Select a terrain default or rule candidate.")]
    MissingTileTerrain(u32),
    #[error(transparent)]
    Component(#[from] nara_scene::authoring::SceneComponentError),
    #[error("cannot reparent under {0}: parent world transform is singular")]
    SingularParent(EntityUuid),
    #[error("cannot preserve world pose for {0}: local transform is non-finite or requires shear")]
    UnrepresentableTransform(EntityUuid),
    #[error(
        "cannot preserve painter order for {0}: local sub-order is non-finite or loses precision"
    )]
    UnrepresentableRenderOrder(EntityUuid),
    #[error("cannot edit {0}: the edit crosses or invalidates an origin domain")]
    OriginDomainConflict(EntityUuid),
    #[error(transparent)]
    Scene(#[from] SceneDocumentError),
    #[error(transparent)]
    Prefab(#[from] PrefabError),
    #[error(transparent)]
    PrefabOverride(#[from] PrefabOverrideError),
    #[error("prefab asset {0} is not available")]
    MissingPrefab(AssetId),
    #[error("entity {0} is not an editable prefab instance")]
    NotPrefabInstance(EntityUuid),
    #[error("the prefab override changed; try again from the Inspector")]
    StalePrefabOverride,
    #[error("this edit is not available on an inherited prefab child")]
    InheritedPrefabChild,
    #[error("entity reference {0} cannot be represented in the upstream prefab")]
    PrefabReferenceScope(EntityUuid),
    #[error("the field would resolve to a different value after applying it to the prefab")]
    PrefabApplyChangedValue,
    #[error("the prefab apply override resolves to a different source entity")]
    PrefabApplyTargetChanged,
    #[error("the prefab edit would invalidate an undo or redo state: {0}")]
    PrefabHistoryWouldBreak(#[source] Box<Self>),
    #[error("prefab apply would invalidate document {document}: {source}")]
    PrefabApplyDocument {
        document: DocumentId,
        #[source]
        source: Box<Self>,
    },
    #[error("document {0} is not open")]
    DocumentNotOpen(DocumentId),
    #[error("document {0} is already open")]
    DocumentAlreadyOpen(DocumentId),
    #[error("prefab asset {0} already has an open source document")]
    PrefabAlreadyOpen(AssetId),
    #[error("the open documents changed after prefab apply was prepared")]
    StalePrefabApplyPlan,
    #[error("paired transaction {transaction:?} is blocked by {blocking_doc}: {reason:?}")]
    PairedHistoryBlocked {
        transaction: PairedTransactionId,
        blocking_doc: DocumentId,
        reason: PairedHistoryBlockReason,
    },
    #[error("saving document {document} requires saving {prerequisites:?} first")]
    SavePrerequisites {
        document: DocumentId,
        prerequisites: Vec<DocumentId>,
    },
    #[cfg(any(unix, windows))]
    #[error("save paired document {0} at its current path to preserve its on-disk dependency")]
    PairedSavePathChanged(DocumentId),
    #[error("project save journal is unavailable: {0}")]
    SaveJournal(#[source] std::io::Error),
    #[error("this document is managed by a prefab apply workspace")]
    WorkspaceManagedDocument,
    #[error(
        "field '{0}' contains an asset locator that requires a stable UUID or explicit product reference"
    )]
    NonCompactAssetReference(ComponentFieldPath),
    #[error("saving these documents would create a dependency cycle: {0:?}")]
    SaveDependencyCycle(Vec<DocumentId>),
    #[error(transparent)]
    Codec(#[from] ComponentCodecError),
    #[error(transparent)]
    FieldPath(#[from] ComponentFieldPathError),
    #[error("entity {0} does not exist")]
    MissingEntity(EntityUuid),
    #[error("could not generate a new entity UUID")]
    EntityIdUnavailable,
    #[cfg(any(unix, windows))]
    #[error("autosave failed: {0}")]
    Autosave(#[from] std::io::Error),
    #[error("entity {0} already exists")]
    DuplicateEntity(EntityUuid),
    #[error("an entity name must contain visible text")]
    EmptyName,
    #[error("'{0}' is not editable with the current Schema catalog")]
    ReadOnlyComponent(ComponentTypeId),
    #[error("field '{0}' is not editable")]
    ReadOnlyField(ComponentFieldPath),
    #[error("entity {entity} does not have component '{component}'")]
    MissingComponent {
        entity: EntityUuid,
        component: ComponentTypeId,
    },
    #[error("finish or cancel the current gesture before continuing")]
    GestureActive,
    #[error("a gizmo lease requires at least one entity")]
    EmptyGizmoLease,
    #[error("the edit extends beyond the entities held by the gizmo lease")]
    GizmoLeaseScope,
    #[error("this gesture is no longer active")]
    StaleGesture,
    #[error("a tile cell index is outside the map")]
    TileCellOutOfBounds,
    #[error("the final gizmo pose conflicts with the scene: {0}")]
    GizmoSpatialConflict(String),
    #[error("the edit would leave dangling entity references in document {document}: {entities:?}")]
    DanglingConsumerReferences {
        document: DocumentId,
        entities: Vec<EntityUuid>,
    },
    #[error("save requires a document path")]
    NoPath,
    #[cfg(any(unix, windows))]
    #[error("document '{}' changed on disk; resolve the disk changes before saving", .0.display())]
    ExternalModification(PathBuf),
    #[error("the external file has a different document ID")]
    ReloadedDocumentId,
    #[error("reloading changed sources would invalidate an undo or redo state: {0}")]
    ReloadHistoryConflict(#[source] Box<Self>),
    #[cfg(any(unix, windows))]
    #[error(
        "a pending edit to '{component}' on entity {entity} conflicts with the reloaded component"
    )]
    RedoComponentConflict {
        entity: EntityUuid,
        component: ComponentTypeId,
    },
    #[cfg(any(unix, windows))]
    #[error("a pending edit cannot preserve the asset binding for alias '@{0}'")]
    RedoAssetAliasConflict(String),
}

#[cfg(any(unix, windows))]
pub(crate) fn check_document_file(path: &Path) -> Result<(), EditorError> {
    disk::regular_metadata(path, path).map(drop)
}

/// An authored document and its optional native save location.
#[derive(Clone)]
pub struct EditorDocument {
    scene: SceneDocument,
    workspace_managed: bool,
    #[cfg(any(unix, windows))]
    path: Option<PathBuf>,
    #[cfg(any(unix, windows))]
    baseline_hash: Option<[u8; 32]>,
    #[cfg(any(unix, windows))]
    saved_scene: Option<Arc<SceneDocument>>,
    #[cfg(any(unix, windows))]
    disk_identity: Option<disk::FileIdentity>,
    #[cfg(any(unix, windows))]
    reload_conflict: Option<PathBuf>,
}

impl EditorDocument {
    fn has_disk_conflict(&self) -> bool {
        #[cfg(any(unix, windows))]
        {
            self.reload_conflict.is_some()
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }

    pub fn new(mut scene: SceneDocument) -> Result<Self, EditorError> {
        scene.validate()?;
        scene.entities.sort_unstable_by_key(|row| row.id);
        Ok(Self {
            scene,
            workspace_managed: false,
            #[cfg(any(unix, windows))]
            path: None,
            #[cfg(any(unix, windows))]
            baseline_hash: None,
            #[cfg(any(unix, windows))]
            saved_scene: None,
            #[cfg(any(unix, windows))]
            disk_identity: None,
            #[cfg(any(unix, windows))]
            reload_conflict: None,
        })
    }

    #[cfg(any(unix, windows))]
    pub fn open(path: impl AsRef<Path>) -> Result<Self, EditorError> {
        Self::open_with(path, &[])
    }

    /// Opens with built-in schemas and rebinds decodable components from the project catalog.
    #[cfg(any(unix, windows))]
    pub fn open_with(
        path: impl AsRef<Path>,
        schemas: &[ComponentSchema],
    ) -> Result<Self, EditorError> {
        let mut document = disk::open_document(path.as_ref(), &[])?;
        document.scene.resolve_unknown_components(schemas)?;
        document.saved_scene = Some(Arc::new(document.scene.clone()));
        Ok(document)
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn open_for_reload(
        path: PathBuf,
        schemas: &[ComponentSchema],
    ) -> Result<Self, EditorError> {
        DocumentLock::acquire(&path)?.read(&path, schemas)
    }

    pub fn scene(&self) -> &SceneDocument {
        &self.scene
    }

    #[cfg(any(unix, windows))]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

#[cfg(any(unix, windows))]
pub(crate) fn read_editor_source(
    path: &Path,
    schemas: &[ComponentSchema],
) -> Result<SceneDocument, EditorError> {
    let (mut scene, _, _) = disk::read_scene(path, path, &[])?;
    // Cached project schema may lag the file while the project does not compile.
    // Keep undecodable project records opaque. Built-ins are checked by `read`.
    scene.resolve_unknown_components(schemas)?;
    Ok(scene)
}

/// Synchronous scene editing with bounded Undo and Redo history for completed edits.
pub struct EditorSession {
    document: EditorDocument,
    asset_id: Option<AssetId>,
    prefabs: BTreeMap<AssetId, SceneDocument>,
    projection: SceneProjection,
    registry: EditorRegistry,
    selection: SelectionState,
    clipboard: EditorClipboard,
    #[cfg(any(unix, windows))]
    autosave: Option<autosave::AutosaveManager>,
    history: CommandHistory,
    gesture: Option<ActiveGesture>,
    #[cfg(any(unix, windows))]
    save_warning: Option<String>,
    #[cfg(any(unix, windows))]
    durability_pending: bool,
    #[cfg(any(unix, windows))]
    retained_autosaves: Vec<autosave::RetainedAutosave>,
    saved_revision: Option<u64>,
    revision: DocumentRevision,
    changes: changes::PreviewHistory,
}

/// Identifies the owner of one continuous editor gesture.
#[derive(Clone, Debug)]
pub struct EditorGesture {
    identity: Arc<()>,
    // Only ordinary external tokens own the lease. GizmoLease owns it for
    // gizmos, so copying reservation metadata cannot prolong a gesture.
    _lease: Option<Arc<()>>,
}

impl EditorGesture {
    fn identity_only(&self) -> Self {
        Self {
            identity: self.identity.clone(),
            _lease: None,
        }
    }
}

#[derive(Clone, PartialEq)]
enum SceneProjection {
    Authored,
    AwaitingPrefabs,
    Expanded(Arc<ExpandedScene>),
}

impl SceneProjection {
    fn admitted(expanded: Option<Arc<ExpandedScene>>) -> Self {
        expanded.map_or(Self::Authored, Self::Expanded)
    }

    fn expanded(&self) -> Option<&Arc<ExpandedScene>> {
        match self {
            Self::Expanded(expanded) => Some(expanded),
            Self::Authored | Self::AwaitingPrefabs => None,
        }
    }

    fn scene<'a>(&'a self, authored: &'a SceneDocument) -> &'a SceneDocument {
        self.expanded()
            .map_or(authored, |expanded| &expanded.document)
    }

    fn replace_rows(
        &mut self,
        scene: &mut SceneDocument,
        rows: impl IntoIterator<Item = (RowSlot, SceneEntity)>,
    ) {
        for (slot, row) in rows {
            if let (Self::Expanded(expanded), Some(projected)) = (&mut *self, slot.projected) {
                Arc::make_mut(expanded).document.entities[projected].clone_from(&row);
            }
            scene.entities[slot.authored] = row;
        }
    }
}

impl EditorSession {
    /// Starts a blank document with a clean history even before it has a save destination.
    pub fn new_untitled(id: DocumentId, registry: EditorRegistry) -> Result<Self, EditorError> {
        let mut session = Self::new(EditorDocument::new(SceneDocument::new(id))?, registry);
        session.saved_revision = Some(session.history.revision());
        Ok(session)
    }

    pub fn new(document: EditorDocument, registry: EditorRegistry) -> Self {
        #[cfg(any(unix, windows))]
        let saved_revision = document.path.is_some().then_some(0);
        #[cfg(not(any(unix, windows)))]
        let saved_revision = None;
        let projection = if document.scene.variant.is_some()
            || document
                .scene
                .entities
                .iter()
                .any(|row| row.prefab.is_some())
        {
            SceneProjection::AwaitingPrefabs
        } else {
            SceneProjection::Authored
        };
        Self {
            document,
            asset_id: None,
            prefabs: BTreeMap::new(),
            projection,
            registry,
            selection: SelectionState::default(),
            clipboard: EditorClipboard::default(),
            #[cfg(any(unix, windows))]
            autosave: None,
            history: CommandHistory::default(),
            gesture: None,
            #[cfg(any(unix, windows))]
            save_warning: None,
            #[cfg(any(unix, windows))]
            durability_pending: false,
            #[cfg(any(unix, windows))]
            retained_autosaves: Vec::new(),
            saved_revision,
            revision: DocumentRevision::fresh(),
            changes: Default::default(),
        }
    }

    pub fn document(&self) -> &EditorDocument {
        &self.document
    }

    /// The current scene projected through its prefab instances for selection and preview.
    pub fn preview_scene(&self) -> &SceneDocument {
        self.projection.scene(&self.document.scene)
    }

    pub fn stamp(&self) -> DocumentStamp {
        DocumentStamp {
            id: self.document.scene.id,
            revision: self.revision,
        }
    }

    pub fn revision(&self) -> DocumentRevision {
        self.revision
    }

    /// Returns the expanded preview when the document's prefab sources have been resolved.
    pub fn expanded_scene(&self) -> Option<&ExpandedScene> {
        self.projection.expanded().map(Arc::as_ref)
    }

    fn advance_revision(&mut self) {
        self.changes.clear();
        self.revision = DocumentRevision::fresh();
    }

    pub fn registry(&self) -> &EditorRegistry {
        &self.registry
    }

    pub fn set_registry(
        &mut self,
        registry: EditorRegistry,
    ) -> Result<Vec<SceneDocumentError>, EditorError> {
        self.require_idle_for_edit()?;
        let rebind = SceneSchemaRebind::new(
            self.registry.catalog().components(),
            registry.catalog().components(),
        )?;
        let mut scene = self.document.scene.clone();
        scene.validate()?;
        let mut diagnostics = rebind.rebind_rows(&mut scene.entities, &scene.assets)?;
        if let Some(variant) = &mut scene.variant {
            diagnostics.extend(rebind.rebind_rows(&mut variant.added_children, &scene.assets)?);
        }
        let mut prefabs = self.prefabs.clone();
        for prefab in prefabs.values_mut() {
            prefab.validate()?;
            diagnostics.extend(rebind.rebind_rows(&mut prefab.entities, &prefab.assets)?);
            if let Some(variant) = &mut prefab.variant {
                diagnostics
                    .extend(rebind.rebind_rows(&mut variant.added_children, &prefab.assets)?);
            }
        }
        let mut history = self.history.clone();
        history.rebind(&rebind, &scene.assets)?;
        let expanded = prefabs::expand_with_asset(&scene, self.asset_id, &prefabs, &registry)?;
        self.projection = SceneProjection::admitted(expanded);
        self.document.scene = scene;
        self.prefabs = prefabs;
        self.history = history;
        self.registry = registry;
        self.advance_revision();
        self.prune_selection();
        Ok(diagnostics)
    }

    pub fn set_prefabs(
        &mut self,
        prefabs: BTreeMap<AssetId, SceneDocument>,
    ) -> Result<(), EditorError> {
        self.require_idle_for_edit()?;
        self.projection = SceneProjection::admitted(prefabs::expand_with_asset(
            &self.document.scene,
            self.asset_id,
            &prefabs,
            &self.registry,
        )?);
        self.prefabs = prefabs;
        self.advance_revision();
        self.prune_selection();
        Ok(())
    }

    /// Captures the edit state for a background preparation. Publish only against the same
    /// local edit state, keeping the current selection when it is published.
    pub fn snapshot_for_background(&self) -> Result<Self, EditorError> {
        let mut staged = self.stage_edit();
        if let Some(owner) = staged.abandoned_gesture() {
            staged.cancel_gesture(&owner);
        }
        staged.require_idle()?;
        Ok(staged)
    }

    fn stage_edit(&self) -> Self {
        Self {
            document: self.document.clone(),
            asset_id: self.asset_id,
            prefabs: self.prefabs.clone(),
            projection: self.projection.clone(),
            registry: self.registry.clone(),
            selection: self.selection.clone(),
            clipboard: self.clipboard.clone(),
            #[cfg(any(unix, windows))]
            autosave: self.autosave.clone(),
            history: self.history.clone(),
            gesture: self.gesture.clone(),
            #[cfg(any(unix, windows))]
            save_warning: self.save_warning.clone(),
            #[cfg(any(unix, windows))]
            durability_pending: self.durability_pending,
            #[cfg(any(unix, windows))]
            retained_autosaves: self.retained_autosaves.clone(),
            saved_revision: self.saved_revision,
            revision: self.revision,
            changes: self.changes.clone(),
        }
    }

    /// Uses the same spatial revision projection as headless authoring inspection.
    pub fn authoring_snapshot(&self) -> AuthoringSpatialSnapshot {
        self.spatial_snapshot(&self.document.scene, self.expanded_scene())
    }

    fn spatial_snapshot(
        &self,
        scene: &SceneDocument,
        expanded: Option<&ExpandedScene>,
    ) -> AuthoringSpatialSnapshot {
        let schemas = self.registry.catalog();
        match expanded {
            Some(expanded) => AuthoringSpatialSnapshot::from_expanded_with_source(
                scene.id, expanded, scene, schemas,
            ),
            None => {
                AuthoringSpatialSnapshot::from_document_without_prefabs(scene.id, scene, schemas)
            }
        }
    }

    /// Reviews the prospective projection and its spatial snapshot without publishing an edit.
    pub fn preview_edit<R>(
        &self,
        command: EditorCommand,
        review: impl FnOnce(&SceneDocument, AuthoringSpatialSnapshot) -> R,
    ) -> Result<R, EditorError> {
        if let Some((source, projection)) = edits::prepare_document(
            &self.document.scene,
            &self.registry,
            &self.prefabs,
            self.projection.expanded(),
            command,
        )? {
            let snapshot = self.spatial_snapshot(&source, projection.expanded().map(Arc::as_ref));
            Ok(review(projection.scene(&source), snapshot))
        } else {
            Ok(review(self.preview_scene(), self.authoring_snapshot()))
        }
    }

    /// Preserves a live selection when an asynchronously prepared session is published.
    pub fn keep_selection_from(&mut self, current: &Self) {
        self.clipboard.clone_from(&current.clipboard);
        self.selection.clone_from(&current.selection);
        self.prune_selection();
    }

    pub fn open_document(&mut self, document: EditorDocument) -> Result<(), EditorError> {
        self.open_document_with_prefabs(document, BTreeMap::new())
    }

    pub fn open_document_with_prefabs(
        &mut self,
        document: EditorDocument,
        prefabs: BTreeMap<AssetId, SceneDocument>,
    ) -> Result<(), EditorError> {
        if self.document.workspace_managed {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        self.require_idle_for_edit()?;
        let expanded = prefabs::expand(&document.scene, &prefabs, &self.registry)?;
        #[cfg(any(unix, windows))]
        self.clear_clean_autosave()?;
        #[cfg(any(unix, windows))]
        let autosave = self.autosave.take();
        let clipboard = std::mem::take(&mut self.clipboard);
        let registry = std::mem::take(&mut self.registry);
        *self = Self::new(document, registry);
        #[cfg(any(unix, windows))]
        {
            self.autosave = autosave;
            self.refresh_autosave_path();
        }
        self.clipboard = clipboard;
        self.prefabs = prefabs;
        self.projection = SceneProjection::admitted(expanded);
        Ok(())
    }

    pub fn selection(&self) -> &SelectionState {
        &self.selection
    }

    pub fn selection_mut(&mut self) -> &mut SelectionState {
        self.poll_gizmo_lease();
        &mut self.selection
    }

    pub fn is_dirty(&self) -> bool {
        self.saved_revision != Some(self.history.revision())
            || self.gesture.as_ref().is_some_and(|gesture| {
                !gesture.abandoned() && gesture.changed(&self.document.scene)
            })
    }

    /// Chronological labels and the number of applied steps in this window.
    /// Like undo and redo, skip satisfied edits while retaining paired boundaries.
    pub fn history_window(&self, limit: usize) -> (Vec<&str>, usize) {
        let (past, future) = self.history.entries.split_at(self.history.cursor);
        let mut labels: Vec<_> = past
            .iter()
            .rev()
            .filter(|entry| entry.is_step())
            .take(limit)
            .map(|entry| entry.label())
            .collect();
        labels.reverse();
        let cursor = labels.len();
        labels.extend(
            future
                .iter()
                .filter(|entry| entry.is_step())
                .take(limit)
                .map(|entry| entry.label()),
        );
        (labels, cursor)
    }

    pub fn can_undo(&self) -> bool {
        !self.gesture_active() && self.history_index(false).is_some()
    }

    pub fn can_redo(&self) -> bool {
        !self.gesture_active() && self.history_index(true).is_some()
    }

    pub fn gesture_active(&self) -> bool {
        self.gesture
            .as_ref()
            .is_some_and(|gesture| !gesture.abandoned())
    }

    pub fn apply(&mut self, command: EditorCommand) -> Result<bool, EditorError> {
        self.require_idle_for_edit()?;
        self.apply_edit(command, false)
    }

    /// Publishes a review capture whose targets were checked against the source document.
    /// Authored rows can still be edited while unrelated mounts await prefab sources.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn apply_live_review(&mut self, command: EditorCommand) -> Result<bool, EditorError> {
        self.require_idle_for_edit()?;
        self.apply_edit(command, true)
    }

    pub fn owns_gesture(&self, owner: &EditorGesture) -> bool {
        self.gesture
            .as_ref()
            .is_some_and(|gesture| Arc::ptr_eq(&gesture.owner.identity, &owner.identity))
    }

    pub fn apply_gesture(
        &mut self,
        owner: &EditorGesture,
        command: EditorCommand,
    ) -> Result<bool, EditorError> {
        self.poll_gizmo_lease();
        if !self.owns_gesture(owner) {
            return Err(EditorError::StaleGesture);
        }
        if self
            .gizmo_lease()
            .is_some_and(|lease| !lease.allows(&command))
        {
            return Err(EditorError::GizmoLeaseScope);
        }
        self.apply_edit(command, false)
    }

    fn apply_edit(
        &mut self,
        command: EditorCommand,
        allow_unresolved_prefabs: bool,
    ) -> Result<bool, EditorError> {
        let scene = &mut self.document.scene;
        let changes;
        if let Some(slots) =
            edits::local_slots(scene, &self.projection, &command, allow_unresolved_prefabs)
        {
            let rows = edits::prepare_rows(scene, &self.registry, slots, command)?;
            if rows.is_empty() {
                return Ok(false);
            }
            let catalog = self.registry.catalog();
            if rows.iter().any(|(slot, row)| {
                reparent::domain_changed(&scene.entities[slot.authored], row, catalog)
            }) {
                let mut candidate = self.projection.scene(scene).clone();
                for (slot, row) in &rows {
                    candidate.entities[slot.projected.unwrap_or(slot.authored)].clone_from(row);
                }
                validate_domains(&candidate, catalog)?;
            }
            if let Some(gesture) = &mut self.gesture {
                gesture.record_rows(scene, &rows);
            } else {
                self.history
                    .push(ScenePatch::from_rows(rows.iter().map(|(slot, row)| {
                        (scene.entities[slot.authored].clone(), row.clone())
                    })));
            }
            changes = SceneChangeSet::updates(rows.iter().map(|(_, row)| row.id));
            self.projection.replace_rows(scene, rows);
        } else {
            let Some((after, projection)) = edits::prepare_document(
                scene,
                &self.registry,
                &self.prefabs,
                self.projection.expanded(),
                command,
            )?
            else {
                return Ok(false);
            };
            let before = std::mem::replace(scene, after);
            let previous_projection = std::mem::replace(&mut self.projection, projection);
            changes = SceneChangeSet::between(
                previous_projection.scene(&before),
                self.projection.scene(scene),
            );
            if let Some(gesture) = &mut self.gesture {
                gesture.record_document(before, previous_projection);
            } else {
                self.history.push(ScenePatch::between(&before, scene));
            }
        }
        self.publish_changes(changes);
        self.prune_selection();
        Ok(true)
    }

    pub fn begin_gesture(&mut self) -> Result<EditorGesture, EditorError> {
        self.require_idle_for_edit()?;
        let live = Arc::new(());
        let owner = EditorGesture {
            identity: Arc::new(()),
            _lease: Some(live.clone()),
        };
        self.gesture = Some(ActiveGesture::new(&owner, &live, None));
        Ok(owner)
    }

    /// Reserves the editable targets of a continuous gizmo operation until commit or cancel.
    pub fn begin_gizmo_gesture(
        &mut self,
        entities: impl IntoIterator<Item = EntityUuid>,
    ) -> Result<GizmoLease, EditorError> {
        self.begin_gizmo_gesture_for(entities.into_iter().collect(), None)
    }

    fn begin_gizmo_gesture_for(
        &mut self,
        entities: BTreeSet<EntityUuid>,
        proposal_id: Option<String>,
    ) -> Result<GizmoLease, EditorError> {
        self.require_idle_for_edit()?;
        if entities.is_empty() {
            return Err(EditorError::EmptyGizmoLease);
        }
        for &entity in &entities {
            if row_index(self.preview_scene(), entity).is_none() {
                return Err(EditorError::MissingEntity(entity));
            }
        }
        let owner = EditorGesture {
            identity: Arc::new(()),
            _lease: None,
        };
        let lease = GizmoLease::new(owner, entities, proposal_id);
        self.gesture = Some(lease.reservation());
        Ok(lease)
    }

    pub fn gizmo_lease(&self) -> Option<&GizmoLeaseInfo> {
        self.gesture.as_ref()?.gizmo.as_deref()
    }

    /// Restores the working preview if the host dropped the last lease handle.
    pub fn poll_gizmo_lease(&mut self) -> bool {
        if self.document.workspace_managed {
            return false; // The workspace also restores the consumer projections.
        }
        self.abandoned_gesture()
            .is_some_and(|owner| self.cancel_gesture(&owner))
    }

    fn abandoned_gesture(&self) -> Option<EditorGesture> {
        let gesture = self.gesture.as_ref()?;
        gesture.abandoned().then(|| gesture.owner.identity_only())
    }

    fn require_idle_for_edit(&mut self) -> Result<(), EditorError> {
        self.poll_gizmo_lease();
        self.require_idle()
    }

    pub fn end_gesture(&mut self, owner: &EditorGesture) -> bool {
        self.poll_gizmo_lease();
        if !self.owns_gesture(owner) {
            return false;
        }
        self.gesture
            .take()
            .is_some_and(|gesture| self.history.push(gesture.finish(&self.document.scene)))
    }

    pub fn cancel_gesture(&mut self, owner: &EditorGesture) -> bool {
        if !self.owns_gesture(owner) {
            return false;
        }
        let Some(gesture) = self.gesture.take() else {
            return false;
        };
        let changed = gesture.changed(&self.document.scene);
        let changes = gesture.restore(&mut self.document.scene, &mut self.projection);
        if changed {
            self.publish_changes(changes);
        }
        self.prune_selection();
        true
    }

    pub fn undo(&mut self) -> Result<bool, EditorError> {
        self.step_history(false)
    }

    pub fn redo(&mut self) -> Result<bool, EditorError> {
        self.step_history(true)
    }

    fn step_history(&mut self, forward: bool) -> Result<bool, EditorError> {
        self.require_idle_for_edit()?;
        let Some(index) = self.history_index(forward) else {
            return Ok(false);
        };
        let entry = &self.history.entries[index];
        if let Some(pair) = &entry.pair {
            let self_doc = self.document.scene.id;
            return Err(EditorError::PairedHistoryBlocked {
                transaction: pair.transaction,
                blocking_doc: pair.first_partner(self_doc).unwrap_or(self_doc),
                reason: PairedHistoryBlockReason::PartnerNotOpen,
            });
        }
        let mut scene = self.document.scene.clone();
        entry.patch().apply(&mut scene, forward);
        if !matches!(self.projection, SceneProjection::AwaitingPrefabs)
            || !entry.patch().local_rows_only()
        {
            let next = SceneProjection::admitted(prefabs::expand_with_asset(
                &scene,
                self.asset_id,
                &self.prefabs,
                &self.registry,
            )?);
            self.publish_changes(SceneChangeSet::between(
                self.preview_scene(),
                next.scene(&scene),
            ));
            self.projection = next;
        } else {
            self.publish_changes(SceneChangeSet::between(self.preview_scene(), &scene));
        }
        self.document.scene = scene;
        self.history.cursor = index + usize::from(forward);
        self.prune_selection();
        Ok(true)
    }

    fn history_index(&self, forward: bool) -> Option<usize> {
        self.history.step_index(self.history.cursor, forward)
    }

    fn require_idle(&self) -> Result<(), EditorError> {
        // A raw preview is never safe to consume until it has been restored.
        if self.gesture.is_some() {
            Err(EditorError::GestureActive)
        } else {
            Ok(())
        }
    }

    /// Refreshes informational paths for declared aliases and schema-typed references.
    pub fn refresh_asset_hints(&mut self, hint: impl Fn(AssetId) -> Option<VfsPath>) {
        self.poll_gizmo_lease();
        let scene = &mut self.document.scene;
        let mut assets = scene.assets.clone();
        let hint = |id| hint(id).filter(|path| *path != VfsPath::ROOT);
        for asset in assets.values_mut() {
            if let Some(path) = hint(asset.id) {
                asset.hint = path;
            }
        }
        let mut referenced = BTreeSet::new();
        prefabs::collect_authored_assets(scene, &self.registry, &mut referenced);
        for id in referenced {
            if let Some(path) = hint(id) {
                prefabs::declare_asset(&mut assets, SceneAssetRecord { id, hint: path });
            }
        }
        if assets == scene.assets {
            return;
        }
        if let Some(gesture) = &mut self.gesture {
            gesture.record_assets(scene, &self.projection);
        }
        if let SceneProjection::Expanded(expanded) = &mut self.projection {
            let expanded = Arc::make_mut(expanded);
            expanded.document.assets.clone_from(&assets);
            for asset in assets.values().rev() {
                expanded.asset_hints.insert(asset.id, asset.hint.clone());
            }
        }
        scene.assets = assets;
        self.advance_revision();
    }

    fn prune_selection(&mut self) {
        let preview = self.projection.scene(&self.document.scene);
        self.selection
            .retain(|entity| row_index(preview, entity).is_some());
    }
}
