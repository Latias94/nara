use super::*;
use crate::{
    EditorGesture,
    document::prefabs,
    viewport_common::{GizmoLease, GizmoLeaseInfo},
};

impl DocumentWorkspace {
    pub fn begin_gesture(&mut self, document: DocumentId) -> Result<EditorGesture, EditorError> {
        self.require_idle_for_edit()?;
        let owner = self.session_mut(document)?.begin_gesture()?;
        let source = self.source_asset(document).is_some();
        self.proposals.set_source_preview(source);
        Ok(owner)
    }

    pub fn begin_gizmo_gesture(
        &mut self,
        document: DocumentId,
        entities: impl IntoIterator<Item = EntityUuid>,
    ) -> Result<GizmoLease, EditorError> {
        self.start_gizmo_gesture(document, entities, None)
    }

    pub(super) fn start_gizmo_gesture(
        &mut self,
        document: DocumentId,
        entities: impl IntoIterator<Item = EntityUuid>,
        proposal_id: Option<String>,
    ) -> Result<GizmoLease, EditorError> {
        self.require_idle_for_edit()?;
        let lease = self
            .session_mut(document)?
            .begin_gizmo_gesture_for(entities, proposal_id)?;
        let source = self.source_asset(document).is_some();
        self.proposals.set_source_preview(source);
        self.proposals.refresh_document(&self.sessions[&document]);
        Ok(lease)
    }

    /// Ordinary local rows can update their already validated packed storage directly.
    /// Prefab sources and overrides use the regular workspace admission path below.
    pub(crate) fn paint_local_cells(
        &mut self,
        document: DocumentId,
        lease: &GizmoLease,
        entity: EntityUuid,
        map: &nara_scene::components::TilemapSource,
        value: u16,
        indices: &[usize],
    ) -> Result<bool, EditorError> {
        use crate::document::{RowSlot, SceneChangeSet, history::TilePatch, row_index};
        if self.source_asset(document).is_some() {
            return Ok(false);
        }
        let session = self.session_mut(document)?;
        if !session.owns_gesture(lease.gesture()) || !lease.entities().contains(&entity) {
            return Err(EditorError::StaleGesture);
        }
        let scene = &mut session.document.scene;
        let Some(authored) = row_index(scene, entity) else {
            return Ok(false);
        };
        if scene.entities[authored].prefab.is_some()
            || matches!(session.projection, SceneProjection::AwaitingPrefabs)
        {
            return Ok(false);
        }
        let projected = match session.projection.expanded() {
            Some(expanded) => Some(
                row_index(&expanded.document, entity).ok_or(EditorError::MissingEntity(entity))?,
            ),
            None => None,
        };
        let Some(cells) = TilePatch::cells(&mut scene.entities[authored]) else {
            return Ok(false);
        };
        let patch = TilePatch {
            entity,
            originals: Default::default(),
            value,
            extent: (map.width, map.height),
            origin: (map.origin_x, map.origin_y),
            tileset: map.tileset,
        };
        let Some(active) = session
            .gesture
            .as_mut()
            .ok_or(EditorError::StaleGesture)?
            .tiles(
                RowSlot {
                    authored,
                    projected,
                },
                patch,
            )
        else {
            return Ok(false);
        };
        let preview = if let (SceneProjection::Expanded(expanded), Some(index)) =
            (&mut session.projection, projected)
        {
            Some(
                TilePatch::cells(&mut std::sync::Arc::make_mut(expanded).document.entities[index])
                    .ok_or(EditorError::StaleGesture)?,
            )
        } else {
            None
        };
        for &i in indices {
            active.originals.entry(i).or_insert(cells[i]);
            cells[i] = value;
        }
        if let Some(preview) = preview {
            for &i in indices {
                preview[i] = value;
            }
        }
        session.publish_changes(SceneChangeSet::updates(std::iter::once(entity)));
        Ok(true)
    }

    pub fn apply_gesture(
        &mut self,
        document: DocumentId,
        gesture: &EditorGesture,
        command: EditorCommand,
    ) -> Result<bool, EditorError> {
        self.poll_gizmo_lease()?;
        let Some(asset) = self.source_asset(document) else {
            return self.session_mut(document)?.apply_gesture(gesture, command);
        };
        let local = self.session_mut(document)?;
        if !local.owns_gesture(gesture) {
            return Err(EditorError::StaleGesture);
        }
        // A gesture edit can only modify these fields of a session. Keep the full history and
        // library in place while validating the new source against the current consumer scenes.
        let previous = (
            local.document.scene.clone(),
            local.projection.clone(),
            local.gesture.clone(),
            local.selection.clone(),
            local.revision,
            local.changes.clone(),
        );
        if !local.apply_gesture(gesture, command)? {
            return Ok(false);
        }
        let updated = &self.sessions[&document].document.scene;
        let projections = self
            .sessions
            .iter()
            .map(|(&id, session)| {
                prefabs::expand_resolving(&session.document.scene, &session.registry, |requested| {
                    if requested == asset {
                        Some(updated)
                    } else {
                        session.prefabs.get(&requested)
                    }
                })
                .map(|expanded| (id, SceneProjection::admitted(expanded)))
                .map_err(|source| EditorError::PrefabApplyDocument {
                    document: id,
                    source: Box::new(source),
                })
            })
            .collect::<Result<Vec<_>, _>>();
        let projections = match projections {
            Ok(projections) => projections,
            Err(error) => {
                let local = self.session_mut(document)?;
                (
                    local.document.scene,
                    local.projection,
                    local.gesture,
                    local.selection,
                    local.revision,
                    local.changes,
                ) = previous;
                return Err(error);
            }
        };
        let updated = updated.clone();
        for (id, projection) in projections {
            let session = self.session_mut(id)?;
            session.prefabs.insert(asset, updated.clone());
            if session.projection != projection {
                session.projection = projection;
                session.advance_revision();
                session.prune_selection();
            }
        }
        Ok(true)
    }

    pub fn end_gesture(
        &mut self,
        document: DocumentId,
        gesture: &EditorGesture,
    ) -> Result<bool, EditorError> {
        self.poll_gizmo_lease()?;
        let local = self
            .sessions
            .get(&document)
            .ok_or(EditorError::DocumentNotOpen(document))?;
        if !local.owns_gesture(gesture) {
            return Ok(false);
        }
        let promoted = local
            .gizmo_lease()
            .and_then(GizmoLeaseInfo::proposal_id)
            .map(str::to_owned);
        let changed = local
            .gesture
            .as_ref()
            .is_some_and(|gesture| gesture.changed(&local.document.scene));
        if changed {
            self.check_pair_insertion(&[local])?;
        }
        if let Some(id) = &promoted {
            let mut baseline = local.stage_edit();
            baseline.cancel_gesture(gesture);
            self.proposals.check_promotion(id, &baseline, local)?;
        }
        let changed = if changed && self.source_asset(document).is_some() {
            let mut staged = local.stage_edit();
            let changed = staged.end_gesture(gesture);
            let projections = self.validate(&self.sources, &[(document, &staged)], None, true)?;
            self.publish([(document, staged)], projections);
            changed
        } else {
            self.session_mut(document)?.end_gesture(gesture)
        };
        if let Some(id) = promoted {
            self.proposals.finish_promotion(&id);
        }
        self.refresh_after_gesture(document);
        Ok(changed)
    }

    pub fn cancel_gesture(
        &mut self,
        document: DocumentId,
        gesture: &EditorGesture,
    ) -> Result<bool, EditorError> {
        let local = self.session(document)?;
        if !local.owns_gesture(gesture) {
            return Ok(false);
        }
        if self.source_asset(document).is_some() {
            let mut staged = local.stage_edit();
            staged.cancel_gesture(gesture);
            let projections = self.validate(&self.sources, &[(document, &staged)], None, true)?;
            self.publish([(document, staged)], projections);
        } else {
            self.session_mut(document)?.cancel_gesture(gesture);
        }
        self.refresh_after_gesture(document);
        Ok(true)
    }

    fn source_asset(&self, document: DocumentId) -> Option<AssetId> {
        self.sources
            .iter()
            .find_map(|(&asset, &source)| (source == document).then_some(asset))
    }

    /// Cancels an abandoned gesture and restores every open projection affected by its preview.
    pub fn poll_gizmo_lease(&mut self) -> Result<bool, EditorError> {
        let abandoned = self.sessions.iter().find_map(|(&document, session)| {
            session
                .abandoned_gesture()
                .map(|gesture| (document, gesture))
        });
        match abandoned {
            Some((document, gesture)) => self.cancel_gesture(document, &gesture),
            None => Ok(false),
        }
    }

    pub(super) fn require_idle_for_edit(&mut self) -> Result<(), EditorError> {
        self.poll_gizmo_lease()?;
        self.require_idle()
    }

    fn refresh_after_gesture(&mut self, document: DocumentId) {
        self.proposals.set_source_preview(false);
        self.proposals.invalidate_consumer_conflicts();
        if self.source_asset(document).is_some() {
            for session in self.sessions.values() {
                self.proposals.refresh_document(session);
            }
        } else {
            self.proposals.refresh_document(&self.sessions[&document]);
        }
    }
}
