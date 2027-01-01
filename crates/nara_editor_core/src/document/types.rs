use super::*;
use crate::InspectorPatch;
use nara_reflect::{ComponentCodecError, ComponentFieldPathError};
use nara_scene::authoring::prefab::{PrefabError, PrefabOverrideError};
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

static NEXT_DOCUMENT_REVISION: AtomicU64 = AtomicU64::new(1);

/// An incarnation of the authored document and its validated projection, including after Undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DocumentRevision(pub(super) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DocumentStamp {
    pub id: DocumentId,
    pub revision: DocumentRevision,
}

impl DocumentRevision {
    pub(super) fn fresh() -> Self {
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

/// An authored document and its optional native save location.
#[derive(Clone)]
pub struct EditorDocument {
    pub(super) scene: SceneDocument,
    pub(super) workspace_managed: bool,
    #[cfg(any(unix, windows))]
    pub(super) path: Option<PathBuf>,
    #[cfg(any(unix, windows))]
    pub(super) baseline_hash: Option<[u8; 32]>,
    #[cfg(any(unix, windows))]
    pub(super) saved_scene: Option<Arc<SceneDocument>>,
    #[cfg(any(unix, windows))]
    pub(super) disk_identity: Option<disk::FileIdentity>,
    #[cfg(any(unix, windows))]
    pub(super) reload_conflict: Option<PathBuf>,
}

impl EditorDocument {
    pub(super) fn has_disk_conflict(&self) -> bool {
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

#[derive(Clone, PartialEq)]
pub(super) enum SceneProjection {
    Authored,
    AwaitingPrefabs,
    Expanded(Arc<ExpandedScene>),
}

impl SceneProjection {
    pub(super) fn admitted(expanded: Option<Arc<ExpandedScene>>) -> Self {
        expanded.map_or(Self::Authored, Self::Expanded)
    }

    pub(super) fn expanded(&self) -> Option<&Arc<ExpandedScene>> {
        match self {
            Self::Expanded(expanded) => Some(expanded),
            Self::Authored | Self::AwaitingPrefabs => None,
        }
    }

    pub(super) fn scene<'a>(&'a self, authored: &'a SceneDocument) -> &'a SceneDocument {
        self.expanded()
            .map_or(authored, |expanded| &expanded.document)
    }

    pub(super) fn replace_rows(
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
