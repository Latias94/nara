#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::io::Write as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
#[cfg(any(unix, windows))]
use std::{
    io,
    path::{Path, PathBuf},
};

use nara_core::{AssetId, DocumentId, EntityUuid, vfs::AssetPath};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathError, ComponentSchema,
    ComponentTypeId, ComponentValue,
};
use nara_scene::authoring::{
    SceneAsset, SceneComponent, SceneDocument, SceneDocumentError, SceneEntity, SceneSchemaRebind,
    prefab::{ExpandedScene, PrefabError, PrefabOverrideError},
};
#[cfg(any(unix, windows))]
use nara_scene::authoring::{document_digest, read_document_digest};
use thiserror::Error;

use crate::{EditorRegistry, InspectorPatch, SelectionState};

mod edits;
mod gesture;
mod history;
mod paired;
mod prefabs;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) use edits::compact_assets;
use edits::{RowSlot, row_index, row_mut};
use gesture::ActiveGesture;
use history::{CommandHistory, ScenePatch};
pub use paired::{
    PairedHistoryBlockReason, PairedTransactionId, PrefabApplyPlan, PrefabApplyWorkspace,
};
pub use prefabs::PrefabFieldOverride;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) use prefabs::check_editable_field;

static NEXT_DOCUMENT_REVISION: AtomicU64 = AtomicU64::new(1);

/// An incarnation of the authored document and its validated projection, including after Undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DocumentRevision(u64);

impl DocumentRevision {
    fn fresh() -> Self {
        Self(NEXT_DOCUMENT_REVISION.fetch_add(1, Ordering::Relaxed))
    }
}

/// Typed changes to an authored scene or prefab. A batch is admitted as a single edit.
#[derive(Debug, Clone)]
pub enum EditorCommand {
    DeclareAsset(SceneAsset),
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
    Batch(Vec<Self>),
}

#[derive(Debug, Error)]
pub enum EditorError {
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
    #[error("applying the override would invalidate an undo state: {0}")]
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
    #[error("this document is managed by a prefab apply workspace")]
    WorkspaceManagedDocument,
    #[error(
        "field '{0}' contains an asset locator that requires a stable UUID or explicit product reference"
    )]
    NonCompactAssetReference(ComponentFieldPath),
    #[error("saving these documents would create a dependency cycle: {0:?}")]
    SaveDependencyCycle(Vec<DocumentId>),
    #[error("the document changed after the proposal was made")]
    StaleDocumentRevision,
    #[error("could not publish prefab {asset}: {message}")]
    PublishPrefab { asset: AssetId, message: String },
    #[error(transparent)]
    Codec(#[from] ComponentCodecError),
    #[error(transparent)]
    FieldPath(#[from] ComponentFieldPathError),
    #[error("entity {0} does not exist")]
    MissingEntity(EntityUuid),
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
    #[error("this gesture is no longer active")]
    StaleGesture,
    #[error("save requires a document path")]
    NoPath,
    #[cfg(any(unix, windows))]
    #[error("document '{}' changed on disk; reload it before saving to this path", .0.display())]
    ExternalModification(PathBuf),
    #[error("the external file has a different document ID")]
    ReloadedDocumentId,
    #[error("reloading changed sources would invalidate an undo or redo state: {0}")]
    ReloadHistoryConflict(#[source] Box<Self>),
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
}

impl EditorDocument {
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
        let path = path.as_ref();
        let (mut scene, digest) = SceneDocument::read_with_digest(path, &[])?;
        scene.resolve_unknown_components(schemas)?;
        Self::from_disk(scene, path.to_owned(), digest)
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn open_for_reload(
        path: PathBuf,
        schemas: &[ComponentSchema],
    ) -> Result<Self, EditorError> {
        let (scene, digest) = SceneDocument::read_with_digest(&path, schemas)?;
        Self::from_disk(scene, path, digest)
    }

    #[cfg(any(unix, windows))]
    fn from_disk(
        scene: SceneDocument,
        path: PathBuf,
        digest: [u8; 32],
    ) -> Result<Self, EditorError> {
        let mut document = Self::new(scene)?;
        document.path = Some(path);
        document.baseline_hash = Some(digest);
        document.saved_scene = Some(Arc::new(document.scene.clone()));
        Ok(document)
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
) -> Result<SceneDocument, SceneDocumentError> {
    let mut scene = SceneDocument::read(path)?;
    // Cached project schema may lag the file while the project does not compile.
    // Keep undecodable project records opaque. Built-ins are checked by `read`.
    scene.resolve_unknown_components(schemas)?;
    Ok(scene)
}

/// Synchronous scene editing with bounded Undo and Redo history for completed edits.
pub struct EditorSession {
    document: EditorDocument,
    prefabs: BTreeMap<AssetId, SceneDocument>,
    projection: SceneProjection,
    registry: EditorRegistry,
    selection: SelectionState,
    history: CommandHistory,
    gesture: Option<ActiveGesture>,
    saved_revision: Option<u64>,
    revision: DocumentRevision,
}

/// Identifies the owner of one continuous editor gesture.
#[derive(Clone, Debug)]
pub struct EditorGesture(Arc<()>);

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
    pub fn new(document: EditorDocument, registry: EditorRegistry) -> Self {
        #[cfg(any(unix, windows))]
        let saved_revision = document.path.is_some().then_some(0);
        #[cfg(not(any(unix, windows)))]
        let saved_revision = None;
        let projection = if document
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
            prefabs: BTreeMap::new(),
            projection,
            registry,
            selection: SelectionState::default(),
            history: CommandHistory::default(),
            gesture: None,
            saved_revision,
            revision: DocumentRevision::fresh(),
        }
    }

    pub fn document(&self) -> &EditorDocument {
        &self.document
    }

    /// The current scene projected through its prefab instances for selection and preview.
    pub fn preview_scene(&self) -> &SceneDocument {
        self.projection.scene(&self.document.scene)
    }

    pub fn revision(&self) -> DocumentRevision {
        self.revision
    }

    pub(crate) fn expanded_scene(&self) -> Option<&ExpandedScene> {
        self.projection.expanded().map(Arc::as_ref)
    }

    fn advance_revision(&mut self) {
        self.revision = DocumentRevision::fresh();
    }

    pub fn registry(&self) -> &EditorRegistry {
        &self.registry
    }

    pub fn set_registry(
        &mut self,
        registry: EditorRegistry,
    ) -> Result<Vec<SceneDocumentError>, EditorError> {
        self.require_idle()?;
        let rebind = SceneSchemaRebind::new(
            self.registry.catalog().components(),
            registry.catalog().components(),
        )?;
        let mut scene = self.document.scene.clone();
        scene.validate()?;
        let mut diagnostics = rebind.rebind_rows(&mut scene.entities, &scene.assets)?;
        let mut prefabs = self.prefabs.clone();
        for prefab in prefabs.values_mut() {
            prefab.validate()?;
            diagnostics.extend(rebind.rebind_rows(&mut prefab.entities, &prefab.assets)?);
        }
        let mut history = self.history.clone();
        history.rebind(&rebind, &scene.assets)?;
        let expanded = prefabs::expand(&scene, &prefabs, &registry)?;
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
        self.require_idle()?;
        self.projection = SceneProjection::admitted(prefabs::expand(
            &self.document.scene,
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
        self.require_idle()?;
        Ok(self.stage_edit())
    }

    fn stage_edit(&self) -> Self {
        Self {
            document: self.document.clone(),
            prefabs: self.prefabs.clone(),
            projection: self.projection.clone(),
            registry: self.registry.clone(),
            selection: self.selection.clone(),
            history: self.history.clone(),
            gesture: self.gesture.clone(),
            saved_revision: self.saved_revision,
            revision: self.revision,
        }
    }

    pub(crate) fn preview_batch(
        &self,
        command: EditorCommand,
    ) -> Result<Option<SceneDocument>, EditorError> {
        self.require_idle()?;
        if let Some(slots) =
            edits::local_slots(&self.document.scene, &self.projection, &command, false)
        {
            let rows = edits::prepare_rows(&self.document.scene, &self.registry, slots, command)?;
            return Ok((!rows.is_empty()).then(|| {
                let mut scene = self.preview_scene().clone();
                for (slot, row) in rows {
                    scene.entities[slot.projected.unwrap_or(slot.authored)] = row;
                }
                scene
            }));
        }
        Ok(edits::prepare_document(
            &self.document.scene,
            &self.registry,
            &self.prefabs,
            self.projection.expanded(),
            command,
        )?
        .map(|(scene, projection)| match projection {
            SceneProjection::Expanded(expanded) => Arc::unwrap_or_clone(expanded).document,
            _ => scene,
        }))
    }

    /// Installs externally prepared sources without clearing the local Undo history. A changed
    /// clean scene adds an Undo step. Reloads that change only the baseline bytes return `true`
    /// without adding an Undo step. Dirty scenes keep their authored rows and save baseline, and
    /// can still pick up a moved save location or updated prefab dependencies.
    #[cfg(any(unix, windows))]
    pub fn reload_sources(
        &mut self,
        disk: Option<EditorDocument>,
        replacements: BTreeMap<AssetId, SceneDocument>,
    ) -> Result<bool, EditorError> {
        self.require_idle()?;
        let accept_disk = !self.is_dirty();
        let changed_scene = match &disk {
            Some(disk) if disk.scene.id != self.document.scene.id => {
                return Err(EditorError::ReloadedDocumentId);
            }
            Some(disk) if accept_disk && self.document.scene != disk.scene => Some(&disk.scene),
            _ => None,
        };
        let scene = changed_scene.unwrap_or(&self.document.scene);
        let mut library = self.prefabs.clone();
        library.extend(replacements);
        let changed = changed_scene.is_some() || self.prefabs != library;
        if changed {
            let expanded = prefabs::expand(scene, &library, &self.registry)?;
            let mut history = self.history.clone();
            if let Some(scene) = changed_scene {
                history.rebase_redo(scene);
                history.insert_before_redo(ScenePatch::between(&self.document.scene, scene));
            }
            let (undo, redo) = history.entries.split_at(history.cursor);
            let validate = |scene: &SceneDocument| -> Result<(), EditorError> {
                scene.validate()?;
                prefabs::expand(scene, &library, &self.registry)?;
                Ok(())
            };
            let history_error = |error| EditorError::ReloadHistoryConflict(Box::new(error));
            let mut past = scene.clone();
            for entry in undo.iter().rev() {
                entry.patch.apply(&mut past, false);
                validate(&past).map_err(history_error)?;
            }
            let mut future = scene.clone();
            for entry in redo {
                entry.patch.apply(&mut future, true);
                validate(&future).map_err(history_error)?;
            }
            self.projection = SceneProjection::admitted(expanded);
            self.prefabs = library;
            self.history = history;
            if let Some(scene) = changed_scene {
                self.document.scene = scene.clone();
                self.saved_revision = Some(self.history.revision());
            }
            self.advance_revision();
            self.prune_selection();
        }
        let mut baseline_changed = false;
        if let Some(disk) = disk {
            if accept_disk {
                self.document.path = disk.path;
                baseline_changed = self.document.baseline_hash != disk.baseline_hash;
                self.document.baseline_hash = disk.baseline_hash;
                self.document.saved_scene = disk.saved_scene;
            } else if let Some(path) = disk.path {
                self.document.path = Some(path);
            }
        }
        Ok(changed || baseline_changed)
    }

    /// Preserves a live selection when an asynchronously prepared session is published.
    pub fn keep_selection_from(&mut self, current: &Self) {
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
        self.require_idle()?;
        let expanded = prefabs::expand(&document.scene, &prefabs, &self.registry)?;
        let registry = std::mem::take(&mut self.registry);
        *self = Self::new(document, registry);
        self.prefabs = prefabs;
        self.projection = SceneProjection::admitted(expanded);
        Ok(())
    }

    pub fn selection(&self) -> &SelectionState {
        &self.selection
    }

    pub fn selection_mut(&mut self) -> &mut SelectionState {
        &mut self.selection
    }

    pub fn is_dirty(&self) -> bool {
        self.saved_revision != Some(self.history.revision())
            || self
                .gesture
                .as_ref()
                .is_some_and(|gesture| gesture.changed(&self.document.scene))
    }

    pub fn can_undo(&self) -> bool {
        self.gesture.is_none() && self.history.cursor != 0
    }

    pub fn can_redo(&self) -> bool {
        self.gesture.is_none() && self.history.cursor != self.history.entries.len()
    }

    pub fn gesture_active(&self) -> bool {
        self.gesture.is_some()
    }

    pub fn apply(&mut self, command: EditorCommand) -> Result<bool, EditorError> {
        self.require_idle()?;
        self.apply_edit(command, false)
    }

    /// Publishes a review capture whose targets were checked against the source document.
    /// Authored rows can still be edited while unrelated mounts await prefab sources.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn apply_live_review(
        &mut self,
        command: EditorCommand,
    ) -> Result<bool, EditorError> {
        self.require_idle()?;
        self.apply_edit(command, true)
    }

    pub fn owns_gesture(&self, owner: &EditorGesture) -> bool {
        self.gesture
            .as_ref()
            .is_some_and(|gesture| Arc::ptr_eq(&gesture.owner.0, &owner.0))
    }

    pub fn apply_gesture(
        &mut self,
        owner: &EditorGesture,
        command: EditorCommand,
    ) -> Result<bool, EditorError> {
        if !self.owns_gesture(owner) {
            return Err(EditorError::StaleGesture);
        }
        self.apply_edit(command, false)
    }

    fn apply_edit(
        &mut self,
        command: EditorCommand,
        allow_unresolved_prefabs: bool,
    ) -> Result<bool, EditorError> {
        let scene = &mut self.document.scene;
        if let Some(slots) =
            edits::local_slots(scene, &self.projection, &command, allow_unresolved_prefabs)
        {
            let rows = edits::prepare_rows(scene, &self.registry, slots, command)?;
            if rows.is_empty() {
                return Ok(false);
            }
            if let Some(gesture) = &mut self.gesture {
                gesture.record_rows(scene, &rows);
            } else {
                self.history
                    .push(ScenePatch::from_rows(rows.iter().map(|(slot, row)| {
                        (scene.entities[slot.authored].clone(), row.clone())
                    })));
            }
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
            if let Some(gesture) = &mut self.gesture {
                gesture.record_document(before, previous_projection);
            } else {
                self.history.push(ScenePatch::between(&before, scene));
            }
        }
        self.advance_revision();
        self.prune_selection();
        Ok(true)
    }

    pub fn begin_gesture(&mut self) -> Result<EditorGesture, EditorError> {
        self.require_idle()?;
        let owner = EditorGesture(Arc::new(()));
        self.gesture = Some(ActiveGesture::new(owner.clone()));
        Ok(owner)
    }

    pub fn end_gesture(&mut self, owner: &EditorGesture) -> bool {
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
        gesture.restore(&mut self.document.scene, &mut self.projection);
        if changed {
            self.advance_revision();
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
        self.require_idle()?;
        let Some(index) = self.history_index(forward) else {
            return Ok(false);
        };
        let entry = &self.history.entries[index];
        if let Some(pair) = entry.pair {
            return Err(EditorError::PairedHistoryBlocked {
                transaction: pair.transaction,
                blocking_doc: pair.partner,
                reason: PairedHistoryBlockReason::PartnerNotOpen,
            });
        }
        let mut scene = self.document.scene.clone();
        entry.patch.apply(&mut scene, forward);
        if !matches!(self.projection, SceneProjection::AwaitingPrefabs)
            || !entry.patch.local_rows_only()
        {
            self.projection =
                SceneProjection::admitted(prefabs::expand(&scene, &self.prefabs, &self.registry)?);
        }
        self.document.scene = scene;
        self.history.cursor = index + usize::from(forward);
        self.advance_revision();
        self.prune_selection();
        Ok(true)
    }

    fn history_index(&self, forward: bool) -> Option<usize> {
        if forward {
            (self.history.cursor < self.history.entries.len()).then_some(self.history.cursor)
        } else {
            self.history.cursor.checked_sub(1)
        }
    }

    #[cfg(any(unix, windows))]
    pub fn save(&mut self) -> Result<(), EditorError> {
        let path = self.document.path.clone().ok_or(EditorError::NoPath)?;
        self.save_as(path)
    }

    #[cfg(any(unix, windows))]
    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<(), EditorError> {
        if self.document.workspace_managed {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        self.save_as_admitted(path.as_ref())
    }

    #[cfg(any(unix, windows))]
    fn save_as_admitted(&mut self, path: &Path) -> Result<(), EditorError> {
        self.require_idle()?;
        let conflict = || EditorError::ExternalModification(path.to_owned());
        let io_error = |source| SceneDocumentError::Io {
            path: path.to_owned(),
            source,
        };
        let create_new = match self.document.baseline_hash {
            None => true,
            Some(expected) => match read_document_digest(path) {
                Ok(found) if found == expected => false,
                Ok(_) => return Err(conflict()),
                Err(SceneDocumentError::Io { source, .. })
                    if source.kind() == io::ErrorKind::FileTooLarge =>
                {
                    return Err(conflict());
                }
                Err(SceneDocumentError::Io { ref source, .. })
                    if source.kind() == io::ErrorKind::NotFound
                        && !self
                            .document
                            .path()
                            .is_some_and(|current| same_target_path(current, path)) =>
                {
                    true
                }
                Err(error) => return Err(error.into()),
            },
        };
        if create_new {
            match path.symlink_metadata() {
                Ok(_) => return Err(conflict()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(error).into()),
            }
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            return self.save_new_admitted(path).map_err(|error| match error {
                EditorError::Scene(SceneDocumentError::Io { source, .. })
                    if source.kind() == io::ErrorKind::AlreadyExists =>
                {
                    conflict()
                }
                error => error,
            });
        }
        let source = self
            .document
            .scene
            .to_ron_for_path(path, self.registry.catalog().components())?;
        nara_core::vfs::write_atomic(path, source.as_bytes()).map_err(io_error)?;
        self.record_save(path, document_digest(source.as_bytes()));
        Ok(())
    }

    /// Saves to a new path, failing when another file already owns that name.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn save_new(&mut self, path: &Path) -> Result<(), EditorError> {
        if self.document.workspace_managed {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        self.save_new_admitted(path)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn save_new_admitted(&mut self, path: &Path) -> Result<(), EditorError> {
        let staging = self.stage_new_admitted(path)?;
        self.publish_new(path, staging)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn stage_new(&self, path: &Path) -> Result<StagedDocument, EditorError> {
        if self.document.workspace_managed {
            return Err(EditorError::WorkspaceManagedDocument);
        }
        self.stage_new_admitted(path)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn stage_new_admitted(&self, path: &Path) -> Result<StagedDocument, EditorError> {
        self.require_idle()?;
        let source = self
            .document
            .scene
            .to_ron_for_path(path, self.registry.catalog().components())?;
        let file =
            stage_new_file(path, source.as_bytes()).map_err(|source| SceneDocumentError::Io {
                path: path.to_owned(),
                source,
            })?;
        Ok(StagedDocument {
            file,
            digest: document_digest(source.as_bytes()),
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn publish_new(
        &mut self,
        path: &Path,
        staging: StagedDocument,
    ) -> Result<(), EditorError> {
        staging
            .file
            .persist_noclobber(path)
            .map_err(|error| SceneDocumentError::Io {
                path: path.to_owned(),
                source: error.error,
            })?;
        self.record_save(path, staging.digest);
        Ok(())
    }

    #[cfg(any(unix, windows))]
    fn record_save(&mut self, path: &Path, digest: [u8; 32]) {
        self.document.path = Some(path.to_owned());
        self.document.baseline_hash = Some(digest);
        self.document.saved_scene = Some(Arc::new(self.document.scene.clone()));
        self.saved_revision = Some(self.history.revision());
    }

    fn require_idle(&self) -> Result<(), EditorError> {
        if self.gesture_active() {
            Err(EditorError::GestureActive)
        } else {
            Ok(())
        }
    }

    /// Refreshes informational paths for declared aliases and schema-typed references.
    pub fn refresh_asset_hints(&mut self, hint: impl Fn(AssetId) -> Option<AssetPath>) {
        let scene = &mut self.document.scene;
        let mut assets = scene.assets.clone();
        let hint = |id| hint(id).filter(|path| *path != AssetPath::ROOT);
        for asset in assets.values_mut() {
            if let Some(path) = hint(asset.id) {
                asset.hint = path;
            }
        }
        let mut referenced = BTreeSet::new();
        prefabs::collect_authored_assets(scene, &self.registry, &mut referenced);
        for id in referenced {
            if let Some(path) = hint(id) {
                prefabs::declare_asset(&mut assets, SceneAsset { id, hint: path });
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

#[cfg(any(unix, windows))]
fn document_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg(any(unix, windows))]
fn same_target_path(current: &Path, candidate: &Path) -> bool {
    let (Ok(current_parent), Ok(candidate_parent), Some(current_name), Some(candidate_name)) = (
        document_parent(current).canonicalize(),
        document_parent(candidate).canonicalize(),
        current.file_name(),
        candidate.file_name(),
    ) else {
        return current == candidate;
    };
    if current_parent != candidate_parent {
        return false;
    }
    #[cfg(windows)]
    {
        current_name.to_string_lossy().to_uppercase()
            == candidate_name.to_string_lossy().to_uppercase()
    }
    #[cfg(not(windows))]
    {
        current_name == candidate_name
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) struct StagedDocument {
    file: tempfile::NamedTempFile,
    digest: [u8; 32],
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn stage_new_file(path: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    #[cfg(windows)]
    if !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| AssetPath::new(name).is_ok())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a portable filename",
        ));
    }
    let mut staging = tempfile::NamedTempFile::new_in(document_parent(path))?;
    staging.write_all(bytes)?;
    staging.as_file().sync_all()?;
    Ok(staging)
}
