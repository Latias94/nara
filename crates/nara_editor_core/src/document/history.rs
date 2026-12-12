use std::collections::{BTreeMap, BTreeSet};

use nara_core::{DocumentId, EntityUuid};
use nara_scene::authoring::{
    SceneAssetRecord, SceneDocument, SceneDocumentError, SceneEntity, SceneSchemaRebind,
};

use super::PairedTransactionId;
#[cfg(any(unix, windows))]
use super::{EditorError, PairedHistoryBlockReason, row_index};

const HISTORY_LIMIT: usize = 256;

#[derive(Clone, Default)]
pub(super) struct CommandHistory {
    pub(super) entries: Vec<HistoryEntry>,
    pub(super) cursor: usize,
    base_revision: u64,
    next_revision: u64,
}

#[derive(Clone)]
pub(super) struct HistoryEntry {
    pub(super) patch: ScenePatch,
    pub(super) pair: Option<HistoryPair>,
    revision: u64,
}

#[derive(Clone, Copy)]
pub(super) struct HistoryPair {
    pub(super) transaction: PairedTransactionId,
    pub(super) partner: DocumentId,
}

impl CommandHistory {
    pub(super) fn revision(&self) -> u64 {
        self.entries[..self.cursor]
            .iter()
            .rev()
            .find(|entry| !entry.patch.is_empty())
            .map_or(self.base_revision, |entry| entry.revision)
    }

    pub(super) fn push(&mut self, patch: ScenePatch) -> bool {
        if patch.is_empty() {
            return false;
        }
        self.entries.truncate(self.cursor);
        self.insert(patch, None);
        true
    }

    #[cfg(any(unix, windows))]
    pub(super) fn insert_reload(&mut self, patch: ScenePatch) -> Result<(), EditorError> {
        if let Some(pair) = self
            .eviction_index()
            .and_then(|index| self.entries[index].pair)
        {
            return Err(EditorError::PairedHistoryBlocked {
                transaction: pair.transaction,
                blocking_doc: pair.partner,
                reason: PairedHistoryBlockReason::WouldDiscardPartnerBoundary,
            });
        }
        self.insert(patch, None);
        Ok(())
    }

    pub(super) fn push_paired(&mut self, patch: ScenePatch, pair: HistoryPair) {
        self.entries.truncate(self.cursor);
        self.insert(patch, Some(pair));
    }

    pub(super) fn pairs_discarded_by_push(&self) -> impl Iterator<Item = HistoryPair> + '_ {
        self.entries[self.cursor..]
            .iter()
            .chain(
                self.entries
                    .first()
                    .filter(|_| self.cursor == HISTORY_LIMIT),
            )
            .filter_map(|entry| entry.pair)
    }

    fn eviction_index(&self) -> Option<usize> {
        (self.entries.len() == HISTORY_LIMIT).then_some(if self.cursor == 0 {
            HISTORY_LIMIT - 1
        } else {
            0
        })
    }

    fn insert(&mut self, patch: ScenePatch, pair: Option<HistoryPair>) {
        if let Some(index) = self.eviction_index() {
            let removed = self.entries.remove(index);
            if self.cursor != 0 {
                if !removed.patch.is_empty() {
                    self.base_revision = removed.revision;
                }
                self.cursor -= 1;
            }
        }
        self.next_revision += 1;
        self.entries.insert(
            self.cursor,
            HistoryEntry {
                patch,
                pair,
                revision: self.next_revision,
            },
        );
        self.cursor += 1;
    }

    #[cfg(any(unix, windows))]
    pub(super) fn rebase_redo(&mut self, scene: &SceneDocument) -> Result<(), EditorError> {
        if self.cursor == self.entries.len() {
            return Ok(());
        }
        let mut future = scene.clone();
        for mut entry in self.entries.split_off(self.cursor) {
            entry.patch = match entry.patch.rebased_redo(&future) {
                Ok(patch) => patch,
                Err(EditorError::MissingEntity(_)) if entry.pair.is_none() => continue,
                Err(error) => return Err(EditorError::ReloadHistoryConflict(Box::new(error))),
            };
            // Even a satisfied half still gates the partner's history cursor.
            if !entry.patch.is_empty() || entry.pair.is_some() {
                entry.patch.apply(&mut future, true);
                self.entries.push(entry);
            }
        }
        Ok(())
    }

    pub(super) fn rebind(
        &mut self,
        rebind: &SceneSchemaRebind<'_>,
        assets: &BTreeMap<String, SceneAssetRecord>,
    ) -> Result<(), SceneDocumentError> {
        let (undo, redo) = self.entries.split_at_mut(self.cursor);
        rebind_history_rows(undo.iter_mut().rev(), rebind, assets, false)?;
        rebind_history_rows(redo.iter_mut(), rebind, assets, true)
    }
}

fn rebind_history_rows<'a>(
    entries: impl Iterator<Item = &'a mut HistoryEntry>,
    rebind: &SceneSchemaRebind<'_>,
    mut assets: &'a BTreeMap<String, SceneAssetRecord>,
    forward: bool,
) -> Result<(), SceneDocumentError> {
    for entry in entries {
        let patch = &mut entry.patch;
        let (before, after) = patch
            .assets
            .as_ref()
            .map_or((assets, assets), |patch| (&patch.before, &patch.after));
        rebind.rebind_rows(&mut patch.before, before)?;
        rebind.rebind_rows(&mut patch.after, after)?;
        assets = if forward { after } else { before };
    }
    Ok(())
}

#[derive(Clone, Default)]
pub(super) struct ScenePatch {
    entities: BTreeSet<EntityUuid>,
    before: Vec<SceneEntity>,
    after: Vec<SceneEntity>,
    assets: Option<AssetPatch>,
}

#[derive(Clone)]
struct AssetPatch {
    before: BTreeMap<String, SceneAssetRecord>,
    after: BTreeMap<String, SceneAssetRecord>,
}

impl ScenePatch {
    pub(super) fn local_rows_only(&self) -> bool {
        self.assets.is_none()
            && self.before.len() == self.after.len()
            && self.before.iter().zip(&self.after).all(|(before, after)| {
                before.id == after.id
                    && before.parent == after.parent
                    && before.prefab.is_none()
                    && after.prefab.is_none()
            })
    }

    fn is_empty(&self) -> bool {
        self.entities.is_empty() && self.assets.is_none()
    }

    pub(super) fn from_rows(rows: impl IntoIterator<Item = (SceneEntity, SceneEntity)>) -> Self {
        let mut patch = Self::default();
        for (before, after) in rows {
            patch.entities.insert(before.id);
            patch.before.push(before);
            patch.after.push(after);
        }
        patch
    }

    pub(super) fn between(before: &SceneDocument, after: &SceneDocument) -> Self {
        let after_rows: BTreeMap<_, _> = after.entities.iter().map(|row| (row.id, row)).collect();
        let before_ids: BTreeSet<_> = before.entities.iter().map(|row| row.id).collect();
        let mut patch = Self::default();
        for row in &before.entities {
            if after_rows.get(&row.id).copied() != Some(row) {
                patch.entities.insert(row.id);
                patch.before.push(row.clone());
            }
        }
        for row in &after.entities {
            if !before_ids.contains(&row.id) || patch.entities.contains(&row.id) {
                patch.entities.insert(row.id);
                patch.after.push(row.clone());
            }
        }
        if before.assets != after.assets {
            patch.assets = Some(AssetPatch {
                before: before.assets.clone(),
                after: after.assets.clone(),
            });
        }
        patch
    }

    #[cfg(any(unix, windows))]
    fn rebased_redo(&self, scene: &SceneDocument) -> Result<Self, EditorError> {
        let before: BTreeMap<_, _> = self.before.iter().map(|row| (row.id, row)).collect();
        let target: BTreeMap<_, _> = self.after.iter().map(|row| (row.id, row)).collect();
        let mut patch = Self::default();
        for &id in &self.entities {
            let current = row_index(scene, id).map(|index| &scene.entities[index]);
            let before = before.get(&id).copied();
            let target = target.get(&id).copied();
            if before == target {
                continue;
            }
            let merged = match (before, target, current) {
                (Some(before), Some(target), Some(current)) => {
                    Some(merge_row(before, target, current)?)
                }
                (Some(_), Some(_), None) => return Err(EditorError::MissingEntity(id)),
                (None, Some(target), Some(current)) if target != current => {
                    return Err(EditorError::DuplicateEntity(id));
                }
                (_, target, _) => target.cloned(),
            };
            if current != merged.as_ref() {
                patch.entities.insert(id);
                patch.before.extend(current.cloned());
                patch.after.extend(merged);
            }
        }
        if let Some(assets) = &self.assets {
            let mut merged = scene.assets.clone();
            merge_map(&assets.before, &assets.after, &mut merged);
            if scene.assets != merged {
                patch.assets = Some(AssetPatch {
                    before: scene.assets.clone(),
                    after: merged,
                });
            }
        }
        Ok(patch)
    }

    pub(super) fn apply(&self, scene: &mut SceneDocument, forward: bool) {
        if self.is_empty() {
            return;
        }
        let rows = if forward { &self.after } else { &self.before };
        scene
            .entities
            .retain(|row| !self.entities.contains(&row.id));
        scene.entities.extend(rows.iter().cloned());
        scene.entities.sort_unstable_by_key(|row| row.id);
        if let Some(assets) = &self.assets {
            scene.assets = if forward {
                &assets.after
            } else {
                &assets.before
            }
            .clone();
        }
    }
}

#[cfg(any(unix, windows))]
fn merge_row(
    before: &SceneEntity,
    target: &SceneEntity,
    current: &SceneEntity,
) -> Result<SceneEntity, EditorError> {
    let mut merged = current.clone();
    merge_value(&before.name, &target.name, &mut merged.name);
    merge_value(&before.parent, &target.parent, &mut merged.parent);
    merge_map(
        &before.components,
        &target.components,
        &mut merged.components,
    );

    match (&before.prefab, &target.prefab, &mut merged.prefab) {
        (Some(before), Some(target), current)
            if before != target && before.asset == target.asset =>
        {
            let current = current
                .as_mut()
                .filter(|instance| instance.asset == before.asset)
                .ok_or(EditorError::StalePrefabOverride)?;
            merge_map(&before.overrides, &target.overrides, &mut current.overrides);
            merge_map(
                &before.added_components,
                &target.added_components,
                &mut current.added_components,
            );
            for component in before
                .removed_components
                .difference(&target.removed_components)
            {
                current.removed_components.remove(component);
            }
            current.removed_components.extend(
                target
                    .removed_components
                    .difference(&before.removed_components)
                    .cloned(),
            );
        }
        (before, target, current) => merge_value(before, target, current),
    }
    Ok(merged)
}

// Explicit redo wins a conflict on the same field. The rebased patch captures the external
// value for Undo, including fields and map entries the command leaves alone.
#[cfg(any(unix, windows))]
fn merge_value<T: Clone + PartialEq>(before: &T, target: &T, current: &mut T) {
    if before != target && current != target {
        current.clone_from(target);
    }
}

#[cfg(any(unix, windows))]
fn merge_map<K: Clone + Ord, V: Clone + PartialEq>(
    before: &BTreeMap<K, V>,
    target: &BTreeMap<K, V>,
    current: &mut BTreeMap<K, V>,
) {
    for key in before.keys() {
        if !target.contains_key(key) {
            current.remove(key);
        }
    }
    for (key, value) in target {
        if before.get(key) != Some(value) && current.get(key) != Some(value) {
            current.insert(key.clone(), value.clone());
        }
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use crate::{EditorCommand, EditorDocument, EditorRegistry, EditorSession};

    fn session() -> EditorSession {
        let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        scene.entities.push(SceneEntity::new(
            "fc46193e-2e80-4a44-934a-000000000001".parse().unwrap(),
            "Initial",
        ));
        EditorSession::new(
            EditorDocument::new(scene).unwrap(),
            EditorRegistry::default(),
        )
    }

    fn rename(session: &mut EditorSession, name: String) {
        let entity = session.document().scene().entities[0].id;
        assert!(
            session
                .apply(EditorCommand::Rename { entity, name })
                .unwrap()
        );
    }

    #[test]
    fn eviction_preserves_the_saved_revision_at_the_undo_boundary() {
        let mut session = session();
        let folder = tempfile::tempdir().unwrap();
        rename(&mut session, "Saved edit".into());
        session
            .save_as(folder.path().join("saved.scene.ron"))
            .unwrap();
        for step in 0..HISTORY_LIMIT {
            rename(&mut session, format!("Edit {step}"));
        }
        for _ in 0..HISTORY_LIMIT {
            assert!(session.undo().unwrap());
        }
        assert!(!session.undo().unwrap());
        assert!(!session.is_dirty());
        assert_eq!(session.document().scene().entities[0].name, "Saved edit");

        rename(&mut session, "New branch".into());
        assert!(session.is_dirty());
        assert!(!session.redo().unwrap());
        assert!(session.undo().unwrap());
        assert!(!session.is_dirty());
    }

    #[test]
    fn reloading_at_the_undo_boundary_keeps_the_nearest_redo_entries() {
        let mut session = session();
        let folder = tempfile::tempdir().unwrap();
        session
            .save_as(folder.path().join("saved.scene.ron"))
            .unwrap();
        for step in 0..HISTORY_LIMIT {
            rename(&mut session, format!("Edit {step}"));
        }
        for _ in 0..HISTORY_LIMIT {
            assert!(session.undo().unwrap());
        }
        let mut external = session.document().scene().clone();
        external.entities[0].name = "External".into();
        external
            .write(folder.path().join("saved.scene.ron"))
            .unwrap();
        let disk = EditorDocument::open(folder.path().join("saved.scene.ron")).unwrap();
        assert!(session.reload_sources(Some(disk), BTreeMap::new()).unwrap());
        assert_eq!(session.document().scene(), &external);
        assert!(!session.is_dirty());
        assert!(session.undo().unwrap());
        assert_eq!(session.document().scene().entities[0].name, "Initial");
        assert!(session.is_dirty());
        assert!(session.redo().unwrap());
        assert!(!session.is_dirty());
        for step in 0..HISTORY_LIMIT - 1 {
            assert!(session.redo().unwrap());
            assert_eq!(
                session.document().scene().entities[0].name,
                format!("Edit {step}")
            );
        }
        assert!(!session.redo().unwrap());
    }

    #[test]
    fn reloading_discards_noop_redo_without_evicting_valid_edits_or_moving_the_save_cursor() {
        let mut session = session();
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("saved.scene.ron");
        session.save_as(&path).unwrap();
        for step in 0..HISTORY_LIMIT {
            rename(&mut session, format!("Edit {step}"));
        }
        for _ in 0..HISTORY_LIMIT {
            assert!(session.undo().unwrap());
        }
        let mut external = session.document().scene().clone();
        external.entities[0].name = "Edit 0".into();
        external.write(&path).unwrap();
        assert!(
            session
                .reload_sources(Some(EditorDocument::open(path).unwrap()), BTreeMap::new())
                .unwrap()
        );
        assert!(!session.is_dirty());
        assert!(session.undo().unwrap());
        assert_eq!(session.document().scene().entities[0].name, "Initial");
        assert!(session.is_dirty());
        assert!(session.redo().unwrap());
        assert_eq!(session.document().scene(), &external);
        assert!(!session.is_dirty());
        for step in 1..HISTORY_LIMIT {
            assert!(session.redo().unwrap());
            assert_eq!(
                session.document().scene().entities[0].name,
                format!("Edit {step}")
            );
            assert!(session.is_dirty());
        }
        assert!(!session.can_redo());
        assert!(!session.redo().unwrap());
        for _ in 1..HISTORY_LIMIT {
            assert!(session.undo().unwrap());
        }
        assert_eq!(session.document().scene(), &external);
        assert!(!session.is_dirty());
    }
}
