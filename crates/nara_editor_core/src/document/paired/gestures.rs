use super::*;
use crate::{EditorGesture, document::prefabs, spatial_ai::GizmoLease};

impl PrefabApplyWorkspace {
    pub fn begin_gesture(&mut self, document: DocumentId) -> Result<EditorGesture, EditorError> {
        self.require_idle()?;
        self.session_mut(document)?.begin_gesture()
    }

    pub fn begin_gizmo_gesture(
        &mut self,
        document: DocumentId,
        entities: impl IntoIterator<Item = EntityUuid>,
    ) -> Result<GizmoLease, EditorError> {
        self.require_idle()?;
        let lease = self.session_mut(document)?.begin_gizmo_gesture(entities)?;
        self.proposals.refresh_document(&self.sessions[&document]);
        Ok(lease)
    }

    pub fn apply_gesture(
        &mut self,
        document: DocumentId,
        gesture: &EditorGesture,
        command: EditorCommand,
    ) -> Result<bool, EditorError> {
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
        let local = self.session(document)?;
        if !local.owns_gesture(gesture) {
            return Ok(false);
        }
        let promoted = local
            .gizmo_lease()
            .and_then(GizmoLease::proposal_id)
            .map(str::to_owned);
        let changed = local
            .gesture
            .as_ref()
            .is_some_and(|gesture| gesture.changed(&local.document.scene));
        if changed {
            self.check_pair_insertion(&[local])?;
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
        self.refresh_after_gesture(document, promoted.as_deref(), true);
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
        let promoted = local
            .gizmo_lease()
            .and_then(GizmoLease::proposal_id)
            .map(str::to_owned);
        if self.source_asset(document).is_some() {
            let mut staged = local.stage_edit();
            staged.cancel_gesture(gesture);
            let projections = self.validate(&self.sources, &[(document, &staged)], None, true)?;
            self.publish([(document, staged)], projections);
        } else {
            self.session_mut(document)?.cancel_gesture(gesture);
        }
        self.refresh_after_gesture(document, promoted.as_deref(), false);
        Ok(true)
    }

    fn source_asset(&self, document: DocumentId) -> Option<AssetId> {
        self.sources
            .iter()
            .find_map(|(&asset, &source)| (source == document).then_some(asset))
    }

    fn refresh_after_gesture(
        &mut self,
        document: DocumentId,
        promoted: Option<&str>,
        committed: bool,
    ) {
        if let Some(id) = promoted {
            self.proposals
                .finish_promotion(id, &self.sessions[&document], committed);
        }
        if self.source_asset(document).is_some() {
            for session in self.sessions.values() {
                self.proposals.refresh_document(session);
            }
        } else {
            self.proposals.refresh_document(&self.sessions[&document]);
        }
    }
}
