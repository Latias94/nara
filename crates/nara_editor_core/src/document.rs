#[cfg(any(unix, windows))]
use std::path::{Path, PathBuf};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_core::{AssetId, DocumentId, EntityUuid, vfs::VfsPath};
use nara_reflect::{ComponentFieldPath, ComponentSchema, ComponentTypeId, ComponentValue};
use nara_scene::authoring::{
    AuthoringSpatialSnapshot, SceneAssetRecord, SceneComponent, SceneDocument, SceneDocumentError,
    SceneEntity, SceneSchemaRebind, prefab::ExpandedScene,
};

use crate::{EditorRegistry, SelectionState};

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
mod mutation;
use mutation::{DocumentMutation, PreparedEdit};
mod paired;
mod prefab_stage;
mod prefabs;
mod presets;
mod reparent;
mod types;
pub use presets::EntityPreset;
pub(crate) use reparent::validate_domains;
use types::SceneProjection;
pub use types::{DocumentRevision, DocumentStamp, EditorCommand, EditorDocument, EditorError};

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
pub(crate) use prefabs::{authored_mount, prefab_references, variant_relative_path};

#[cfg(any(unix, windows))]
pub(crate) fn check_document_file(path: &Path) -> Result<(), EditorError> {
    disk::regular_metadata(path, path).map(drop)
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
        let rebind = SceneSchemaRebind::new_authoring_draft(
            self.registry.draft_catalog().components(),
            registry.draft_catalog().components(),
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
        let expanded = prefabs::expand_strict(&document.scene, None, &prefabs, &self.registry)?;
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
        self.check_gesture(owner, &command)?;
        self.apply_edit(command, false)
    }

    fn check_gesture(
        &self,
        owner: &EditorGesture,
        command: &EditorCommand,
    ) -> Result<(), EditorError> {
        if !self.owns_gesture(owner) {
            return Err(EditorError::StaleGesture);
        }
        if self
            .gizmo_lease()
            .is_some_and(|lease| !lease.allows(command))
        {
            return Err(EditorError::GizmoLeaseScope);
        }
        Ok(())
    }

    fn apply_edit(
        &mut self,
        command: EditorCommand,
        allow_unresolved_prefabs: bool,
    ) -> Result<bool, EditorError> {
        let Some(edit) = self.prepare_edit(command, allow_unresolved_prefabs)? else {
            return Ok(false);
        };
        self.commit_mutation(DocumentMutation::Edit(edit));
        Ok(true)
    }

    fn prepare_edit(
        &self,
        command: EditorCommand,
        allow_unresolved_prefabs: bool,
    ) -> Result<Option<PreparedEdit>, EditorError> {
        let scene = &self.document.scene;
        if let Some(slots) =
            edits::local_slots(scene, &self.projection, &command, allow_unresolved_prefabs)
        {
            let rows = edits::prepare_rows(scene, &self.registry, slots, command)?;
            if rows.is_empty() {
                return Ok(None);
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
            Ok(Some(PreparedEdit::Rows(rows)))
        } else {
            Ok(edits::prepare_document(
                scene,
                &self.registry,
                &self.prefabs,
                self.projection.expanded(),
                command,
            )?
            .map(|(scene, projection)| PreparedEdit::Document(Box::new(scene), projection)))
        }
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
        let projection = if matches!(self.projection, SceneProjection::AwaitingPrefabs)
            && entry.patch().local_rows_only()
        {
            SceneProjection::AwaitingPrefabs
        } else {
            SceneProjection::admitted(prefabs::expand_with_asset(
                &scene,
                self.asset_id,
                &self.prefabs,
                &self.registry,
            )?)
        };
        self.commit_mutation(DocumentMutation::Replay(
            Box::new(scene),
            projection,
            index + usize::from(forward),
        ));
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
