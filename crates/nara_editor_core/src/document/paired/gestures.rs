use super::*;
use crate::{EditorGesture, GizmoLease, GizmoLeaseInfo, document::prefabs};

impl DocumentWorkspace {
    pub fn begin_gesture(&mut self, document: DocumentId) -> Result<EditorGesture, EditorError> {
        self.require_idle_for_edit()?;
        let owner = self.session_mut(document)?.begin_gesture()?;
        self.notify_gesture_started(document, false);
        Ok(owner)
    }

    pub fn begin_gizmo_gesture(
        &mut self,
        document: DocumentId,
        entities: impl IntoIterator<Item = EntityUuid>,
    ) -> Result<GizmoLease, EditorError> {
        self.start_gizmo_gesture(document, entities, None)
    }

    /// Reserves a gizmo gesture for an edit reviewed by the workspace observer.
    pub fn begin_reviewed_gizmo_gesture(
        &mut self,
        document: DocumentId,
        entities: impl IntoIterator<Item = EntityUuid>,
        review_id: String,
    ) -> Result<GizmoLease, EditorError> {
        self.start_gizmo_gesture(document, entities, Some(review_id))
    }

    fn start_gizmo_gesture(
        &mut self,
        document: DocumentId,
        entities: impl IntoIterator<Item = EntityUuid>,
        proposal_id: Option<String>,
    ) -> Result<GizmoLease, EditorError> {
        self.require_idle_for_edit()?;
        let entities: BTreeSet<_> = entities.into_iter().collect();
        if let Some(id) = &proposal_id {
            self.observer
                .as_mut()
                .ok_or(EditorError::StaleGesture)?
                .validate_gizmo_start(id, document, &entities)?;
        }
        let lease = self
            .session_mut(document)?
            .begin_gizmo_gesture_for(entities, proposal_id)?;
        self.notify_gesture_started(document, true);
        Ok(lease)
    }

    fn notify_gesture_started(&mut self, document: DocumentId, reserved: bool) {
        let prefab_source = self.source_asset(document).is_some();
        if let Some(observer) = &mut self.observer {
            observer.workspace_changed(DocumentWorkspaceChange::GestureStarted {
                prefab_source,
                reservation: reserved.then(|| &self.sessions[&document]),
            });
        }
    }

    /// Ordinary local rows can update their already validated packed storage directly.
    /// Prefab sources and overrides use the regular workspace admission path below.
    pub fn paint_local_cells(
        &mut self,
        document: DocumentId,
        lease: &GizmoLease,
        entity: EntityUuid,
        value: u16,
        indices: &[usize],
    ) -> Result<bool, EditorError> {
        use crate::document::{RowSlot, SceneChangeSet, history::TilePatch, row_index};
        use nara_reflect::{ComponentTypeId, Schema};
        use nara_scene::components::TilemapSource;
        self.poll_gizmo_lease()?;
        if indices.is_empty() || self.source_asset(document).is_some() {
            return Ok(false);
        }
        let session = self.session_mut(document)?;
        if !session.owns_gesture(lease.gesture()) || !lease.entities().contains(&entity) {
            return Err(EditorError::StaleGesture);
        }
        session
            .registry
            .editable(&ComponentTypeId::new(TilemapSource::COMPONENT_ID))?;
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
        let row = &mut scene.entities[authored];
        let Some(cells) = TilePatch::cells(row) else {
            return Ok(false);
        };
        if indices.iter().any(|&index| index >= cells.len()) {
            return Err(EditorError::TileCellOutOfBounds);
        }
        let preview = if let (SceneProjection::Expanded(expanded), Some(index)) =
            (&mut session.projection, projected)
        {
            let cells = TilePatch::cells(&mut Arc::make_mut(expanded).document.entities[index])
                .ok_or(EditorError::StaleGesture)?;
            if indices.iter().any(|&index| index >= cells.len()) {
                return Err(EditorError::TileCellOutOfBounds);
            }
            Some(cells)
        } else {
            None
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
                entity,
                value,
                || {
                    let map = row.typed::<TilemapSource>().ok()??;
                    Some(TilePatch {
                        entity,
                        originals: BTreeMap::new(),
                        value,
                        extent: (map.width, map.height),
                        origin: (map.origin_x, map.origin_y),
                        tileset: map.tileset,
                    })
                },
            )
        else {
            return Ok(false);
        };
        let cells = TilePatch::cells(row).expect("validated packed tile cells");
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
                prefabs::expand_resolving_for_asset(
                    &session.document.scene,
                    session.asset_id,
                    &session.registry,
                    |requested| {
                        if requested == asset {
                            Some(updated)
                        } else {
                            session.prefabs.get(&requested)
                        }
                    },
                )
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
        let changed = local
            .gesture
            .as_ref()
            .is_some_and(|gesture| gesture.changed(&local.document.scene));
        if changed {
            self.check_pair_insertion(&[local])?;
        }
        let reviewed_edit =
            if let Some(id) = local.gizmo_lease().and_then(GizmoLeaseInfo::proposal_id) {
                let mut baseline = local.stage_edit();
                baseline.cancel_gesture(gesture);
                self.observer
                    .as_mut()
                    .ok_or(EditorError::StaleGesture)?
                    .validate_gizmo_commit(id, &baseline, local)?;
                // A gesture can record touches while leaving the authored scene unchanged.
                (baseline.document.scene != local.document.scene).then(|| id.to_owned())
            } else {
                None
            };
        let changed = if changed && self.source_asset(document).is_some() {
            let mut staged = local.stage_edit();
            let changed = staged.end_gesture(gesture);
            let projections = self.validate(&self.sources, &[(document, &staged)], None, true)?;
            self.publish([(document, staged)], projections);
            changed
        } else {
            self.session_mut(document)?.end_gesture(gesture)
        };
        if changed && let Some(id) = &reviewed_edit {
            self.notify(DocumentWorkspaceChange::ReviewedGizmoCommitted {
                review_id: id,
                document,
            });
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
            // Rollback restores the previously admitted cut, without changing history.
            let projections = self.validate(&self.sources, &[(document, &staged)], None, false)?;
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
        let Some((document, owner)) = self
            .sessions
            .iter()
            .find_map(|(&id, session)| session.abandoned_gesture().map(|owner| (id, owner)))
        else {
            return Ok(false);
        };
        self.cancel_gesture(document, &owner)
    }

    pub(super) fn require_idle_for_edit(&mut self) -> Result<(), EditorError> {
        self.poll_gizmo_lease()?;
        self.require_idle()
    }

    fn refresh_after_gesture(&mut self, document: DocumentId) {
        let prefab_source = self.source_asset(document).is_some();
        if let Some(observer) = &mut self.observer {
            observer.workspace_changed(DocumentWorkspaceChange::GestureEnded);
            for session in self
                .sessions
                .values()
                .filter(|session| prefab_source || session.document().scene().id == document)
            {
                observer.workspace_changed(DocumentWorkspaceChange::GestureRefreshed(session));
            }
        }
    }
}
