use std::collections::{BTreeMap, btree_map::Entry};

use nara_scene::authoring::{SceneDocument, SceneEntity};

use super::GizmoLeaseInfo;
use super::history::TilePatch;
use super::{EditorGesture, RowSlot, SceneChangeSet, ScenePatch, SceneProjection};
use std::sync::{Arc, Weak};

#[derive(Clone)]
pub(super) struct ActiveGesture {
    pub(super) owner: EditorGesture,
    live: Weak<()>,
    pub(super) gizmo: Option<Arc<GizmoLeaseInfo>>,
    baseline: GestureBaseline,
}

#[derive(Clone)]
enum GestureBaseline {
    Tiles(RowSlot, TilePatch),
    Rows(BTreeMap<RowSlot, SceneEntity>),
    Document {
        scene: SceneDocument,
        projection: SceneProjection,
    },
}

impl ActiveGesture {
    pub(super) fn new(
        owner: &EditorGesture,
        live: &Arc<()>,
        gizmo: Option<Arc<GizmoLeaseInfo>>,
    ) -> Self {
        Self {
            owner: owner.identity_only(),
            live: Arc::downgrade(live),
            gizmo,
            baseline: GestureBaseline::Rows(BTreeMap::new()),
        }
    }

    pub(super) fn abandoned(&self) -> bool {
        self.live.strong_count() == 0
    }

    pub(super) fn changed(&self, current: &SceneDocument) -> bool {
        match &self.baseline {
            GestureBaseline::Tiles(_, patch) => !patch.originals.is_empty(),
            GestureBaseline::Rows(rows) => !rows.is_empty(),
            GestureBaseline::Document { scene, .. } => scene != current,
        }
    }

    pub(super) fn tiles(
        &mut self,
        slot: RowSlot,
        entity: nara_core::EntityUuid,
        value: u16,
        start: impl FnOnce() -> Option<TilePatch>,
    ) -> Option<&mut TilePatch> {
        if matches!(&self.baseline, GestureBaseline::Rows(rows) if rows.is_empty()) {
            self.baseline = GestureBaseline::Tiles(slot, start()?);
        }
        match &mut self.baseline {
            GestureBaseline::Tiles(_, active)
                if active.entity == entity && active.value == value =>
            {
                Some(active)
            }
            _ => None,
        }
    }

    // Mixed gestures still use the ordinary row/document rollback path.
    fn expand_tiles(&mut self, scene: &SceneDocument) {
        if let GestureBaseline::Tiles(slot, patch) = &self.baseline {
            let mut original = scene.entities[slot.authored].clone();
            patch.apply(&mut original, false);
            self.baseline = GestureBaseline::Rows(BTreeMap::from([(*slot, original)]));
        }
    }

    pub(super) fn record_rows(
        &mut self,
        scene: &SceneDocument,
        changes: &[(RowSlot, SceneEntity)],
    ) {
        self.expand_tiles(scene);
        let GestureBaseline::Rows(rows) = &mut self.baseline else {
            return;
        };
        for (slot, row) in changes {
            match rows.entry(*slot) {
                Entry::Vacant(entry) => {
                    entry.insert(scene.entities[slot.authored].clone());
                }
                Entry::Occupied(entry) if entry.get() == row => {
                    entry.remove();
                }
                Entry::Occupied(_) => {}
            }
        }
    }

    pub(super) fn record_document(
        &mut self,
        mut scene: SceneDocument,
        mut projection: SceneProjection,
    ) {
        self.expand_tiles(&scene);
        if let GestureBaseline::Rows(rows) = &mut self.baseline {
            projection.replace_rows(&mut scene, std::mem::take(rows));
            self.baseline = GestureBaseline::Document { scene, projection };
        }
    }

    pub(super) fn record_assets(&mut self, scene: &SceneDocument, projection: &SceneProjection) {
        if !matches!(self.baseline, GestureBaseline::Document { .. }) {
            self.record_document(scene.clone(), projection.clone());
        }
    }

    pub(super) fn finish(self, current: &SceneDocument) -> ScenePatch {
        match self.baseline {
            GestureBaseline::Tiles(_, patch) => ScenePatch::tiles(patch),
            GestureBaseline::Rows(rows) => ScenePatch::from_rows(
                rows.into_iter()
                    .map(|(slot, before)| (before, current.entities[slot.authored].clone())),
            ),
            GestureBaseline::Document { scene, .. } => ScenePatch::between(&scene, current),
        }
    }

    pub(super) fn restore(
        self,
        current: &mut SceneDocument,
        preview: &mut SceneProjection,
    ) -> SceneChangeSet {
        match self.baseline {
            GestureBaseline::Tiles(slot, patch) => {
                let mut row = current.entities[slot.authored].clone();
                patch.apply(&mut row, false);
                preview.replace_rows(current, [(slot, row)]);
                SceneChangeSet::updates(std::iter::once(patch.entity))
            }
            GestureBaseline::Rows(rows) => {
                let changes = SceneChangeSet::updates(rows.values().map(|row| row.id));
                preview.replace_rows(current, rows);
                changes
            }
            GestureBaseline::Document { scene, projection } => {
                let changes =
                    SceneChangeSet::between(preview.scene(current), projection.scene(&scene));
                *current = scene;
                *preview = projection;
                changes
            }
        }
    }
}
